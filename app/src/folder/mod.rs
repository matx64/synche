pub mod activity;
pub mod actor;
pub mod apply;
mod apply_remote;
pub mod author;
pub mod commit;
pub mod ignore;
pub mod links;
pub mod marker;
pub mod needs;
pub mod pull;
pub mod pull_worker;
pub mod resets;
pub mod scan;
pub mod serve;
pub mod sys;
pub mod walk;
pub mod watch;

pub use serve::{FolderFileServer, LocalFolderExchange, Offer, Offers};

#[cfg(test)]
mod tests;

use crate::git::{GitCapability, Repo};
use crate::model::{DeviceId, FolderId};
use crate::util::paths::RelativePath;
use crate::util::sync::{MutexExt, RwLockExt};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};
use thiserror::Error;
use tokio::sync::watch as tokio_watch;
use tokio::sync::{Notify, mpsc};

pub const DEFAULT_RESCAN_INTERVAL_MS: i64 = 3_600_000;
pub const ROOT_RETRY_INTERVAL_MS: i64 = 5_000;
pub const GUARD_RETRY_BACKOFF_MS: i64 = 1_000;
pub const GUARD_RETRY_BACKOFF_CAP_MS: i64 = 60_000;
pub const WATCH_LIMIT_RESCAN_INTERVAL_MS: i64 = 60_000;
pub const SCAN_CHUNK_ROWS: usize = 1000;
pub const GENERATION_BUMP_INTERVAL_MS: i64 = 60_000;
pub const TOMBSTONE_RETENTION_MS: i64 = 30 * 24 * 3_600_000;
pub const TOMBSTONE_GC_INTERVAL_MS: i64 = 6 * 3_600_000;
pub const RESET_DEBOUNCE_MS: u64 = 5_000;
pub const PULL_WORKER_CAP: usize = 16;
pub const PULL_PER_PEER_CAP: usize = 8;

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
    pub fn kind_text(&self) -> &'static str {
        match self {
            FolderStateKind::Scanning => "scanning",
            FolderStateKind::Active => "active",
            FolderStateKind::Paused(_) => "paused",
        }
    }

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

#[derive(Debug, Clone, Copy, Default)]
pub struct BatchOutcome {
    pub violations: usize,
    pub resync: bool,
}

#[derive(Debug)]
pub enum FolderMsg {
    Rescan,
    Wake,
    RemoteBatch(
        DeviceId,
        crate::net::messages::IndexBatch,
        tokio::sync::oneshot::Sender<BatchOutcome>,
    ),
    RecordsStored(Vec<crate::model::ReplicaId>),
    TrustReset(tokio::sync::oneshot::Sender<()>),
    PeerReady(DeviceId),
    PullDone {
        path: RelativePath,
        staged: PathBuf,
        from: Option<DeviceId>,
    },
    PullFailed {
        path: RelativePath,
        error: String,
    },
    Command(ApiCommand),
    #[cfg(test)]
    Quiesce(tokio::sync::oneshot::Sender<()>),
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
    repos: StdRwLock<Vec<Repo>>,
    local_worktrees: StdRwLock<Arc<[RelativePath]>>,
    pending_worktrees: StdMutex<BTreeSet<RelativePath>>,
    git_worktrees: StdMutex<BTreeMap<String, Vec<WorktreeView>>>,
    git_status: StdMutex<BTreeMap<String, RepoStatus>>,
    git_notes: StdMutex<BTreeMap<(GitNote, String), String>>,
    git_divergences: StdMutex<BTreeMap<String, BTreeMap<DeviceId, Vec<BranchDivergence>>>>,
    pub activity: activity::ActivityLog,
    watch_limit: AtomicBool,
    edited_repos: StdMutex<BTreeSet<String>>,
    signals: std::sync::OnceLock<Signals>,
    stop: tokio_watch::Sender<bool>,
}

