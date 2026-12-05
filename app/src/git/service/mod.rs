mod command;
mod fetch;
pub mod helper;
mod pipe;
pub mod remotes;
mod serve;
mod socket;
mod state;
mod watch;

#[cfg(test)]
mod tests;

use crate::folder::{FolderCtx, FolderRegistry, FolderStateKind};
use crate::git::{GitCapability, RepoKind};
use crate::identity::TrustStore;
use crate::model::{DeviceId, FolderId};
use crate::net::git_port::{Attachment, GitPeer, GitPipe, MAX_OUTBOUND_GIT};
use crate::net::link::Link;
use crate::net::messages::{GitOpen, GitReply, RepoState};
use crate::store::Store;
use crate::util::sync::MutexExt;
use async_trait::async_trait;
use command::{GitError, WorkTree};
use fetch::{HelperPaths, SyncError};
use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Mutex as TokioMutex, Semaphore, mpsc, watch as signal};
use tokio::task::JoinSet;
use tokio::time::{MissedTickBehavior, timeout};
use watch::RepoWatcher;

const RECHECK_INTERVAL: Duration = Duration::from_secs(60);
const SCAN_POLL: Duration = Duration::from_secs(1);
const HELPER_DEADLINE: Duration = Duration::from_secs(10);
const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(5);
const MAX_PEER_REPOS: usize = 1024;

pub struct GitDeps {
    pub registry: Arc<FolderRegistry>,
    pub store: Arc<Store>,
    pub trust: Arc<TrustStore>,
    pub capability: GitCapability,
    pub bin_dir: PathBuf,
    pub socket: PathBuf,
    pub helper: PathBuf,
}

pub fn socket_path(data_dir: &Path) -> PathBuf {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute() && path.is_dir());
    match runtime {
        Some(runtime) => {
            let hash = blake3::hash(data_dir.as_os_str().as_encoded_bytes()).to_hex();
            runtime.join(format!("synche/git-{}.sock", &hash[..16]))
        }
        None => data_dir.join("run/git.sock"),
    }
}

type RepoKey = (FolderId, String);

struct Local {
    tree: WorkTree,
    state: Option<RepoState>,
    dirty: bool,
    refreshing: bool,
}

struct Heard {
    state: RepoState,
    revision: u64,
    fresh: bool,
    done: bool,
    running: bool,
}

struct Peer {
    serial: u64,
    name: String,
    link: Arc<dyn Link>,
    outbound: Arc<Semaphore>,
    heard: HashMap<RepoKey, Heard>,
}

struct Job {
    state: RepoState,
    name: String,
    revision: u64,
    fresh: bool,
}

pub struct GitService {
    me: Weak<GitService>,
    registry: Arc<FolderRegistry>,
    store: Arc<Store>,
    trust: Arc<TrustStore>,
    capability: GitCapability,
    helper: HelperPaths,
    version: signal::Sender<u64>,
    stop: signal::Sender<bool>,
    repos: Mutex<HashMap<RepoKey, Local>>,
    locks: Mutex<HashMap<RepoKey, Arc<TokioMutex<()>>>>,
    peers: Mutex<HashMap<DeviceId, Peer>>,
    sessions: Mutex<u64>,
    tasks: Mutex<Option<JoinSet<()>>>,
}

impl GitService {
    pub fn start(deps: GitDeps) -> io::Result<Arc<Self>> {
        install_helper(&deps.bin_dir, &deps.helper)?;
        let listener = socket::bind(&deps.socket)?;
        let (changed_tx, changed_rx) = mpsc::unbounded_channel();
        let watcher = RepoWatcher::new(changed_tx)?;
        let service = Arc::new_cyclic(|me| Self {
            me: me.clone(),
            registry: deps.registry,
            store: deps.store,
            trust: deps.trust,
            capability: deps.capability,
            helper: HelperPaths {
                bin_dir: deps.bin_dir,
                socket: deps.socket,
            },
            version: signal::channel(0).0,
            stop: signal::channel(false).0,
            repos: Mutex::new(HashMap::new()),
            locks: Mutex::new(HashMap::new()),
            peers: Mutex::new(HashMap::new()),
            sessions: Mutex::new(0),
            tasks: Mutex::new(Some(JoinSet::new())),
        });
        service.spawn(service.clone().accept(listener));
        service.spawn(service.clone().follow_repos(watcher, changed_rx));
        Ok(service)
    }

    pub async fn shutdown(&self) {
        self.stop.send_replace(true);
        let tasks = self.tasks.locked().take();
        if let Some(mut tasks) = tasks {
            let _ = timeout(SHUTDOWN_DEADLINE, async {
                while tasks.join_next().await.is_some() {}
            })
            .await;
        }
        let _ = std::fs::remove_file(&self.helper.socket);
    }

    fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        if let Some(tasks) = self.tasks.locked().as_mut() {
            while tasks.try_join_next().is_some() {}
            tasks.spawn(task);
        }
    }

    fn stopped(&self) -> bool {
        *self.stop.borrow()
    }

    fn repo_lock(&self, key: &RepoKey) -> Arc<TokioMutex<()>> {
        self.locks.locked().entry(key.clone()).or_default().clone()
    }

    async fn accept(self: Arc<Self>, listener: UnixListener) {
        let mut stop = self.stop.subscribe();
        loop {
            tokio::select! {
                () = until_stopped(&mut stop) => return,
                accepted = listener.accept() => match accepted {
                    Ok((stream, _)) => {
                        let service = self.clone();
                        self.spawn(async move {
                            if let Err(error) = service.relay(stream).await {
                                tracing::debug!("git helper connection ended: {error}");
                            }
                        });
                    }
                    Err(error) => {
                        tracing::warn!("git helper socket failed: {error}");
                        tokio::time::sleep(SCAN_POLL).await;
                    }
                }
            }
        }
    }

    async fn relay(&self, mut stream: UnixStream) -> io::Result<()> {
        let target = timeout(HELPER_DEADLINE, socket::read_target(&mut stream)).await??;
        let found = self
            .peers
            .locked()
            .iter()
            .find(|(device, _)| device.short() == target.device)
            .map(|(_, peer)| (peer.link.clone(), peer.outbound.clone()));
        let Some((link, outbound)) = found else {
            return socket::refuse(stream, "the peer is not connected").await;
        };
        let _permit = outbound.acquire_owned().await.map_err(io::Error::other)?;
        match socket::open_remote(&*link, &target).await {
            Ok((tx, rx)) => socket::relay(stream, tx, rx).await,
            Err(error) => socket::refuse(stream, &error.to_string()).await,
        }
    }

    async fn follow_repos(
        self: Arc<Self>,
        mut watcher: RepoWatcher,
        mut changed: mpsc::UnboundedReceiver<Vec<PathBuf>>,
    ) {
        let mut stop = self.stop.subscribe();
        let mut folders = self.registry.changes();
        let mut recheck = tokio::time::interval(RECHECK_INTERVAL);
        recheck.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = until_stopped(&mut stop) => return,
                result = folders.changed() => {
                    if result.is_err() {
                        return;
                    }
                    folders.borrow_and_update();
                    self.reconcile(&mut watcher);
                }
                Some(paths) = changed.recv() => {
                    let touched: Vec<RepoKey> = self
                        .repos
                        .locked()
                        .iter()
                        .filter(|(_, local)| {
                            let git_dir = local.tree.git_dir();
                            paths.iter().any(|path| path.starts_with(&git_dir))
                        })
                        .map(|(key, _)| key.clone())
                        .collect();
                    for key in touched {
                        self.refresh(key);
                    }
                }
                _ = recheck.tick() => {
                    self.reconcile(&mut watcher);
                    let known: Vec<(RepoKey, PathBuf)> = self
                        .repos
                        .locked()
                        .iter()
                        .map(|(key, local)| (key.clone(), local.tree.git_dir()))
                        .collect();
                    for (key, git_dir) in known {
                        watcher.watch(&git_dir);
                        self.refresh(key);
                    }
                    self.retry(None);
                }
            }
        }
    }

    fn reconcile(&self, watcher: &mut RepoWatcher) {
        let mut found: HashMap<RepoKey, WorkTree> = HashMap::new();
        for ctx in self.registry.all() {
            for repo in ctx.repos() {
                if repo.kind != RepoKind::Repository {
                    continue;
                }
                let (name, directory) = match &repo.path {
                    None => (String::new(), ctx.root.clone()),
                    Some(path) => (path.as_str().to_string(), ctx.abs(path)),
                };
                found.insert((ctx.spec.folder_id, name), WorkTree(directory));
            }
        }
        let mut gone = Vec::new();
        let mut added = Vec::new();
        {
            let mut repos = self.repos.locked();
            repos.retain(|key, local| {
                let keep = found.get(key).is_some_and(|tree| tree.0 == local.tree.0);
                if !keep {
                    gone.push((key.clone(), local.tree.git_dir()));
                }
                keep
            });
            for (key, tree) in found {
                repos.entry(key.clone()).or_insert_with(|| {
                    added.push((key, tree.git_dir()));
                    Local {
                        tree,
                        state: None,
                        dirty: false,
                        refreshing: false,
                    }
                });
            }
        }
        for (key, git_dir) in &gone {
            watcher.unwatch(git_dir);
            if let Some(ctx) = self.registry.get(key.0) {
                ctx.set_git_note(&key.1, None);
            }
        }
        if !gone.is_empty() {
            self.version.send_modify(|version| *version += 1);
        }
        for (key, git_dir) in added {
            watcher.watch(&git_dir);
            self.refresh(key);
        }
    }

    fn refresh(&self, key: RepoKey) {
        {
            let mut repos = self.repos.locked();
            let Some(local) = repos.get_mut(&key) else {
                return;
            };
            local.dirty = true;
            if local.refreshing {
                return;
            }
            local.refreshing = true;
        }
        let Some(service) = self.me.upgrade() else {
            return;
        };
        self.spawn(async move { service.read_until_clean(key).await });
    }

    async fn read_until_clean(&self, key: RepoKey) {
        loop {
            let tree = {
                let mut repos = self.repos.locked();
                let Some(local) = repos.get_mut(&key) else {
                    return;
                };
                if !local.dirty || self.stopped() {
                    local.refreshing = false;
                    return;
                }
                local.dirty = false;
                local.tree.clone()
            };
            let read = {
                let lock = self.repo_lock(&key);
                let _guard = lock.lock().await;
                state::read_state(&tree, key.0, &key.1).await
            };
            match read {
                Ok(read) => {
                    let mut repos = self.repos.locked();
                    if let Some(local) = repos.get_mut(&key)
                        && local.state.as_ref() != Some(&read)
                    {
                        local.state = Some(read);
                        self.version.send_modify(|version| *version += 1);
                    }
                }
                Err(error) => {
                    tracing::debug!(
                        "could not read the repository state of {:?}: {error}",
                        key.1
                    );
                }
            }
            self.retry(Some(&key));
        }
    }

    fn retry(&self, only: Option<&RepoKey>) {
        let mut start = Vec::new();
        for (device, peer) in self.peers.locked().iter_mut() {
            for (key, heard) in &mut peer.heard {
                if heard.done || only.is_some_and(|only| only != key) {
                    continue;
                }
                heard.revision += 1;
                if !heard.running {
                    heard.running = true;
                    start.push((*device, peer.serial, key.clone()));
                }
            }
        }
        for (device, serial, key) in start {
            self.start_fetching(device, serial, key);
        }
    }

    fn start_fetching(&self, device: DeviceId, serial: u64, key: RepoKey) {
        if let Some(service) = self.me.upgrade() {
            self.spawn(async move { service.fetch_until_current(device, serial, key).await });
        }
    }

    fn job(&self, device: &DeviceId, serial: u64, key: &RepoKey) -> Option<Job> {
        let mut peers = self.peers.locked();
        let peer = peers.get_mut(device).filter(|peer| peer.serial == serial)?;
        let name = peer.name.clone();
        let heard = peer.heard.get_mut(key)?;
        if heard.done || self.stopped() {
            heard.running = false;
            return None;
        }
        Some(Job {
            state: heard.state.clone(),
            name,
            revision: heard.revision,
            fresh: heard.fresh,
        })
    }

    async fn fetch_until_current(&self, device: DeviceId, serial: u64, key: RepoKey) {
        while let Some(job) = self.job(&device, serial, &key) {
            let outcome = self.follow(&device, &key, &job).await;
            self.report(&key, &outcome);
            let mut peers = self.peers.locked();
            let Some(heard) = peers
                .get_mut(&device)
                .filter(|peer| peer.serial == serial)
                .and_then(|peer| peer.heard.get_mut(&key))
            else {
                return;
            };
            if outcome.is_ok() {
                heard.fresh = false;
                heard.done = heard.revision == job.revision;
            } else if heard.revision == job.revision {
                heard.running = false;
                return;
            }
        }
    }

    async fn scanned(&self, folder_id: FolderId) -> Result<Arc<FolderCtx>, SyncError> {
        loop {
            if self.stopped() {
                return Err(SyncError::Skipped("Synche is shutting down"));
            }
            let ctx = self
                .registry
                .get(folder_id)
                .ok_or(SyncError::Skipped("the folder is gone"))?;
            let mut status = ctx.status_tx.subscribe();
            let state = status.borrow_and_update().state.clone();
            match state {
                FolderStateKind::Active => return Ok(ctx),
                FolderStateKind::Paused(_) => {
                    return Err(SyncError::Skipped("the folder is paused"));
                }
                FolderStateKind::Scanning => {
                    let _ = timeout(SCAN_POLL, status.changed()).await;
                }
            }
        }
    }

    async fn follow(&self, device: &DeviceId, key: &RepoKey, job: &Job) -> Result<(), SyncError> {
        let ctx = self.scanned(key.0).await?;
        if !ctx.shared(device) {
            return Err(SyncError::Skipped("the folder is not shared with the peer"));
        }
        let lock = self.repo_lock(key);
        let _guard = lock.lock().await;
        let tree = fetch::prepare(&ctx, &self.registry, &job.state, self.capability).await?;
        let name = self
            .trust
            .device_name(device)
            .unwrap_or_else(|| job.name.clone());
        let name = if name.is_empty() {
            device.short()
        } else {
            name
        };
        let remote = remotes::remote_name(&self.store, device, &name).await?;
        let tracked = format!("refs/remotes/{remote}/");
        if !job.fresh && state::refs_digest(&tree, &tracked).await? == job.state.refs {
            return Ok(());
        }
        let url = socket::url(device, key.0, &key.1);
        fetch::fetch(&tree, &url, &remote, &self.helper).await
    }

    fn report(&self, key: &RepoKey, outcome: &Result<(), SyncError>) {
        let place = if key.1.is_empty() { "." } else { &key.1 };
        let note = match outcome {
            Ok(()) => None,
            Err(SyncError::Skipped(reason)) => {
                tracing::debug!("not fetching {place:?}: {reason}");
                return;
            }
            Err(error @ SyncError::Git(GitError::Locked)) => Some(format!("{error} in {place}")),
            Err(error @ SyncError::RemoteTaken(_)) => Some(format!("{error} in {place}")),
            Err(error) => {
                tracing::warn!("fetch into {place:?} failed: {error}");
                return;
            }
        };
        if let Some(ctx) = self.registry.get(key.0) {
            ctx.set_git_note(&key.1, note);
        }
    }
}

