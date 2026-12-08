mod announce;
mod command;
mod fetch;
mod follow;
pub mod helper;
mod pipe;
mod refs;
pub mod remotes;
mod serve;
mod socket;
mod state;
mod watch;
mod worktrees;

#[cfg(test)]
mod tests;

use crate::folder::{FolderRegistry, FolderStateKind};
use crate::git::GitCapability;
use crate::identity::TrustStore;
use crate::model::{DeviceId, FolderId};
use crate::net::git_port::{Attachment, GitPeer, GitPipe, MAX_OUTBOUND_GIT};
use crate::net::link::Link;
use crate::net::messages::{GitOpen, GitReply, RepoState};
use crate::store::Store;
use crate::util::paths::device_id_text;
use crate::util::sync::MutexExt;
use announce::Local;
use async_trait::async_trait;
use command::{GitEnv, WorkTree};
use fetch::HelperPaths;
pub use follow::Backoff;
use follow::{Failed, Peer};
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Mutex as TokioMutex, Semaphore, mpsc, watch as signal};
use tokio::task::JoinSet;
use tokio::time::timeout;
use watch::RepoWatcher;

pub const FOLLOW_GRACE: Duration = Duration::from_secs(2);
pub const NEEDS_POLL: Duration = Duration::from_millis(200);
pub const STATUS_INTERVAL: Duration = Duration::from_secs(30);
pub const LOCK_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_secs(1),
];

const SOCKET_RETRY: Duration = Duration::from_secs(1);
const HELPER_DEADLINE: Duration = Duration::from_secs(10);
const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(5);
const MAX_FETCHES: usize = 4;

pub struct GitDeps {
    pub device: DeviceId,
    pub registry: Arc<FolderRegistry>,
    pub store: Arc<Store>,
    pub trust: Arc<TrustStore>,
    pub capability: GitCapability,
    pub bin_dir: PathBuf,
    pub socket: PathBuf,
    pub helper: PathBuf,
    pub env: Vec<(OsString, OsString)>,
    pub backoff: Backoff,
    pub grace: Duration,
    pub needs_poll: Duration,
    pub lock_retries: Vec<Duration>,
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

pub(super) type RepoKey = (FolderId, String);

pub struct GitService {
    me: Weak<GitService>,
    device: DeviceId,
    registry: Arc<FolderRegistry>,
    store: Arc<Store>,
    trust: Arc<TrustStore>,
    capability: GitCapability,
    helper: HelperPaths,
    env: GitEnv,
    backoff: Backoff,
    grace: Duration,
    needs_poll: Duration,
    lock_retries: Arc<[Duration]>,
    fetches: Semaphore,
    version: signal::Sender<u64>,
    stop: signal::Sender<bool>,
    repos: Mutex<HashMap<RepoKey, Local>>,
    reads: Mutex<HashMap<RepoKey, bool>>,
    locks: Mutex<HashMap<RepoKey, Arc<TokioMutex<()>>>>,
    peers: Mutex<HashMap<DeviceId, Peer>>,
    grudges: Mutex<HashMap<(DeviceId, RepoKey), Failed>>,
    refused: Mutex<
        std::collections::BTreeMap<
            RepoKey,
            std::collections::BTreeSet<crate::util::paths::RelativePath>,
        >,
    >,
    checkouts: Mutex<BTreeMap<RepoKey, BTreeMap<String, String>>>,
    stale_worktrees:
        Mutex<BTreeMap<RepoKey, std::collections::BTreeSet<crate::util::paths::RelativePath>>>,
    sessions: Mutex<u64>,
    tasks: Mutex<Option<JoinSet<()>>>,
}

impl GitService {
    pub(super) fn forget_peer(self: &Arc<Self>, device: &DeviceId) {
        let mut folders = Vec::new();
        for ctx in self.registry.all() {
            ctx.clear_device_git(*device);
            folders.push(ctx.spec.folder_id);
        }
        for folder in folders {
            self.refresh_pending(folder);
        }
    }

    pub(crate) fn work_tree(&self, root: PathBuf) -> WorkTree {
        WorkTree::with_retries(root, self.env.clone(), self.lock_retries.clone())
    }

    pub fn start(deps: GitDeps) -> io::Result<Arc<Self>> {
        install_helper(&deps.bin_dir, &deps.helper)?;
        let listener = socket::bind(&deps.socket)?;
        let (changed_tx, changed_rx) = mpsc::unbounded_channel();
        let watcher = RepoWatcher::new(changed_tx)?;
        let service = Arc::new_cyclic(|me| Self {
            me: me.clone(),
            device: deps.device,
            registry: deps.registry,
            store: deps.store,
            trust: deps.trust,
            capability: deps.capability,
            helper: HelperPaths {
                bin_dir: deps.bin_dir,
                socket: deps.socket,
            },
            env: deps.env.into(),
            backoff: deps.backoff,
            grace: deps.grace,
            needs_poll: deps.needs_poll,
            lock_retries: deps.lock_retries.into(),
            fetches: Semaphore::new(MAX_FETCHES),
            version: signal::channel(0).0,
            stop: signal::channel(false).0,
            repos: Mutex::new(HashMap::new()),
            reads: Mutex::new(HashMap::new()),
            locks: Mutex::new(HashMap::new()),
            peers: Mutex::new(HashMap::new()),
            grudges: Mutex::new(HashMap::new()),
            refused: Mutex::new(std::collections::BTreeMap::new()),
            checkouts: Mutex::new(BTreeMap::new()),
            stale_worktrees: Mutex::new(BTreeMap::new()),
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
                        tokio::time::sleep(SOCKET_RETRY).await;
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
            .find(|(device, _)| device_id_text(**device) == target.device)
            .map(|(_, peer)| (peer.link.clone(), peer.outbound.clone()));
        let Some((link, outbound)) = found else {
            return socket::refuse(stream, "the peer is not connected").await;
        };
        let _permit = outbound.acquire_owned().await.map_err(io::Error::other)?;
        let _slot = self.fetches.acquire().await.map_err(io::Error::other)?;
        match socket::open_remote(&*link, &target).await {
            Ok((tx, rx)) => socket::relay(stream, tx, rx).await,
            Err(error) => socket::refuse(stream, &error.to_string()).await,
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
                drop(peers);
                service.forget_peer(&self.device);
            }
        }
    }
}

#[async_trait]
impl GitPeer for GitService {
    async fn serve(&self, request: &GitOpen) -> Result<Box<dyn GitPipe>, GitReply> {
        serve::serve(&self.registry, &self.env, request)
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
            Peer::new(serial, name.to_string(), link, MAX_OUTBOUND_GIT),
        );
        Box::new(Attached {
            service: self.me.clone(),
            device: *peer,
            serial,
        })
    }

    fn received(&self, device: &DeviceId, state: RepoState) {
        self.heard(device, state);
    }
    async fn forget_peer(&self, peer: &DeviceId) {
        if let Some(me) = self.me.upgrade() {
            GitService::forget_peer(&me, peer);
        }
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