#[derive(Clone)]
struct Signals {
    changes: tokio_watch::Sender<u64>,
    edits: Arc<Notify>,
    git_status: Arc<Notify>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeState {
    Synced,
    Pending,
    Local,
}

impl WorktreeState {
    pub fn kind_text(&self) -> &'static str {
        match self {
            WorktreeState::Synced => "synced",
            WorktreeState::Pending => "pending",
            WorktreeState::Local => "local",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeView {
    pub path: String,
    pub head: Option<String>,
    pub state: WorktreeState,
    pub note: Option<String>,
}

const HINT_PATH_CAP: usize = 4096;

fn deepest_repo<'a>(repos: &'a [Repo], path: &RelativePath) -> Option<&'a Repo> {
    repos
        .iter()
        .filter(|repo| {
            repo.path
                .as_ref()
                .is_none_or(|root| path == root || path.starts_with_dir(root))
        })
        .max_by_key(|repo| repo.path.as_ref().map_or(0, |root| root.as_str().len()))
}

pub(crate) fn covers_local_worktree(list: &[RelativePath], path: &RelativePath) -> bool {
    list.iter()
        .any(|root| path == root || path.starts_with_dir(root))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum GitNote {
    Capability,
    Removed,
    Fetch,
    Head,
    Worktree,
    Checkout,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchDivergence {
    pub branch: String,
    pub ahead: u32,
    pub behind: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoPeerStatus {
    pub device: DeviceId,
    pub ahead: u32,
    pub behind: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RepoStatus {
    pub head: String,
    pub dirty: Option<bool>,
    pub peers: Vec<RepoPeerStatus>,
}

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
            repos: StdRwLock::new(Vec::new()),
            local_worktrees: StdRwLock::new(Vec::new().into()),
            pending_worktrees: StdMutex::new(BTreeSet::new()),
            git_worktrees: StdMutex::new(BTreeMap::new()),
            git_status: StdMutex::new(BTreeMap::new()),
            git_notes: StdMutex::new(BTreeMap::new()),
            git_divergences: StdMutex::new(BTreeMap::new()),
            activity: activity::ActivityLog::default(),
            watch_limit: AtomicBool::new(false),
            edited_repos: StdMutex::new(BTreeSet::new()),
            signals: std::sync::OnceLock::new(),
            stop: tokio_watch::Sender::new(false),
        })
    }

    pub(crate) fn request_stop(&self) {
        self.stop.send_replace(true);
    }

    pub(crate) fn stopping(&self) -> bool {
        *self.stop.borrow()
    }

    pub(crate) fn stop_signal(&self) -> tokio_watch::Receiver<bool> {
        self.stop.subscribe()
    }

    pub(crate) async fn stopped(&self) {
        let _ = self.stop_signal().wait_for(|stop| *stop).await;
    }

    pub fn push_hints(&self, rescan: bool, paths: impl IntoIterator<Item = RelativePath>) {
        let mut buffer = self.hints.locked();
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
        std::mem::take(&mut *self.hints.locked())
    }

    pub fn repos(&self) -> Vec<Repo> {
        self.repos.reading().clone()
    }

    pub(crate) fn update_repos(&self, stale: impl Fn(&Repo) -> bool, found: Vec<Repo>) {
        let changed = {
            let mut repos = self.repos.writing();
            let mut next: Vec<Repo> = repos
                .iter()
                .filter(|repo| !stale(repo) && !found.iter().any(|new| new.path == repo.path))
                .cloned()
                .collect();
            next.extend(found);
            let changed =
                next.len() != repos.len() || next.iter().any(|repo| !repos.contains(repo));
            *repos = next;
            changed
        };
        if changed {
            self.notify_changed();
        }
    }

    pub fn set_git_note(&self, kind: GitNote, repo: &str, note: Option<String>) {
        let changed = {
            let mut notes = self.git_notes.locked();
            let key = (kind, repo.to_string());
            match note {
                Some(note) => notes.insert(key, note.clone()) != Some(note),
                None => notes.remove(&key).is_some(),
            }
        };
        if changed {
            self.notify_changed();
        }
    }

    pub fn git_note(&self, kind: GitNote, key: &str) -> Option<String> {
        self.git_notes
            .locked()
            .get(&(kind, key.to_string()))
            .cloned()
    }

    pub(crate) fn git_notes_of(&self, kind: GitNote) -> Vec<(String, String)> {
        self.git_notes
            .locked()
            .iter()
            .filter(|((found, _), _)| *found == kind)
            .map(|((_, key), note)| (key.clone(), note.clone()))
            .collect()
    }

    pub fn set_local_worktrees(&self, paths: Vec<RelativePath>) {
        let mut next: Vec<RelativePath> = paths;
        next.sort();
        next.dedup();
        let changed = self.local_worktrees.reading().iter().ne(next.iter());
        if changed {
            *self.local_worktrees.writing() = next.into();
            self.notify_changed();
        }
    }

    pub fn local_worktrees(&self) -> Arc<[RelativePath]> {
        self.local_worktrees.reading().clone()
    }

    pub fn is_local_worktree(&self, path: &RelativePath) -> bool {
        covers_local_worktree(&self.local_worktrees.reading(), path)
    }

    pub fn set_pending_worktrees(&self, paths: BTreeSet<RelativePath>) {
        let mut pending = self.pending_worktrees.locked();
        if *pending != paths {
            *pending = paths;
            drop(pending);
            self.notify_changed();
        }
    }

    pub fn pending_worktree_covering(&self, path: &RelativePath) -> bool {
        self.pending_worktrees
            .locked()
            .iter()
            .any(|root| path == root || path.starts_with_dir(root))
    }

    pub fn pending_worktrees(&self) -> BTreeSet<RelativePath> {
        self.pending_worktrees.locked().clone()
    }

    pub fn set_git_worktrees(&self, repo: &str, views: Vec<WorktreeView>) {
        let changed = {
            let mut all = self.git_worktrees.locked();
            match all.get(repo) {
                Some(current) if *current == views => false,
                _ => {
                    all.insert(repo.to_string(), views);
                    true
                }
            }
        };
        if changed {
            self.notify_changed();
        }
    }

    pub fn clear_git_worktrees(&self, repo: &str) {
        let changed = self.git_worktrees.locked().remove(repo).is_some();
        if changed {
            self.notify_changed();
        }
    }

    pub fn clear_repo_notes(&self, repo: &str) {
        let prefix = format!("{repo}\u{1}");
        let mut notes = self.git_notes.locked();
        let drop = notes
            .keys()
            .filter(|(kind, key)| {
                matches!(kind, GitNote::Checkout | GitNote::Fetch) && key.starts_with(&prefix)
            })
            .cloned()
            .collect::<Vec<_>>();
        let mut changed = false;
        for key in drop {
            changed |= notes.remove(&key).is_some();
        }
        if changed {
            self.notify_changed();
        }
    }

    pub fn git_worktrees(&self) -> BTreeMap<String, Vec<WorktreeView>> {
        self.git_worktrees.locked().clone()
    }

    pub fn git_status(&self) -> BTreeMap<String, RepoStatus> {
        self.git_status.locked().clone()
    }

    pub fn set_git_status(&self, repo: &str, status: RepoStatus) {
        let changed = {
            let mut all = self.git_status.locked();
            let changed = all.get(repo) != Some(&status);
            if changed {
                all.insert(repo.to_string(), status);
            }
            changed
        };
        if changed && let Some(signals) = self.signals.get() {
            signals.git_status.notify_one();
        }
    }

    pub(crate) fn mark_edited(
        &self,
        paths: Option<&[RelativePath]>,
        mut is_ignored: impl FnMut(&RelativePath) -> bool,
    ) {
        let edited: BTreeSet<String> = {
            let repos = self.repos.reading();
            let name = |repo: &Repo| {
                repo.path
                    .as_ref()
                    .map_or_else(String::new, |path| path.as_str().to_string())
            };
            match paths {
                None => repos.iter().map(name).collect(),
                Some(paths) => {
                    let mut edited = BTreeSet::new();
                    for path in paths {
                        let Some(repo) = deepest_repo(&repos, path).map(name) else {
                            continue;
                        };
                        if !edited.contains(&repo) && !is_ignored(path) {
                            edited.insert(repo);
                        }
                    }
                    edited
                }
            }
        };
        if edited.is_empty() {
            return;
        }
        self.edited_repos.locked().extend(edited);
        if let Some(signals) = self.signals.get() {
            signals.edits.notify_one();
        }
    }

    pub(crate) fn take_edited_repos(&self) -> BTreeSet<String> {
        std::mem::take(&mut *self.edited_repos.locked())
    }

    pub fn clear_git_status(&self, repo: &str) {
        self.git_status.locked().remove(repo);
    }

    pub fn git_divergences(&self) -> BTreeMap<String, BTreeMap<DeviceId, Vec<BranchDivergence>>> {
        self.git_divergences.locked().clone()
    }

    pub fn set_git_divergences(&self, repo: &str, device: DeviceId, rows: Vec<BranchDivergence>) {
        let changed = {
            let mut all = self.git_divergences.locked();
            let mut per_device = all.remove(repo).unwrap_or_default();
            let changed = per_device.get(&device) != Some(&rows);
            if rows.is_empty() {
                per_device.remove(&device);
            } else {
                per_device.insert(device, rows);
            }
            if !per_device.is_empty() {
                all.insert(repo.to_string(), per_device);
            }
            changed
        };
        if changed {
            self.notify_changed();
        }
    }

    pub fn clear_git_divergences(&self, repo: &str) {
        let changed = self.git_divergences.locked().remove(repo).is_some();
        if changed {
            self.notify_changed();
        }
    }

    pub fn clear_device_git(&self, device: DeviceId) {
        let marker = format!("\u{1}{}", crate::util::paths::device_id_text(device));
        let mut changed = false;
        {
            let mut all = self.git_divergences.locked();
            for per_device in all.values_mut() {
                changed |= per_device.remove(&device).is_some();
            }
            all.retain(|_, per_device| !per_device.is_empty());
        }
        {
            let mut notes = self.git_notes.locked();
            let drop = notes
                .keys()
                .filter(|(kind, key)| {
                    matches!(kind, GitNote::Head | GitNote::Fetch) && key.ends_with(&marker)
                })
                .cloned()
                .collect::<Vec<_>>();
            for key in drop {
                changed |= notes.remove(&key).is_some();
            }
        }
        if changed {
            self.notify_changed();
        }
    }

    pub fn warning(&self) -> Option<String> {
        self.status().warning.or_else(|| {
            let notes = self.git_notes.locked();
            let joined = notes.values().cloned().collect::<Vec<_>>().join("; ");
            (!joined.is_empty()).then_some(joined)
        })
    }

    pub fn note_watch_limit(&self) {
        self.watch_limit.store(true, Ordering::SeqCst);
    }

    pub fn take_watch_limit(&self) -> bool {
        self.watch_limit.swap(false, Ordering::SeqCst)
    }

    pub fn has_hints(&self) -> bool {
        !self.hints.locked().is_empty()
    }

    pub fn shared(&self, peer: &DeviceId) -> bool {
        self.shared_with.reading().contains(peer)
    }

    pub fn set_shared(&self, peer: DeviceId, on: bool) {
        let changed = {
            let mut set = self.shared_with.writing();
            if on {
                set.insert(peer)
            } else {
                set.remove(&peer)
            }
        };
        if changed {
            self.bump_epoch();
        }
    }

    pub fn peers(&self) -> Vec<DeviceId> {
        self.shared_with.reading().iter().copied().collect()
    }

    pub fn status(&self) -> FolderStatus {
        self.status_tx.borrow().clone()
    }

    pub fn publish(&self, update: impl FnOnce(&mut FolderStatus)) {
        self.status_tx.send_modify(update);
        self.notify_changed();
    }

    fn notify_changed(&self) {
        if let Some(signals) = self.signals.get() {
            signals.changes.send_modify(|revision| *revision += 1);
        }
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
        if stripped.as_os_str().is_empty() {
            return Some(None);
        }
        RelativePath::from_disk(stripped).ok().map(Some)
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
    pub git: GitCapability,
    pub worktree_hold_ms: i64,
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
            git: GitCapability::default(),
            worktree_hold_ms: needs::WORKTREE_HOLD_MS,
        }
    }
}

