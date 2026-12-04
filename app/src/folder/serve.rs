use crate::folder::commit::check_ancestors;
use crate::folder::commit::parked_path;
use crate::folder::sys::sig_of_meta;
use crate::folder::{FolderCtx, FolderMsg, FolderRegistry};
use crate::identity::TrustStore;
use crate::identity::Vouch;
use crate::model::{DeviceId, FileInfo, FolderId};
use crate::net::messages::{FolderState, IndexBatch};
use crate::net::session::FolderExchange;
use crate::net::transfer::FileServer;
use crate::store::Store;
use crate::util::hash::{ContentHash, FileSignature};
use crate::util::paths::RelativePath;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::mpsc;

pub const OUTBOUND_BATCH_ROWS: usize = 1000;
const STREAM_CHUNK_BYTES: usize = 64 * 1024;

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
}

pub(crate) fn open_servable(
    root: &std::path::Path,
    hash: &ContentHash,
    candidates: &[Candidate],
) -> Option<Servable> {
    use std::os::unix::fs::OpenOptionsExt;
    let open = |path: &std::path::Path| {
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
            .ok()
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
            });
        }
    }
    let parked = parked_path(&root.join(".synche/tmp/parked"), hash);
    let file = open(&parked)?;
    let stat = sig_of_meta(&file.metadata().ok()?);
    stat.is_regular().then_some(Servable {
        file,
        size: stat.size,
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
        Ok(())
    }
}

pub struct LocalFolderExchange {
    pub registry: Arc<FolderRegistry>,
    pub store: Arc<Store>,
    pub trust: Arc<TrustStore>,
}

async fn build_state(
    store: &Store,
    trust: &Arc<TrustStore>,
    ctx: &FolderCtx,
    peer: &DeviceId,
) -> Option<FolderState> {
    let folder = ctx.spec.folder_id;
    let row = store.folder_row(folder).await.ok().flatten()?;
    let status = ctx.status();
    let progress = store.progress_for(folder, peer).await.ok().flatten();
    let vouches = trust
        .folder_vouches_for_peer(folder, peer)
        .await
        .unwrap_or_default();
    Some(FolderState {
        folder_id: folder,
        shared: true,
        name_hint: ctx.spec.name.clone(),
        index_id: row.index_id,
        max_seq: status.max_seq.max(row.max_seq),
        progress,
        vouches,
        epoch: status.epoch,
        restart: false,
        paused: status.paused(),
    })
}

impl LocalFolderExchange {
    fn initial_state(&self, ctx: &FolderCtx, folder: FolderId) -> FolderState {
        let status = ctx.status();
        FolderState {
            folder_id: folder,
            shared: true,
            name_hint: ctx.spec.name.clone(),
            index_id: status.index_id,
            max_seq: status.max_seq,
            progress: None,
            vouches: Vec::<Vouch>::new(),
            epoch: status.epoch,
            restart: false,
            paused: status.paused(),
        }
    }
}

#[async_trait::async_trait]
impl FolderExchange for LocalFolderExchange {
    async fn advertise(&self, peer: &DeviceId) -> Vec<FolderState> {
        let mut out = Vec::new();
        for ctx in self.registry.all() {
            if !ctx.shared(peer) {
                continue;
            }
            if let Some(state) = build_state(&self.store, &self.trust, &ctx, peer).await {
                out.push(state);
            }
        }
        out
    }

    fn shared(&self, peer: &DeviceId, folder: FolderId) -> bool {
        self.registry
            .get(folder)
            .map(|ctx| ctx.shared(peer))
            .unwrap_or(false)
    }

    fn watch(
        &self,
        peer: &DeviceId,
        folder: FolderId,
    ) -> Option<tokio::sync::watch::Receiver<FolderState>> {
        let ctx = self.registry.get(folder)?;
        if !ctx.shared(peer) {
            return None;
        }
        let (tx, rx) = tokio::sync::watch::channel(self.initial_state(&ctx, folder));
        let mut status_rx = ctx.status_tx.subscribe();
        let store = self.store.clone();
        let trust = self.trust.clone();
        let peer = *peer;
        tokio::spawn(async move {
            loop {
                if tx.is_closed() {
                    break;
                }
                if let Some(state) = build_state(&store, &trust, &ctx, &peer).await {
                    tx.send_if_modified(|current| {
                        if *current == state {
                            false
                        } else {
                            *current = state;
                            true
                        }
                    });
                }
                tokio::select! {
                    changed = status_rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                    }
                    _ = tx.closed() => break,
                }
            }
        });
        Some(rx)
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
            let mut cursor = from_seq;
            let mut sent_any = false;
            loop {
                let page = match store
                    .files_above_seq(folder, cursor, OUTBOUND_BATCH_ROWS as i64)
                    .await
                {
                    Ok(page) => page,
                    Err(_) => return,
                };
                let Some(last) = page.last().map(|row| row.file.seq) else {
                    break;
                };
                let full = page.len() == OUTBOUND_BATCH_ROWS;
                cursor = last;
                let files: Vec<FileInfo> = page
                    .into_iter()
                    .filter(|row| !row.ignored)
                    .map(|row| row.file)
                    .collect();
                if !files.is_empty() {
                    let last_seq = files.iter().map(|file| file.seq).max().unwrap_or(last);
                    let batch = IndexBatch {
                        folder_id: folder,
                        index_id: row.index_id,
                        files,
                        last_seq,
                        epoch,
                    };
                    if tx.send(batch).await.is_err() {
                        return;
                    }
                    sent_any = true;
                }
                if !full {
                    break;
                }
            }
            if !sent_any {
                let batch = IndexBatch {
                    folder_id: folder,
                    index_id: row.index_id,
                    files: Vec::new(),
                    last_seq: row.max_seq,
                    epoch,
                };
                let _ = tx.send(batch).await;
            }
        });
        rx
    }

    async fn forward_batch(&self, peer: &DeviceId, batch: IndexBatch) -> usize {
        let Some(sender) = self.registry.sender(batch.folder_id) else {
            return 0;
        };
        let (done, applied) = tokio::sync::oneshot::channel();
        if sender
            .send(FolderMsg::RemoteBatch(*peer, batch, done))
            .await
            .is_err()
        {
            return 0;
        }
        applied.await.unwrap_or(0)
    }
}