async fn until_stopped(stop: &mut signal::Receiver<bool>) {
    let _ = stop.wait_for(|stop| *stop).await;
}

struct Attached {
    service: Weak<GitService>,
    device: DeviceId,
    serial: u64,
}

impl Drop for Attached {
    fn drop(&mut self) {
        if let Some(service) = self.service.upgrade() {
            let mut peers = service.peers.locked();
            if peers
                .get(&self.device)
                .is_some_and(|peer| peer.serial == self.serial)
            {
                peers.remove(&self.device);
            }
        }
    }
}

#[async_trait]
impl GitPeer for GitService {
    async fn serve(&self, request: &GitOpen) -> Result<Box<dyn GitPipe>, GitReply> {
        serve::serve(&self.registry, request)
    }

    async fn states(&self, peer: &DeviceId) -> Vec<RepoState> {
        self.repos
            .locked()
            .iter()
            .filter(|((folder_id, _), _)| {
                self.registry.get(*folder_id).is_some_and(|ctx| {
                    ctx.shared(peer) && !matches!(ctx.status().state, FolderStateKind::Paused(_))
                })
            })
            .filter_map(|(_, local)| local.state.clone())
            .collect()
    }

    fn changes(&self) -> signal::Receiver<u64> {
        self.version.subscribe()
    }

