use crate::folder::activity::{Direction, Transfer};
use crate::folder::commit::check_ancestors;
use crate::folder::commit::parked_path;
use crate::folder::sys::sig_of_meta;
use crate::folder::{FolderCtx, FolderMsg, FolderRegistry};
use crate::identity::{TrustStore, now_unix_ms};
use crate::model::{DeviceId, FileInfo, FolderId};
use crate::net::messages::{FolderState, IndexBatch};
use crate::net::session::{FolderExchange, Published};
use crate::net::transfer::FileServer;
use crate::store::Store;
use crate::util::hash::{ContentHash, FileSignature};
use crate::util::paths::RelativePath;
use crate::util::sync::MutexExt;
use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{broadcast, mpsc, watch};

pub const OUTBOUND_BATCH_ROWS: usize = 1000;
const OUTBOUND_BATCH_BYTES: usize = 1024 * 1024;
const STREAM_CHUNK_BYTES: usize = 64 * 1024;
const OFFER_CAP: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    pub folder_id: FolderId,
    pub name_hint: String,
    pub from: DeviceId,
    pub at_ms: i64,
}

#[derive(Default)]
pub struct Offers {
    inner: StdMutex<BTreeMap<FolderId, Offer>>,
}

impl Offers {
    pub fn record(&self, offer: Offer) {
        let mut inner = self.inner.locked();
        if inner.len() >= OFFER_CAP && !inner.contains_key(&offer.folder_id) {
            inner.pop_first();
        }
        inner.insert(offer.folder_id, offer);
    }

    pub fn remove(&self, folder_id: FolderId) -> Option<Offer> {
        self.inner.locked().remove(&folder_id)
    }

    pub fn list(&self) -> Vec<Offer> {
        self.inner.locked().values().cloned().collect()
    }
}

pub struct FolderFileServer {
    pub store: Arc<Store>,
    pub registry: Arc<FolderRegistry>,
}

impl FolderFileServer {
    fn root_for(&self, folder: FolderId) -> Option<PathBuf> {
        self.registry.get(folder).map(|ctx| ctx.root.clone())
    }
}

pub(crate) struct Servable {
    file: std::fs::File,
    size: u64,
    path: Option<RelativePath>,
}

impl Servable {
    pub(crate) fn copy_to(&mut self, target: &mut std::fs::File) -> std::io::Result<u64> {
        std::io::copy(&mut self.file, target)
    }
}

pub(crate) fn open_servable(
    root: &std::path::Path,
    hash: &ContentHash,
    candidates: &[Candidate],
) -> Option<Servable> {
    let open = |path: &std::path::Path| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(path)
                .ok()
        }
        #[cfg(not(unix))]
        {
            super::sys::open_file_nofollow(path).ok()
        }
    };
    for (rel, sig, _) in candidates {
        let Some(sig) = sig else { continue };
        if check_ancestors(root, rel).is_err() {
            continue;
        }
        let Some(file) = open(&root.join(rel.as_str())) else {
            continue;
        };
        let Ok(meta) = file.metadata() else { continue };
        let stat = sig_of_meta(&meta);
        if stat.is_regular() && stat.sig() == *sig {
            return Some(Servable {
                file,
                size: stat.size,
                path: Some(rel.clone()),
            });
        }
    }
    let parked = parked_path(&root.join(".synche/tmp/parked"), hash);
    let file = open(&parked)?;
    let stat = sig_of_meta(&file.metadata().ok()?);
    stat.is_regular().then_some(Servable {
        file,
        size: stat.size,
        path: None,
    })
}

pub(crate) type Candidate = (RelativePath, Option<FileSignature>, u64);

impl FolderFileServer {
    async fn servable(&self, folder: FolderId, hash: &ContentHash) -> Option<Servable> {
        let root = self.root_for(folder)?;
        let candidates = self
            .store
            .live_files_with_hash(folder, hash, 16)
            .await
            .ok()?;
        let hash = *hash;
        tokio::task::spawn_blocking(move || open_servable(&root, &hash, &candidates))
            .await
            .ok()
            .flatten()
    }
}

#[async_trait::async_trait]
impl FileServer for FolderFileServer {
    async fn lookup(&self, folder: FolderId, hash: &ContentHash) -> Option<u64> {
        self.servable(folder, hash).await.map(|s| s.size)
    }

