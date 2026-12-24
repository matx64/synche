use crate::folder::activity::{Direction, Transfer};
use crate::folder::commit;
use crate::folder::needs::NeedRow;
use crate::folder::{
    FolderCtx, FolderMsg, FolderRegistry, PULL_PER_PEER_CAP, PULL_WORKER_CAP, Puller,
};
use crate::identity::now_unix_ms;
use crate::model::{DeviceId, FolderId};
use crate::net::link::Link;
use crate::net::registry::SessionSet;
use crate::net::transfer::{PullError, TRANSFER_CHUNK, pull};
use crate::store::Store;
use crate::util::hash::ContentHash;
use crate::util::sync::MutexExt;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::io::AsyncWriteExt;
use tokio::sync::{Notify, Semaphore, mpsc};

struct Job {
    folder: FolderId,
    need: NeedRow,
    source: Option<DeviceId>,
}

struct WorkerState {
    store: Arc<Store>,
    registry: Arc<FolderRegistry>,
    sessions: Arc<SessionSet>,
    permits: Arc<Semaphore>,
    outstanding: StdMutex<HashMap<DeviceId, usize>>,
    released: Notify,
    skips: Skips,
    pending: AtomicUsize,
}

type Skips = StdMutex<HashSet<(FolderId, ContentHash, DeviceId)>>;

pub struct PullWorker {
    queue: mpsc::UnboundedSender<Job>,
    state: Arc<WorkerState>,
}

impl PullWorker {
    pub fn new(
        store: Arc<Store>,
        registry: Arc<FolderRegistry>,
        sessions: Arc<SessionSet>,
    ) -> Arc<Self> {
        let (queue, rx) = mpsc::unbounded_channel();
        let state = Arc::new(WorkerState {
            store,
            registry,
            sessions,
            permits: Arc::new(Semaphore::new(PULL_WORKER_CAP)),
            outstanding: StdMutex::new(HashMap::new()),
            released: Notify::new(),
            skips: StdMutex::new(HashSet::new()),
            pending: AtomicUsize::new(0),
        });
        tokio::spawn(dispatch(state.clone(), rx));
        Arc::new(Self { queue, state })
    }
}

impl Puller for PullWorker {
    fn request(&self, folder: FolderId, need: &NeedRow, source: Option<DeviceId>) {
        self.state.pending.fetch_add(1, Ordering::SeqCst);
        let job = Job {
            folder,
            need: need.clone(),
            source,
        };
        if self.queue.send(job).is_err() {
            self.state.pending.fetch_sub(1, Ordering::SeqCst);
        }
    }

    fn forget(&self, folder: FolderId, peer: DeviceId) {
        self.state
            .skips
            .locked()
            .retain(|(skipped, _, from)| *skipped != folder || *from != peer);
    }
}

impl PullWorker {
    pub fn pending(&self) -> bool {
        self.state.pending.load(Ordering::SeqCst) > 0
    }
}

struct PendingGuard(Arc<WorkerState>);

impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.0.pending.fetch_sub(1, Ordering::SeqCst);
    }
}

async fn dispatch(state: Arc<WorkerState>, mut rx: mpsc::UnboundedReceiver<Job>) {
    while let Some(job) = rx.recv().await {
        let state = state.clone();
        tokio::spawn(async move {
            let _guard = PendingGuard(state.clone());
            run_job(&state, job).await;
        });
    }
}

async fn run_job(state: &WorkerState, job: Job) {
    let Some(ctx) = state.registry.get(job.folder) else {
        return;
    };
    let Some(sender) = state.registry.sender(job.folder) else {
        return;
    };
    let path = job.need.path.clone();
    let message = match fetch(state, &ctx, &job).await {
        Ok((staged, from)) => FolderMsg::PullDone { path, staged, from },
        Err(error) => FolderMsg::PullFailed { path, error },
    };
    let _ = sender.send(message).await;
}

struct PeerSlot<'a> {
    state: &'a WorkerState,
    peer: DeviceId,
}

impl Drop for PeerSlot<'_> {
    fn drop(&mut self) {
        if let Some(count) = self.state.outstanding.locked().get_mut(&self.peer) {
            *count = count.saturating_sub(1);
        }
        self.state.released.notify_waiters();
    }
}

enum Choice<'a> {
    Peer(PeerSlot<'a>),
    Busy,
    Exhausted,
}

fn choose<'a>(
    state: &'a WorkerState,
    ctx: &FolderCtx,
    hash: &ContentHash,
    source: Option<DeviceId>,
    tried: &HashSet<DeviceId>,
) -> Choice<'a> {
    let folder = ctx.spec.folder_id;
    let candidates: Vec<DeviceId> = state
        .sessions
        .live_keys()
        .into_iter()
        .filter(|peer| ctx.shared(peer) && !tried.contains(peer))
        .filter(|peer| !state.skips.locked().contains(&(folder, *hash, *peer)))
        .collect();
    if candidates.is_empty() {
        return Choice::Exhausted;
    }
    let mut outstanding = state.outstanding.locked();
    let best = candidates
        .into_iter()
        .map(|peer| (peer, outstanding.get(&peer).copied().unwrap_or(0)))
        .filter(|(_, count)| *count < PULL_PER_PEER_CAP)
        .min_by_key(|(peer, count)| (source != Some(*peer), *count, *peer.as_bytes()));
    let Some((peer, _)) = best else {
        return Choice::Busy;
    };
    *outstanding.entry(peer).or_insert(0) += 1;
    Choice::Peer(PeerSlot { state, peer })
}