    fn attach(&self, peer: &DeviceId, name: &str, link: Arc<dyn Link>) -> Attachment {
        let serial = {
            let mut sessions = self.sessions.locked();
            *sessions += 1;
            *sessions
        };
        self.peers.locked().insert(
            *peer,
            Peer {
                serial,
                name: name.to_string(),
                link,
                outbound: Arc::new(Semaphore::new(MAX_OUTBOUND_GIT)),
                heard: HashMap::new(),
            },
        );
        Box::new(Attached {
            service: self.me.clone(),
            device: *peer,
            serial,
        })
    }

    fn received(&self, device: &DeviceId, state: RepoState) {
        let key = (state.folder_id, state.repo.clone());
        let serial = {
            let mut peers = self.peers.locked();
            let Some(peer) = peers.get_mut(device) else {
                return;
            };
            if peer.heard.len() >= MAX_PEER_REPOS && !peer.heard.contains_key(&key) {
                tracing::warn!("ignoring a repository from {device}: too many announced");
                return;
            }
            let heard = peer.heard.entry(key.clone()).or_insert_with(|| Heard {
                state: state.clone(),
                revision: 0,
                fresh: true,
                done: false,
                running: false,
            });
            heard.state = state;
            heard.revision += 1;
            heard.done = false;
            if heard.running {
                return;
            }
            heard.running = true;
            peer.serial
        };
        self.start_fetching(*device, serial, key);
    }
}

fn install_helper(bin_dir: &Path, target: &Path) -> io::Result<()> {
    std::fs::create_dir_all(bin_dir)?;
    let link = bin_dir.join(helper::HELPER_NAME);
    if std::fs::read_link(&link).is_ok_and(|current| current == target) {
        return Ok(());
    }
    match std::fs::remove_file(&link) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    std::os::unix::fs::symlink(target, link)
}
