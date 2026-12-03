pub mod actor;
pub mod apply;
pub mod author;
pub mod commit;
pub mod ignore;
pub mod marker;
pub mod needs;
pub mod pull;
pub mod scan;
pub mod serve;
pub mod sys;
pub mod watch;

#[cfg(test)]
mod tests;

use crate::model::{DeviceId, FolderId};
use crate::util::paths::RelativePath;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};
use thiserror::Error;
use tokio::sync::mpsc;
use tokio::sync::watch as tokio_watch;

pub const DEFAULT_RESCAN_INTERVAL_MS: i64 = 3_600_000;
pub const WATCH_LIMIT_RESCAN_INTERVAL_MS: i64 = 60_000;
pub const SCAN_CHUNK_ROWS: usize = 1000;
pub const GENERATION_BUMP_INTERVAL_MS: i64 = 60_000;

static EPOCH_COUNTER: AtomicU64 = AtomicU64::new(1);

pub fn next_epoch() -> u64 {
    EPOCH_COUNTER.fetch_add(1, Ordering::SeqCst)
}

pub trait WallClock: Send + Sync {
    fn now_ms(&self) -> i64;
}

pub struct SystemClock;

impl WallClock for SystemClock {
    fn now_ms(&self) -> i64 {
        crate::identity::now_unix_ms()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderSpec {
    pub folder_id: FolderId,
    pub name: String,
    pub ignore_patterns: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FolderStateKind {
    Scanning,
    Active,
    Paused(String),
}

impl FolderStateKind {
    pub fn paused_reason(&self) -> Option<&str> {
        match self {
            FolderStateKind::Paused(reason) => Some(reason),
            _ => None,
        }
    }

    pub fn paused(&self) -> bool {
        !matches!(self, FolderStateKind::Active)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderStatus {
    pub epoch: u64,
    pub state: FolderStateKind,
    pub max_seq: u64,
    pub index_id: u64,
    pub warning: Option<String>,
}

impl FolderStatus {
    pub fn paused(&self) -> bool {
        !matches!(self.state, FolderStateKind::Active)
    }
}

#[derive(Debug)]
pub enum FolderMsg {
    Rescan,
    Wake,
    RemoteBatch(DeviceId, crate::net::messages::IndexBatch),
    PullDone { path: RelativePath, staged: PathBuf },
    PullFailed { path: RelativePath, error: String },
    Command(ApiCommand),
    Shutdown,
}

#[derive(Debug)]
pub enum ApiCommand {
    ResolveConflict {
        copy_path: RelativePath,
        action: ResolveAction,
    },
    Pause,
    Resume,
    Readopt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveAction {
    KeepMine,
    KeepTheirs,
}

#[derive(Debug, Error)]
pub enum FolderError {
    #[error(transparent)]
    Store(#[from] crate::store::StoreError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub struct FolderCtx {
    pub spec: FolderSpec,
    pub root: PathBuf,
    pub status_tx: tokio_watch::Sender<FolderStatus>,
    _status_rx: tokio_watch::Receiver<FolderStatus>,
    pub shared_with: StdRwLock<HashSet<DeviceId>>,
    hints: StdMutex<HintBuffer>,
    watch_limit: AtomicBool,
}

const HINT_PATH_CAP: usize = 4096;

#[derive(Default)]
pub struct HintBuffer {
    pub rescan: bool,
    pub paths: HashSet<RelativePath>,
}

impl HintBuffer {
    pub fn is_empty(&self) -> bool {
        !self.rescan && self.paths.is_empty()
    }
}

impl FolderCtx {
    pub fn new(spec: FolderSpec, root: PathBuf) -> Arc<FolderCtx> {
        let epoch = next_epoch();
        let (status_tx, status_rx) = tokio_watch::channel(FolderStatus {
            epoch,
            state: FolderStateKind::Scanning,
            max_seq: 0,
            index_id: 0,
            warning: None,
        });
        Arc::new(FolderCtx {
            spec,
            root,
            status_tx,
            _status_rx: status_rx,
            shared_with: StdRwLock::new(HashSet::new()),
            hints: StdMutex::new(HintBuffer::default()),
            watch_limit: AtomicBool::new(false),
        })
    }

    pub fn push_hints(&self, rescan: bool, paths: impl IntoIterator<Item = RelativePath>) {
        let Ok(mut buffer) = self.hints.lock() else {
            return;
        };
        buffer.rescan |= rescan;
        for path in paths {
            if buffer.rescan {
                break;
            }
            buffer.paths.insert(path);
            if buffer.paths.len() > HINT_PATH_CAP {
                buffer.rescan = true;
            }
        }
        if buffer.rescan {
            buffer.paths.clear();
        }
    }

    pub fn take_hints(&self) -> HintBuffer {
        self.hints
            .lock()
            .map(|mut buffer| std::mem::take(&mut *buffer))
            .unwrap_or_default()
    }

    pub fn note_watch_limit(&self) {
        self.watch_limit.store(true, Ordering::SeqCst);
    }

    pub fn take_watch_limit(&self) -> bool {
        self.watch_limit.swap(false, Ordering::SeqCst)
    }

    pub fn has_hints(&self) -> bool {
        self.hints
            .lock()
            .map(|buffer| !buffer.is_empty())
            .unwrap_or(false)
    }

    pub fn shared(&self, peer: &DeviceId) -> bool {
        self.shared_with
            .read()
            .map(|s| s.contains(peer))
            .unwrap_or(false)
    }

    pub fn set_shared(&self, peer: DeviceId, on: bool) {
        if let Ok(mut set) = self.shared_with.write() {
            if on {
                set.insert(peer);
            } else {
                set.remove(&peer);
            }
        }
    }

    pub fn status(&self) -> FolderStatus {
        self.status_tx.borrow().clone()
    }

    pub fn publish(&self, update: impl FnOnce(&mut FolderStatus)) {
        let mut status = self.status_tx.borrow().clone();
        update(&mut status);
        let _ = self.status_tx.send(status);
    }

    pub fn bump_epoch(&self) {
        self.publish(|s| s.epoch = next_epoch());
    }

    pub fn tmp_dir(&self) -> PathBuf {
        self.root.join(".synche/tmp")
    }

    pub fn parked_dir(&self) -> PathBuf {
        self.root.join(".synche/tmp/parked")
    }

    pub fn abs(&self, rel: &RelativePath) -> PathBuf {
        self.root.join(rel.as_str())
    }

    pub fn strip_root(&self, path: &std::path::Path) -> Option<Option<RelativePath>> {
        let stripped = path.strip_prefix(&self.root).ok()?;
        let text = stripped.to_str()?;
        if text.is_empty() {
            return Some(None);
        }
        RelativePath::try_from(text.to_string()).ok().map(Some)
    }
}

pub struct FolderOptions {
    pub chunk_rows: usize,
    pub generation_bump_interval_ms: i64,
    pub rescan_interval_ms: i64,
    pub start_watcher: bool,
    pub clock: Arc<dyn WallClock>,
    pub puller: Option<Arc<dyn Puller>>,
    pub holdoff: Arc<AtomicBool>,
}

impl Default for FolderOptions {
    fn default() -> Self {
        Self {
            chunk_rows: SCAN_CHUNK_ROWS,
            generation_bump_interval_ms: GENERATION_BUMP_INTERVAL_MS,
            rescan_interval_ms: DEFAULT_RESCAN_INTERVAL_MS,
            start_watcher: true,
            clock: Arc::new(SystemClock),
            puller: None,
            holdoff: Arc::new(AtomicBool::new(false)),
        }
    }
}

pub trait Puller: Send + Sync {
    fn request(&self, folder: FolderId, need: &crate::folder::needs::NeedRow);
}

#[derive(Default)]
pub struct FolderRegistry {
    folders: StdRwLock<HashMap<FolderId, Arc<FolderCtx>>>,
    senders: StdRwLock<HashMap<FolderId, mpsc::Sender<FolderMsg>>>,
    violations: StdMutex<HashMap<DeviceId, usize>>,
}

impl FolderRegistry {
    pub fn new() -> Arc<FolderRegistry> {
        Arc::new(FolderRegistry::default())
    }

    pub fn note_violations(&self, peer: DeviceId, count: usize) {
        if count == 0 {
            return;
        }
        if let Ok(mut map) = self.violations.lock() {
            *map.entry(peer).or_insert(0) += count;
        }
    }

    pub fn take_violations(&self, peer: &DeviceId) -> usize {
        self.violations
            .lock()
            .ok()
            .and_then(|mut map| map.remove(peer))
            .unwrap_or(0)
    }

    pub fn register(&self, ctx: Arc<FolderCtx>) {
        if let Ok(mut folders) = self.folders.write() {
            folders.insert(ctx.spec.folder_id, ctx);
        }
    }

    pub fn register_sender(&self, folder_id: FolderId, sender: mpsc::Sender<FolderMsg>) {
        if let Ok(mut senders) = self.senders.write() {
            senders.insert(folder_id, sender);
        }
    }

    pub fn sender(&self, folder_id: FolderId) -> Option<mpsc::Sender<FolderMsg>> {
        self.senders
            .read()
            .ok()
            .and_then(|s| s.get(&folder_id).cloned())
    }

    pub fn remove(&self, folder_id: FolderId) {
        if let Ok(mut folders) = self.folders.write() {
            folders.remove(&folder_id);
        }
        if let Ok(mut senders) = self.senders.write() {
            senders.remove(&folder_id);
        }
    }

    pub fn get(&self, folder_id: FolderId) -> Option<Arc<FolderCtx>> {
        self.folders
            .read()
            .ok()
            .and_then(|f| f.get(&folder_id).cloned())
    }

    pub fn all(&self) -> Vec<Arc<FolderCtx>> {
        self.folders
            .read()
            .map(|f| f.values().cloned().collect())
            .unwrap_or_default()
    }
}

pub struct FolderHandle {
    pub ctx: Arc<FolderCtx>,
    pub msgs: mpsc::Sender<FolderMsg>,
    pub status: tokio_watch::Receiver<FolderStatus>,
    pub join: tokio::task::JoinHandle<()>,
}

impl FolderHandle {
    pub fn status_value(&self) -> FolderStatus {
        self.ctx.status()
    }

    pub async fn shutdown(self) {
        let _ = self.msgs.send(FolderMsg::Shutdown).await;
        let _ = self.join.await;
    }
}

pub struct SpawnArgs {
    pub spec: FolderSpec,
    pub root: PathBuf,
    pub store: Arc<crate::store::Store>,
    pub device: DeviceId,
    pub trust: Arc<crate::identity::TrustStore>,
    pub registry: Arc<FolderRegistry>,
    pub options: FolderOptions,
    pub mailbox: usize,
}

pub fn spawn(args: SpawnArgs) -> FolderHandle {
    let ctx = FolderCtx::new(args.spec.clone(), args.root.clone());
    args.registry.register(ctx.clone());
    let (msgs, rx) = mpsc::channel(args.mailbox);
    args.registry
        .register_sender(ctx.spec.folder_id, msgs.clone());
    let status = ctx.status_tx.subscribe();
    let actor = actor::FolderActor::new(ctx.clone(), args, msgs.clone());
    let join = tokio::spawn(actor.run(rx));
    FolderHandle {
        ctx,
        msgs,
        status,
        join,
    }
}

pub fn is_permanently_excluded(rel: &RelativePath) -> bool {
    let mut components = rel.as_str().split('/');
    if components.next() == Some(".synche") {
        return true;
    }
    rel.as_str().split('/').any(|c| c == ".git")
}

pub fn is_bare_repository(dir: &std::path::Path) -> bool {
    dir.join("HEAD").is_file() && dir.join("objects").is_dir() && dir.join("refs").is_dir()
}