pub trait Puller: Send + Sync {
    fn request(
        &self,
        folder: FolderId,
        need: &crate::folder::needs::NeedRow,
        source: Option<DeviceId>,
    );

    fn forget(&self, folder: FolderId, peer: DeviceId) {
        let _ = (folder, peer);
    }

    fn pending(&self) -> bool {
        false
    }
}

pub struct FolderRegistry {
    folders: StdRwLock<HashMap<FolderId, Arc<FolderCtx>>>,
    senders: StdRwLock<HashMap<FolderId, mpsc::Sender<FolderMsg>>>,
    signals: Signals,
    resyncs: tokio::sync::broadcast::Sender<DeviceId>,
    resynced: StdMutex<HashMap<DeviceId, u64>>,
    links: links::Links,
}

impl FolderRegistry {
    pub fn new() -> Arc<FolderRegistry> {
        let (changes, _) = tokio::sync::watch::channel(0u64);
        Arc::new(FolderRegistry {
            folders: StdRwLock::new(HashMap::new()),
            senders: StdRwLock::new(HashMap::new()),
            signals: Signals {
                changes,
                edits: Arc::new(Notify::new()),
                git_status: Arc::new(Notify::new()),
            },
            resyncs: tokio::sync::broadcast::channel(64).0,
            resynced: StdMutex::new(HashMap::new()),
            links: links::Links::default(),
        })
    }