    async fn stream(
        &self,
        peer: DeviceId,
        folder: FolderId,
        hash: &ContentHash,
        offset: u64,
        tx: &mut crate::net::link::BoxSend,
    ) -> io::Result<()> {
        let Some(servable) = self.servable(folder, hash).await else {
            return Err(io::Error::new(io::ErrorKind::NotFound, "hash not served"));
        };
        let size = servable.size;
        if size < offset {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "offset past end",
            ));
        }
        let ctx = self.registry.get(folder);
        let transfer = servable.path.map(|path| Transfer {
            direction: Direction::Sent,
            path: path.as_str().to_string(),
            device: peer,
            at_ms: now_unix_ms(),
        });
        let activity = ctx.as_ref().map(|ctx| &ctx.activity).zip(transfer);
        let _active = activity
            .as_ref()
            .map(|(log, transfer)| log.start(transfer.clone()));
        let mut file = tokio::fs::File::from_std(servable.file);
        AsyncSeekExt::seek(&mut file, std::io::SeekFrom::Start(offset)).await?;
        let mut buffer = vec![0u8; STREAM_CHUNK_BYTES];
        let mut sent = offset;
        loop {
            let read = file.read(&mut buffer).await?;
            if read == 0 {
                break;
            }
            tx.write_all(&buffer[..read])
                .await
                .map_err(|e| io::Error::other(e.to_string()))?;
            sent += read as u64;
            if sent >= size {
                break;
            }
        }
        if sent >= size
            && let Some((log, transfer)) = &activity
        {
            log.record(Transfer {
                at_ms: now_unix_ms(),
                ..transfer.clone()
            });
        }
        Ok(())
    }
}

pub struct LocalFolderExchange {
    pub registry: Arc<FolderRegistry>,
    pub store: Arc<Store>,
    pub trust: Arc<TrustStore>,
    pub offers: Arc<Offers>,
    pub clock: Arc<dyn crate::folder::WallClock>,
}

pub(crate) async fn missing_key_accepted(
    store: &Store,
    trust: &TrustStore,
    folder: FolderId,
) -> bool {
    let Ok(flagged) = store.records_missing_keys().await else {
        return false;
    };
    for key in &flagged {
        if trust.key_accepted(folder, key).await {
            return true;
        }
    }
    false
}

pub(crate) async fn resync_peer(
    store: &Store,
    registry: &FolderRegistry,
    peer: &DeviceId,
    revision: u64,
) {
    if !registry.claim_resync(*peer, revision) {
        return;
    }
    if let Err(e) = store.mark_replicas_resync(peer, None).await {
        tracing::warn!("could not request a record resend from {peer}: {e}");
        return;
    }
    registry.resync(*peer);
}

async fn build_state(
    store: &Store,
    trust: &Arc<TrustStore>,
    registry: &FolderRegistry,
    ctx: &FolderCtx,
    peer: &DeviceId,
) -> Option<FolderState> {
    let folder = ctx.spec.folder_id;
    let row = store.folder_row(folder).await.ok().flatten()?;
    let status = ctx.status();
    #[cfg(test)]
    crate::sim::holds::wait("entry_build", trust.local_id(), folder).await;
    let progress = store.progress_for(folder, peer).await.ok().flatten();
    let vouches = trust
        .folder_vouches_for_peer(folder, peer)
        .await
        .unwrap_or_default();
    Some(FolderState {
        folder_id: folder,
        shared: ctx.shared(peer),
        name_hint: ctx.spec.name.clone(),
        index_id: row.index_id,
        max_seq: status.max_seq.max(row.max_seq),
        progress,
        vouches,
        epoch: status.epoch,
        restart: false,
        paused: status.paused(),
        worktree: registry.links().get(folder).is_some(),
    })
}

#[async_trait::async_trait]
impl FolderExchange for LocalFolderExchange {
    async fn advertise(&self, peer: &DeviceId) -> Vec<FolderState> {
        let mut out = Vec::new();
        for ctx in self.registry.all() {
            if !ctx.shared(peer) {
                continue;
            }
            if let Some(state) =
                build_state(&self.store, &self.trust, &self.registry, &ctx, peer).await
            {
                out.push(state);
            }
        }
        out.sort_by_key(|state| state.folder_id);
        out
    }

    fn shared(&self, peer: &DeviceId, folder: FolderId) -> bool {
        self.registry
            .get(folder)
            .map(|ctx| ctx.shared(peer))
            .unwrap_or(false)
    }

    async fn entry(&self, peer: &DeviceId, folder: FolderId) -> Option<FolderState> {
        let ctx = self.registry.get(folder)?;
        build_state(&self.store, &self.trust, &self.registry, &ctx, peer).await
    }

    fn published(&self, peer: &DeviceId, folder: FolderId) -> Option<Published> {
        let ctx = self.registry.get(folder)?;
        let status = ctx.status();
        Some(Published {
            shared: ctx.shared(peer),
            paused: status.paused(),
            epoch: status.epoch,
            index_id: status.index_id,
            max_seq: status.max_seq,
        })
    }

    fn shared_folders(&self, peer: &DeviceId) -> Vec<FolderId> {
        self.registry
            .all()
            .into_iter()
            .filter(|ctx| ctx.shared(peer))
            .map(|ctx| ctx.spec.folder_id)
            .collect()
    }

    fn changes(&self) -> Option<watch::Receiver<u64>> {
        Some(self.registry.changes())
    }

    async fn index_rotated(&self, folder: FolderId) {
        let Some(ctx) = self.registry.get(folder) else {
            return;
        };
        if let Ok(Some(index_id)) = self.store.folder_index_id(folder).await {
            ctx.publish(|status| status.index_id = index_id);
        }
    }