async fn fetch(
    state: &WorkerState,
    ctx: &Arc<FolderCtx>,
    job: &Job,
) -> Result<(PathBuf, Option<DeviceId>), String> {
    let Some(hash) = job.need.target.hash else {
        return Err("need without a hash".to_string());
    };
    let tmp = ctx.tmp_dir();
    let part = commit::part_path(&tmp, &job.need.path, &hash);
    let Ok(mut permit) = state.permits.clone().acquire_owned().await else {
        return Err("pull worker stopped".to_string());
    };
    if reuse_local(state, ctx, &hash, &part).await {
        return Ok((part, None));
    }
    let mut tried = HashSet::new();
    let mut last_error = "no peer could serve the content".to_string();
    loop {
        let released = state.released.notified();
        tokio::pin!(released);
        released.as_mut().enable();
        let slot = match choose(state, ctx, &hash, job.source, &tried) {
            Choice::Peer(slot) => slot,
            Choice::Busy => {
                drop(permit);
                released.await;
                let Ok(reacquired) = state.permits.clone().acquire_owned().await else {
                    return Err("pull worker stopped".to_string());
                };
                permit = reacquired;
                continue;
            }
            Choice::Exhausted => return Err(last_error),
        };
        let peer = slot.peer;
        tried.insert(peer);
        let Some(link) = state.sessions.link(&peer) else {
            continue;
        };
        let _active = ctx.activity.start(Transfer {
            direction: Direction::Received,
            path: job.need.path.as_str().to_string(),
            device: peer,
            at_ms: now_unix_ms(),
        });
        match pull_once(link.as_ref(), job, &hash, &tmp, &part).await {
            Ok(()) => return Ok((part, Some(peer))),
            Err(PullError::NotAvailable) => {
                state.skips.locked().insert((job.folder, hash, peer));
            }
            Err(PullError::HashMismatch) => {
                let _ = tokio::fs::remove_file(&part).await;
                last_error = "transfer content does not match the hash".to_string();
            }
            Err(error) => last_error = error.to_string(),
        }
    }
}

async fn reuse_local(
    state: &WorkerState,
    ctx: &Arc<FolderCtx>,
    hash: &ContentHash,
    part: &Path,
) -> bool {
    let Ok(candidates) = state
        .store
        .live_files_with_hash(ctx.spec.folder_id, hash, 16)
        .await
    else {
        return false;
    };
    let root = ctx.root.clone();
    let tmp = ctx.tmp_dir();
    let hash = *hash;
    let part = part.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let mut servable = crate::folder::serve::open_servable(&root, &hash, &candidates)?;
        std::fs::create_dir_all(&tmp).ok()?;
        let reuse = part.with_extension("reuse");
        let copied = std::fs::File::create(&reuse)
            .and_then(|mut target| {
                servable.copy_to(&mut target)?;
                target.sync_all()
            })
            .and_then(|()| crate::util::hash::compute_hash_blocking(&reuse))
            .is_ok_and(|copied| copied.hash == hash);
        if copied && std::fs::rename(&reuse, &part).is_ok() {
            return Some(());
        }
        let _ = std::fs::remove_file(&reuse);
        None
    })
    .await
    .ok()
    .flatten()
    .is_some()
}

async fn pull_once(
    link: &dyn Link,
    job: &Job,
    hash: &ContentHash,
    tmp: &Path,
    part: &Path,
) -> Result<(), PullError> {
    let expected = job.need.target.size;
    let (hasher, offset, sink) = {
        let tmp = tmp.to_path_buf();
        let part = part.to_path_buf();
        tokio::task::spawn_blocking(move || open_part(&tmp, &part, expected))
            .await
            .map_err(|e| PullError::Io(std::io::Error::other(e)))??
    };
    let mut hasher = hasher;
    let mut sink = tokio::fs::File::from_std(sink);
    let pulled = pull(
        link,
        job.folder,
        hash,
        offset,
        expected,
        &mut hasher,
        &mut sink,
    )
    .await;
    sink.flush().await?;
    let size = pulled?;
    sink.sync_all().await?;
    if sink.metadata().await?.len() != size {
        return Err(PullError::SizeMismatch);
    }
    Ok(())
}

fn open_part(
    tmp: &Path,
    part: &Path,
    expected: u64,
) -> std::io::Result<(blake3::Hasher, u64, std::fs::File)> {
    std::fs::create_dir_all(tmp)?;
    if std::fs::symlink_metadata(part).is_ok_and(|meta| !meta.is_file() || meta.len() > expected) {
        std::fs::remove_file(part)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(part)?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0u8; TRANSFER_CHUNK];
    let mut offset = 0u64;
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        offset += read as u64;
    }
    Ok((hasher, offset, file))
}