    pub fn links(&self) -> &links::Links {
        &self.links
    }

    pub fn changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.signals.changes.subscribe()
    }

    pub fn edits(&self) -> Arc<Notify> {
        self.signals.edits.clone()
    }

    pub fn git_status_changes(&self) -> Arc<Notify> {
        self.signals.git_status.clone()
    }

    pub fn resync_requests(&self) -> tokio::sync::broadcast::Receiver<DeviceId> {
        self.resyncs.subscribe()
    }

    pub fn claim_resync(&self, peer: DeviceId, revision: u64) -> bool {
        let mut resynced = self.resynced.locked();
        if resynced.get(&peer).is_some_and(|last| *last >= revision) {
            return false;
        }
        resynced.insert(peer, revision);
        true
    }

    pub fn resync(&self, peer: DeviceId) {
        let _ = self.resyncs.send(peer);
    }

    pub fn register(&self, ctx: Arc<FolderCtx>) {
        let _ = ctx.signals.set(self.signals.clone());
        self.folders.writing().insert(ctx.spec.folder_id, ctx);
        self.signals.changes.send_modify(|revision| *revision += 1);
    }

    pub fn register_sender(&self, folder_id: FolderId, sender: mpsc::Sender<FolderMsg>) {
        self.senders.writing().insert(folder_id, sender);
    }

    pub fn sender(&self, folder_id: FolderId) -> Option<mpsc::Sender<FolderMsg>> {
        self.senders.reading().get(&folder_id).cloned()
    }

    pub fn all_senders(&self) -> Vec<mpsc::Sender<FolderMsg>> {
        self.senders.reading().values().cloned().collect()
    }

    pub fn remove(&self, folder_id: FolderId) {
        self.folders.writing().remove(&folder_id);
        self.senders.writing().remove(&folder_id);
        self.signals.changes.send_modify(|revision| *revision += 1);
    }

    pub fn get(&self, folder_id: FolderId) -> Option<Arc<FolderCtx>> {
        self.folders.reading().get(&folder_id).cloned()
    }

    pub fn all(&self) -> Vec<Arc<FolderCtx>> {
        self.folders.reading().values().cloned().collect()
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
        self.ctx.request_stop();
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
    rel.as_str()
        .split('/')
        .any(|name| crate::git::resolves_to(name.as_ref(), marker::MARKER_DIR))
        || crate::git::is_never_synced(rel)
}