    async fn peer_ready(&self, peer: &DeviceId, folder: FolderId) {
        if let Some(sender) = self.registry.sender(folder) {
            let _ = sender.send(FolderMsg::PeerReady(*peer)).await;
        }
    }

    async fn vouches_changed(&self, peer: &DeviceId, folder: FolderId) -> bool {
        let revision = self.trust.revision();
        let Some(ctx) = self.registry.get(folder) else {
            return false;
        };
        if !missing_key_accepted(&self.store, &self.trust, folder).await {
            return false;
        }
        if let Some(sender) = self.registry.sender(folder) {
            let (done, reset) = tokio::sync::oneshot::channel();
            if sender.send(FolderMsg::TrustReset(done)).await.is_ok() {
                let _ = reset.await;
            }
        }
        let peers = ctx.peers();
        for other in &peers {
            resync_peer(&self.store, &self.registry, other, revision).await;
        }
        peers.contains(peer)
    }

    fn resync_requests(&self) -> Option<broadcast::Receiver<DeviceId>> {
        Some(self.registry.resync_requests())
    }

    fn is_worktree(&self, folder: FolderId) -> bool {
        self.registry.links().get(folder).is_some()
    }

    fn offer(&self, peer: &DeviceId, entry: &FolderState) {
        if entry.worktree || self.registry.get(entry.folder_id).is_some() {
            return;
        }
        self.offers.record(Offer {
            folder_id: entry.folder_id,
            name_hint: entry.name_hint.clone(),
            from: *peer,
            at_ms: self.clock.now_ms(),
        });
    }

    async fn outbound(
        &self,
        _peer: &DeviceId,
        peer_entry: &FolderState,
        incremental: bool,
    ) -> mpsc::Receiver<IndexBatch> {
        let (tx, rx) = mpsc::channel::<IndexBatch>(4);
        let folder = peer_entry.folder_id;
        let Some(ctx) = self.registry.get(folder) else {
            return rx;
        };
        let row = match self.store.folder_row(folder).await {
            Ok(Some(row)) => row,
            _ => return rx,
        };
        let resume = incremental
            && peer_entry
                .progress
                .is_some_and(|(index_id, _)| index_id == row.index_id);
        let from_seq = if resume {
            peer_entry
                .progress
                .map(|(_, last_seq)| last_seq)
                .unwrap_or(0)
        } else {
            0
        };
        let epoch = ctx.status().epoch;
        let store = self.store.clone();
        tokio::spawn(async move {
            let batch = |files: Vec<FileInfo>, last_seq: u64| IndexBatch {
                folder_id: folder,
                index_id: row.index_id,
                files,
                last_seq,
                epoch,
            };
            let mut cursor = from_seq;
            let mut sent_any = false;
            loop {
                let page = match store
                    .shared_files_above_seq(folder, cursor, OUTBOUND_BATCH_ROWS as i64)
                    .await
                {
                    Ok(page) => page,
                    Err(e) => {
                        tracing::warn!("could not page the index of folder {folder}: {e}");
                        return;
                    }
                };
                let Some(last) = page.last().map(|row| row.file.seq) else {
                    break;
                };
                let full = page.len() == OUTBOUND_BATCH_ROWS;
                cursor = last;
                let mut files = Vec::new();
                let mut bytes = 0usize;
                for file in page.into_iter().map(|row| row.file) {
                    bytes += postcard::experimental::serialized_size(&file).unwrap_or(0);
                    let seq = file.seq;
                    files.push(file);
                    if bytes >= OUTBOUND_BATCH_BYTES {
                        if tx
                            .send(batch(std::mem::take(&mut files), seq))
                            .await
                            .is_err()
                        {
                            return;
                        }
                        sent_any = true;
                        bytes = 0;
                    }
                }
                if let Some(seq) = files.last().map(|file| file.seq) {
                    if tx.send(batch(files, seq)).await.is_err() {
                        return;
                    }
                    sent_any = true;
                }
                if !full {
                    break;
                }
            }
            if !sent_any {
                let _ = tx.send(batch(Vec::new(), row.max_seq)).await;
            }
        });
        rx
    }

    async fn forward_batch(
        &self,
        peer: &DeviceId,
        batch: IndexBatch,
    ) -> crate::net::session::Applied {
        let Some(sender) = self.registry.sender(batch.folder_id) else {
            return crate::net::session::Applied::default();
        };
        let (done, applied) = tokio::sync::oneshot::channel();
        if sender
            .send(FolderMsg::RemoteBatch(*peer, batch, done))
            .await
            .is_err()
        {
            return crate::net::session::Applied::default();
        }
        applied
            .await
            .map(|outcome| crate::net::session::Applied {
                violations: outcome.violations,
                resync: outcome.resync,
            })
            .unwrap_or_default()
    }

    async fn records_stored(&self, replicas: &[crate::model::ReplicaId]) {
        for sender in self.registry.all_senders() {
            let _ = sender
                .send(FolderMsg::RecordsStored(replicas.to_vec()))
                .await;
        }
    }
}
