use super::holds::{self, Hold};
use super::net::{Endpoint, SimNet};
use crate::folder::pull_worker::PullWorker;
use crate::folder::serve::{FolderFileServer, LocalFolderExchange, open_servable};
use crate::folder::{
    ApiCommand, FolderHandle, FolderMsg, FolderOptions, FolderRegistry, FolderSpec,
    FolderStateKind, FolderStatus, SpawnArgs, WallClock,
    commit::parked_path,
    needs::{STATE_COPY, STATE_PULL},
};
use crate::identity::{DeviceKey, NoWhois, TrustStore, fresh_instance, now_unix_ms};
use crate::model::{DeviceId, FolderId, Kind, POISON_FLOOR};
use crate::net::messages::Close;
use crate::net::registry::SessionSet;
use crate::net::session_types::CloseSignal;
use crate::net::sim::Sabotage;
use crate::store::{FileRow, Store, StoreLimits};
use crate::util::hash::{ContentHash, compute_hash_blocking};
use crate::util::paths::RelativePath;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;
use tempfile::TempDir;

pub const FOLDER: FolderId = 0xA000;
const STEP_BOUND: usize = 10_000;
const FIRST_STEP_MS: u64 = 20;
const LONGEST_STEP_MS: u64 = 500;
const STABLE_MS: u64 = 6_500;
const QUIESCE_SLICES: usize = 50;

pub struct SimClock {
    origin: tokio::time::Instant,
    base_ms: i64,
    offset_ms: AtomicI64,
}

impl WallClock for SimClock {
    fn now_ms(&self) -> i64 {
        self.base_ms
            + self.origin.elapsed().as_millis() as i64
            + self.offset_ms.load(Ordering::SeqCst)
    }
}

struct FrozenTime {
    _release: std::sync::mpsc::Sender<()>,
}

impl FrozenTime {
    fn new() -> Self {
        let (release, held) = std::sync::mpsc::channel::<()>();
        tokio::task::spawn_blocking(move || {
            let _ = held.recv_timeout(Duration::from_secs(600));
        });
        Self { _release: release }
    }
}

#[derive(Default, Clone)]
pub struct FolderConfig {
    pub ignore: Vec<String>,
    pub shares: BTreeSet<usize>,
}

pub struct Running {
    pub store: Arc<Store>,
    pub trust: Arc<TrustStore>,
    pub sessions: Arc<SessionSet>,
    close_signal: CloseSignal,
    registry: Arc<FolderRegistry>,
    puller: Arc<PullWorker>,
    pub handles: BTreeMap<FolderId, FolderHandle>,
}

pub struct Node {
    pub base: PathBuf,
    other_drive: bool,
    pub device: DeviceId,
    pub limits: StoreLimits,
    pub folders: BTreeMap<FolderId, FolderConfig>,
    pub clock: Arc<SimClock>,
    pub running: Option<Running>,
}

impl Node {
    pub fn data_dir(&self) -> PathBuf {
        self.base.join("data")
    }

    pub fn config_dir(&self) -> PathBuf {
        self.base.join("config")
    }

    pub fn root(&self) -> PathBuf {
        self.base.join("folder")
    }
}

#[derive(Default)]
pub struct Expect {
    pub kept: Vec<Vec<u8>>,
    pub gone: Vec<&'static str>,
    pub converge: Option<Vec<usize>>,
}

impl Expect {
    pub fn kept(contents: &[&str]) -> Self {
        Self {
            kept: contents.iter().map(|c| c.as_bytes().to_vec()).collect(),
            ..Self::default()
        }
    }

    pub fn gone(mut self, paths: &[&'static str]) -> Self {
        self.gone.extend_from_slice(paths);
        self
    }

    pub fn among(mut self, nodes: &[usize]) -> Self {
        self.converge = Some(nodes.to_vec());
        self
    }
}

pub struct Sim {
    pub nodes: Vec<Node>,
    pub net: Arc<SimNet>,
    seed: u64,
    log: Vec<String>,
    pending_commands: Vec<(usize, ApiCommand)>,
    dir: TempDir,
    _frozen: FrozenTime,
}

impl Drop for Sim {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("seed {}\n{}", self.seed, self.log.join("\n"));
            for (from, to, end) in self.net.ends() {
                eprintln!("session end {from}->{to}: {end:?}");
            }
        }
    }
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("copy target");
    for entry in std::fs::read_dir(from).expect("copy source") {
        let entry = entry.expect("copy entry");
        let source = entry.path();
        let target = to.join(entry.file_name());
        let meta = std::fs::symlink_metadata(&source).expect("copy metadata");
        if meta.is_dir() {
            copy_tree(&source, &target);
        } else if meta.is_symlink() {
            let link = std::fs::read_link(&source).expect("copy link");
            std::os::unix::fs::symlink(link, target).expect("copy symlink");
        } else {
            std::fs::copy(&source, &target).expect("copy file");
            let times = std::fs::FileTimes::new().set_modified(meta.modified().expect("mtime"));
            std::fs::OpenOptions::new()
                .write(true)
                .open(&target)
                .and_then(|file| file.set_times(times))
                .expect("copy mtime");
        }
    }
}

fn disk_entries(root: &Path, below: &Path, found: &mut Vec<(String, PathBuf)>) {
    let Ok(entries) = std::fs::read_dir(below) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let relative = path
            .strip_prefix(root)
            .expect("below the root")
            .to_string_lossy()
            .to_string();
        if relative == ".synche" {
            continue;
        }
        if std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir()) {
            disk_entries(root, &path, found);
        } else {
            found.push((relative, path));
        }
    }
}

fn hint_paths(rel: &str) -> Vec<RelativePath> {
    let mut paths = Vec::new();
    let mut current = rel;
    loop {
        paths.push(RelativePath::try_new(current).expect("hint path"));
        match current.rfind('/') {
            Some(cut) => current = &current[..cut],
            None => return paths,
        }
    }
}

impl Sim {
    pub fn new(seed: u64) -> Self {
        Self {
            nodes: Vec::new(),
            net: SimNet::new(seed),
            seed,
            log: Vec::new(),
            pending_commands: Vec::new(),
            dir: TempDir::new().expect("sim dir"),
            _frozen: FrozenTime::new(),
        }
    }

    pub fn note(&mut self, event: impl Into<String>) {
        self.log.push(event.into());
    }

    pub fn scratch(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    pub async fn add_node(&mut self, limits: StoreLimits) -> usize {
        let index = self.nodes.len();
        let base = self.dir.path().join(format!("node{index}"));
        for sub in ["data", "config", "folder"] {
            std::fs::create_dir_all(base.join(sub)).expect("node dirs");
        }
        std::fs::write(
            base.join("config/config.toml"),
            format!("home_path = \"{}\"\n", base.display()),
        )
        .expect("seed config");
        let key = DeviceKey::load_or_create(&base.join("data"))
            .await
            .expect("device key");
        self.nodes.push(Node {
            base,
            other_drive: false,
            device: key.id(),
            limits,
            folders: BTreeMap::new(),
            clock: Arc::new(SimClock {
                origin: tokio::time::Instant::now(),
                base_ms: now_unix_ms(),
                offset_ms: AtomicI64::new(0),
            }),
            running: None,
        });
        self.start(index).await;
        index
    }

    pub async fn mesh(&mut self, count: usize) {
        for _ in 0..count {
            let index = self.add_node(StoreLimits::default()).await;
            self.add_folder(index, &[]);
        }
        for a in 0..count {
            for b in a + 1..count {
                self.join(a, b).await;
            }
        }
        self.settle().await;
    }

    pub async fn join(&mut self, a: usize, b: usize) {
        self.pair(a, b).await;
        self.share(a, b);
        self.net.connect(a, b);
    }

    pub async fn pair(&mut self, a: usize, b: usize) {
        for (from, to) in [(a, b), (b, a)] {
            let device = self.nodes[to].device;
            self.running(from)
                .trust
                .pair(device, &format!("node{to}"))
                .await
                .expect("pair");
        }
    }

    pub fn add_folder(&mut self, node: usize, ignore: &[&str]) {
        let config = FolderConfig {
            ignore: ignore.iter().map(|p| p.to_string()).collect(),
            shares: BTreeSet::new(),
        };
        self.nodes[node].folders.insert(FOLDER, config);
        self.spawn_folder(node, FOLDER);
    }

    fn spawn_folder(&mut self, node: usize, folder: FolderId) {
        let config = self.nodes[node].folders[&folder].clone();
        let shares: Vec<DeviceId> = config
            .shares
            .iter()
            .map(|p| self.nodes[*p].device)
            .collect();
        let root = self.nodes[node].root();
        let device = self.nodes[node].device;
        let clock = self.nodes[node].clock.clone();
        let running = self.nodes[node].running.as_mut().expect("node running");
        let handle = crate::folder::spawn(SpawnArgs {
            spec: FolderSpec {
                folder_id: folder,
                name: "docs".to_string(),
                ignore_patterns: config.ignore,
            },
            root,
            store: running.store.clone(),
            device,
            trust: running.trust.clone(),
            registry: running.registry.clone(),
            options: FolderOptions {
                start_watcher: false,
                puller: Some(running.puller.clone()),
                clock,
                ..FolderOptions::default()
            },
            mailbox: 128,
        });
        for peer in shares {
            handle.ctx.set_shared(peer, true);
        }
        running.handles.insert(folder, handle);
    }

    pub fn share(&mut self, a: usize, b: usize) {
        for (from, to) in [(a, b), (b, a)] {
            self.set_share(from, to, true);
        }
    }

    pub fn set_share(&mut self, node: usize, peer: usize, on: bool) {
        let device = self.nodes[peer].device;
        let config = self.nodes[node]
            .folders
            .get_mut(&FOLDER)
            .expect("folder configured");
        if on {
            config.shares.insert(peer);
        } else {
            config.shares.remove(&peer);
        }
        if let Some(handle) = self.nodes[node]
            .running
            .as_ref()
            .and_then(|running| running.handles.get(&FOLDER))
        {
            handle.ctx.set_shared(device, on);
        }
    }

    pub fn running(&self, node: usize) -> &Running {
        self.nodes[node].running.as_ref().expect("node running")
    }

    pub async fn start(&mut self, node: usize) {
        self.note(format!("start {node}"));
        let data = self.nodes[node].data_dir();
        let config = self.nodes[node].config_dir();
        let key = DeviceKey::load_or_create(&data).await.expect("device key");
        let store = Arc::new(
            Store::open(
                &data,
                key.id(),
                Arc::new(key.clone()),
                self.nodes[node].clock.now_ms(),
                self.nodes[node].limits,
            )
            .await
            .expect("store"),
        );
        let load = crate::config::load(&config).await.expect("config load");
        let trust = TrustStore::new(load.doc, config, key.id(), store.clone(), Arc::new(NoWhois));
        let sessions = SessionSet::with_ping_window(key.id(), Duration::from_secs(5));
        let registry = FolderRegistry::new();
        let puller = PullWorker::new(store.clone(), registry.clone(), sessions.clone());
        let close_signal = CloseSignal::default();
        let offers = Arc::new(crate::folder::serve::Offers::default());
        let endpoint = Endpoint {
            name: format!("node{node}"),
            device: key.id(),
            instance: fresh_instance(),
            store: store.clone(),
            trust: trust.clone(),
            folders: Arc::new(LocalFolderExchange {
                registry: registry.clone(),
                store: store.clone(),
                trust: trust.clone(),
                offers: offers.clone(),
                clock: self.nodes[node].clock.clone(),
            }),
            files: Arc::new(FolderFileServer {
                store: store.clone(),
                registry: registry.clone(),
            }),
            sessions: sessions.clone(),
            close_signal: close_signal.clone(),
        };
        self.nodes[node].running = Some(Running {
            store,
            trust,
            sessions,
            close_signal,
            registry,
            puller,
            handles: BTreeMap::new(),
        });
        if std::mem::take(&mut self.nodes[node].other_drive) {
            let mut row = self.folder_row(node).await;
            row.root_dev = row.root_dev.wrapping_add(1);
            self.running(node)
                .store
                .upsert_folder(&row)
                .await
                .expect("root device");
        }
        let folders: Vec<FolderId> = self.nodes[node].folders.keys().copied().collect();
        for folder in folders {
            self.spawn_folder(node, folder);
        }
        self.net.attach(node, endpoint);
    }

    pub async fn stop(&mut self, node: usize) {
        self.note(format!("stop {node}"));
        self.net.sever(node);
        let mut running = self.nodes[node].running.take().expect("node running");
        running.close_signal.signal(Close::Shutdown);
        let net = self.net.clone();
        self.until("sessions end", || !net.busy(node)).await;
        for (_, handle) in std::mem::take(&mut running.handles) {
            handle
                .msgs
                .send(FolderMsg::Shutdown)
                .await
                .expect("folder alive");
            self.until("folder stops", || handle.join.is_finished())
                .await;
            running.registry.remove(handle.ctx.spec.folder_id);
        }
        let puller = running.puller.clone();
        self.until("pulls drain", || !puller.pending()).await;
        running
            .store
            .shutdown_clean()
            .await
            .expect("clean shutdown");
        running.store.close().await;
    }

    pub async fn crash(&mut self, node: usize) {
        self.note(format!("crash {node}"));
        self.net.detach(node);
        let mut running = self.nodes[node].running.take().expect("node running");
        for (folder, handle) in std::mem::take(&mut running.handles) {
            handle.join.abort();
            self.until("folder aborts", || handle.join.is_finished())
                .await;
            running.registry.remove(folder);
        }
        let net = self.net.clone();
        self.until("sessions end", || !net.busy(node)).await;
        let puller = running.puller.clone();
        self.until("pulls drain", || !puller.pending()).await;
        running.store.close().await;
    }

    pub async fn restart(&mut self, node: usize) {
        self.stop(node).await;
        self.start(node).await;
    }

    pub fn hold(&mut self, point: &'static str, node: usize) -> Hold {
        self.note(format!("hold {point} on {node}"));
        holds::arm(point, self.nodes[node].device, FOLDER)
    }

    pub async fn step(&self, ms: u64) {
        let mut last = self.net.wire_activity();
        for _ in 0..QUIESCE_SLICES {
            tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_micros(400)))
                .await
                .expect("real pause");
            let now = self.net.wire_activity();
            let moved = now != last;
            last = now;
            if !moved && self.locally_idle() {
                break;
            }
        }
        tokio::time::advance(Duration::from_millis(ms)).await;
    }

    fn locally_idle(&self) -> bool {
        self.nodes.iter().all(|node| match &node.running {
            Some(running) => !running.puller.pending(),
            None => true,
        })
    }

    pub async fn until(&self, what: &str, mut done: impl FnMut() -> bool) {
        for _ in 0..STEP_BOUND {
            if done() {
                return;
            }
            self.step(FIRST_STEP_MS).await;
        }
        panic!("never happened: {what}");
    }

    pub async fn reached(&self, hold: &Hold) {
        self.until("hold point reached", || hold.reached()).await;
    }

    pub async fn until_row(&self, node: usize, rel: &str) {
        let path = RelativePath::try_new(rel).expect("path");
        for _ in 0..STEP_BOUND {
            if self.row(node, rel).await.is_some() && self.nodes[node].root().join(&*path).exists()
            {
                return;
            }
            self.step(FIRST_STEP_MS).await;
        }
        panic!("{rel} never arrived on node {node}");
    }

    pub async fn run_for(&self, ms: u64) {
        let mut left = ms;
        while left > 0 {
            let step = left.min(100);
            self.step(step).await;
            left -= step;
        }
    }

    pub async fn rows(&self, node: usize) -> Vec<FileRow> {
        let mut rows = self
            .running(node)
            .store
            .files_for_folder(FOLDER)
            .await
            .expect("rows");
        rows.sort_by(|a, b| a.file.path.as_str().cmp(b.file.path.as_str()));
        rows
    }

    pub async fn row(&self, node: usize, rel: &str) -> Option<FileRow> {
        self.rows(node)
            .await
            .into_iter()
            .find(|row| row.file.path.as_str() == rel)
    }

    pub async fn folder_row(&self, node: usize) -> crate::store::FolderRow {
        self.running(node)
            .store
            .folder_row(FOLDER)
            .await
            .expect("folder row")
            .expect("folder adopted")
    }

    pub fn state(&self, node: usize) -> FolderStateKind {
        self.running(node).handles[&FOLDER].ctx.status().state
    }

    async fn observe(&self) -> (String, Vec<String>) {
        let mut seen = String::new();
        let mut waiting = Vec::new();
        for (index, node) in self.nodes.iter().enumerate() {
            let Some(running) = &node.running else {
                continue;
            };
            if running.puller.pending() {
                waiting.push(format!("node {index} is pulling"));
            }
            for (folder, handle) in &running.handles {
                let status = handle.ctx.status();
                if status.state == FolderStateKind::Scanning {
                    waiting.push(format!("node {index} is scanning"));
                }
                let _ = write!(
                    seen,
                    "|{index} {:?} {} {}",
                    status.state, status.epoch, status.index_id
                );
                for row in running.store.files_for_folder(*folder).await.expect("rows") {
                    let _ = write!(
                        seen,
                        ";{} {:?} {} {}",
                        row.file.path, row.file.version, row.file.seq, row.ignored
                    );
                }
                for need in running
                    .store
                    .needs_for_folder(*folder)
                    .await
                    .expect("needs")
                {
                    let _ = write!(seen, ";need {} {} {}", need.path, need.state, need.attempts);
                    if matches!(need.state.as_str(), STATE_PULL | STATE_COPY)
                        && let Some(hash) = need.target.hash
                        && self.hash_servable(index, *folder, hash).await
                    {
                        waiting.push(format!(
                            "node {index} still waits for {} ({})",
                            need.path, need.state
                        ));
                    }
                }
                for other in &self.nodes {
                    let progress = running
                        .store
                        .progress_for(*folder, &other.device)
                        .await
                        .expect("progress");
                    let _ = write!(seen, ";{progress:?}");
                }
            }
        }
        for (a, b) in self.net.expected_pairs() {
            for (from, to) in [(a, b), (b, a)] {
                if let Some(reason) = self.lagging(from, to).await {
                    waiting.push(reason);
                }
            }
        }
        (seen, waiting)
    }

    async fn lagging(&self, from: usize, to: usize) -> Option<String> {
        let sender = self.nodes[from].running.as_ref()?;
        let receiver = self.nodes[to].running.as_ref()?;
        let (from_device, to_device) = (self.nodes[from].device, self.nodes[to].device);
        if !sender.trust.is_trusted(&to_device) || !receiver.trust.is_trusted(&from_device) {
            return None;
        }
        if !sender.sessions.is_live(&to_device) {
            return Some(format!("no session {from}->{to}"));
        }
        for (folder, handle) in &sender.handles {
            let Some(other) = receiver.handles.get(folder) else {
                continue;
            };
            if !handle.ctx.shared(&to_device) || !other.ctx.shared(&from_device) {
                continue;
            }
            let (ours, theirs) = (handle.ctx.status(), other.ctx.status());
            if matches!(ours.state, FolderStateKind::Paused(_))
                || matches!(theirs.state, FolderStateKind::Paused(_))
            {
                continue;
            }
            let sendable = sender
                .store
                .files_for_folder(*folder)
                .await
                .expect("rows")
                .iter()
                .filter(|row| !row.ignored)
                .map(|row| row.file.seq)
                .max()
                .unwrap_or(0);
            let progress = receiver
                .store
                .progress_for(*folder, &from_device)
                .await
                .expect("progress");
            let caught_up = match progress {
                Some((index_id, seq)) => index_id == ours.index_id && seq >= sendable,
                None => sendable == 0,
            };
            if !caught_up {
                return Some(format!(
                    "node {to} lags node {from}: {progress:?}, wants {} {sendable}",
                    ours.index_id
                ));
            }
        }
        None
    }

    fn command_applied(status: &FolderStatus, command: &ApiCommand) -> bool {
        match command {
            ApiCommand::Pause => matches!(status.state, FolderStateKind::Paused(_)),
            ApiCommand::Resume => status.state == FolderStateKind::Active,
            _ => true,
        }
    }

    async fn hash_servable(&self, node: usize, folder: FolderId, hash: ContentHash) -> bool {
        let Some(running) = self.nodes[node].running.as_ref() else {
            return false;
        };
        let Some(handle) = running.handles.get(&FOLDER) else {
            return false;
        };
        if self.store_serves(running, handle, folder, &hash).await {
            return true;
        }
        for (index, other) in self.nodes.iter().enumerate() {
            if index == node {
                continue;
            }
            let Some(other_running) = other.running.as_ref() else {
                continue;
            };
            let Some(other_handle) = other_running.handles.get(&FOLDER) else {
                continue;
            };
            if !handle.ctx.shared(&other.device)
                || !other_handle.ctx.shared(&self.nodes[node].device)
                || !running.sessions.is_live(&other.device)
            {
                continue;
            }
            if self
                .store_serves(other_running, other_handle, folder, &hash)
                .await
            {
                return true;
            }
        }
        false
    }

    async fn store_serves(
        &self,
        running: &Running,
        handle: &FolderHandle,
        folder: FolderId,
        hash: &ContentHash,
    ) -> bool {
        let Ok(candidates) = running.store.live_files_with_hash(folder, hash, 16).await else {
            return false;
        };
        if open_servable(&handle.ctx.root, hash, &candidates).is_some() {
            return true;
        }
        parked_path(&handle.ctx.root.join(".synche/tmp/parked"), hash).exists()
    }

    async fn wait_pending_commands(&mut self) {
        for _ in 0..STEP_BOUND {
            self.pending_commands.retain(|(node, command)| {
                let Some(handle) = self.nodes[*node].running.as_ref() else {
                    return false;
                };
                let Some(folder) = handle.handles.get(&FOLDER) else {
                    return false;
                };
                !Self::command_applied(&folder.ctx.status(), command)
            });
            if self.pending_commands.is_empty() {
                return;
            }
            self.step(0).await;
        }
        self.pending_commands.clear();
    }

    pub async fn settle(&mut self) {
        self.wait_pending_commands().await;
        let mut stable = 0;
        let mut step = FIRST_STEP_MS;
        let mut last = String::new();
        let mut waiting = Vec::new();
        for _ in 0..STEP_BOUND {
            self.step(step).await;
            let (seen, reasons) = self.observe().await;
            if reasons.is_empty() && seen == last {
                stable += step;
                step = (step * 2).min(LONGEST_STEP_MS);
            } else {
                stable = 0;
                step = FIRST_STEP_MS;
            }
            last = seen;
            waiting = reasons;
            if stable >= STABLE_MS {
                return;
            }
        }
        panic!("livelock: {waiting:?}\n{last}");
    }

    fn touched(&mut self, node: usize, rels: &[&str]) {
        let Some(handle) = self.nodes[node]
            .running
            .as_ref()
            .and_then(|running| running.handles.get(&FOLDER))
        else {
            return;
        };
        handle
            .ctx
            .push_hints(false, rels.iter().flat_map(|rel| hint_paths(rel)));
        handle.msgs.try_send(FolderMsg::Wake).expect("wake");
    }

    pub fn path(&self, node: usize, rel: &str) -> PathBuf {
        self.nodes[node].root().join(rel)
    }

    pub fn write(&mut self, node: usize, rel: &str, content: impl AsRef<[u8]>) {
        self.note(format!("write {node} {rel}"));
        let path = self.path(node, rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("parents");
        std::fs::write(&path, content).expect("write");
        self.touched(node, &[rel]);
    }

    pub fn remove(&mut self, node: usize, rel: &str) {
        self.note(format!("remove {node} {rel}"));
        let path = self.path(node, rel);
        if path.is_dir() {
            std::fs::remove_dir_all(&path).expect("remove dir");
        } else {
            std::fs::remove_file(&path).expect("remove file");
        }
        self.touched(node, &[rel]);
    }

    pub fn rename(&mut self, node: usize, from: &str, to: &str) {
        self.note(format!("rename {node} {from} {to}"));
        std::fs::rename(self.path(node, from), self.path(node, to)).expect("rename");
        self.touched(node, &[from, to]);
    }

    pub fn set_executable(&mut self, node: usize, rel: &str) {
        self.note(format!("chmod {node} {rel}"));
        std::fs::set_permissions(self.path(node, rel), std::fs::Permissions::from_mode(0o755))
            .expect("chmod");
        self.touched(node, &[rel]);
    }

    pub fn replace_with_dir(&mut self, node: usize, rel: &str, child: &str, content: &str) {
        self.note(format!("replace {node} {rel} with a directory"));
        std::fs::remove_file(self.path(node, rel)).expect("remove file");
        std::fs::create_dir(self.path(node, rel)).expect("mkdir");
        std::fs::write(self.path(node, rel).join(child), content).expect("write child");
        self.touched(node, &[rel, &format!("{rel}/{child}")]);
    }

    pub fn replace_with_file(&mut self, node: usize, rel: &str, content: &str) {
        self.note(format!("replace {node} {rel} with a file"));
        std::fs::remove_dir_all(self.path(node, rel)).expect("remove dir");
        std::fs::write(self.path(node, rel), content).expect("write");
        self.touched(node, &[rel]);
    }

    pub fn replace_with_symlink(&mut self, node: usize, rel: &str, target: &str) {
        self.note(format!("replace {node} {rel} with a symlink to {target}"));
        std::fs::remove_dir_all(self.path(node, rel)).expect("remove dir");
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, self.path(node, rel)).expect("symlink");
        self.touched(node, &[rel]);
    }

    pub fn read_link(&self, node: usize, rel: &str) -> Option<String> {
        #[cfg(unix)]
        return std::fs::read_link(self.path(node, rel))
            .ok()
            .map(|target| target.to_string_lossy().into_owned());
        #[cfg(not(unix))]
        return None;
    }

    pub fn read(&self, node: usize, rel: &str) -> Option<String> {
        std::fs::read_to_string(self.path(node, rel)).ok()
    }

    pub fn copies(&self, node: usize) -> Vec<(String, String)> {
        let root = self.nodes[node].root();
        let mut found = Vec::new();
        disk_entries(&root, &root, &mut found);
        let mut copies: Vec<(String, String)> = found
            .into_iter()
            .filter(|(rel, _)| RelativePath::try_new(rel).is_ok_and(|path| path.is_conflict_file()))
            .map(|(rel, path)| (rel, std::fs::read_to_string(path).expect("copy content")))
            .collect();
        copies.sort();
        copies
    }

    pub fn command(&mut self, node: usize, command: ApiCommand) {
        self.note(format!("command {node} {command:?}"));
        self.running(node).handles[&FOLDER]
            .msgs
            .try_send(FolderMsg::Command(command.clone()))
            .expect("command");
        self.pending_commands.push((node, command));
    }

    pub fn sabotage(&mut self, from: usize, to: usize, sabotage: Option<Sabotage>) {
        self.note(format!("sabotage {from}->{to} {}", sabotage.is_some()));
        self.net.set_sabotage(from, to, sabotage);
        self.net.drop_connection(from, to);
    }

    pub fn partition(&mut self, a: usize, b: usize) {
        self.note(format!("partition {a} {b}"));
        self.net.partition(a, b);
    }

    pub fn heal(&mut self, a: usize, b: usize) {
        self.note(format!("heal {a} {b}"));
        self.net.heal(a, b);
    }

    pub fn drop_connection(&mut self, a: usize, b: usize) {
        self.note(format!("drop connection {a} {b}"));
        self.net.drop_connection(a, b);
    }

    pub fn set_clock(&mut self, node: usize, offset_ms: i64) {
        self.note(format!("clock {node} {offset_ms}"));
        self.nodes[node]
            .clock
            .offset_ms
            .store(offset_ms, Ordering::SeqCst);
    }

    pub fn snapshot_store(&self, node: usize, name: &str) -> PathBuf {
        assert!(
            self.nodes[node].running.is_none(),
            "snapshot a stopped node"
        );
        let target = self.scratch(name);
        std::fs::create_dir_all(&target).expect("snapshot dir");
        for file in std::fs::read_dir(self.nodes[node].data_dir()).expect("data dir") {
            let file = file.expect("data entry");
            if file.file_name().to_string_lossy().starts_with("data.db") {
                std::fs::copy(file.path(), target.join(file.file_name())).expect("snapshot");
            }
        }
        target
    }

    pub fn delete_store(&mut self, node: usize) {
        assert!(self.nodes[node].running.is_none(), "delete a stopped store");
        self.note(format!("delete store {node}"));
        for file in std::fs::read_dir(self.nodes[node].data_dir()).expect("data dir") {
            let file = file.expect("data entry");
            if file.file_name().to_string_lossy().starts_with("data.db") {
                std::fs::remove_file(file.path()).expect("delete store");
            }
        }
    }

    pub fn restore_store(&mut self, node: usize, snapshot: &Path) {
        self.delete_store(node);
        self.note(format!("restore store {node}"));
        copy_tree(snapshot, &self.nodes[node].data_dir());
    }

    pub fn snapshot_folder(&self, node: usize, name: &str) -> PathBuf {
        let target = self.scratch(name);
        copy_tree(&self.nodes[node].root(), &target);
        target
    }

    pub fn restore_folder(&mut self, node: usize, snapshot: &Path) {
        assert!(
            self.nodes[node].running.is_none(),
            "restore a stopped folder"
        );
        self.note(format!("restore folder {node}"));
        let root = self.nodes[node].root();
        std::fs::remove_dir_all(&root).expect("remove folder");
        copy_tree(snapshot, &root);
    }

    pub fn snapshot_data_dir(&self, node: usize, name: &str) -> PathBuf {
        assert!(
            self.nodes[node].running.is_none(),
            "snapshot a stopped node"
        );
        let target = self.scratch(name);
        copy_tree(&self.nodes[node].base, &target);
        target
    }

    pub fn restore_data_dir(&mut self, node: usize, snapshot: &Path) {
        assert!(self.nodes[node].running.is_none(), "restore a stopped node");
        self.note(format!("restore data dir {node}"));
        for sub in ["data", "folder"] {
            let target = self.nodes[node].base.join(sub);
            std::fs::remove_dir_all(&target).expect("remove");
            copy_tree(&snapshot.join(sub), &target);
        }
    }

    pub async fn mount_other_drive(&mut self, node: usize) {
        self.note(format!("another drive under {node}"));
        if self.nodes[node].running.is_none() {
            self.nodes[node].other_drive = true;
            return;
        }
        let mut row = self.folder_row(node).await;
        row.root_dev = row.root_dev.wrapping_add(1);
        self.running(node)
            .store
            .upsert_folder(&row)
            .await
            .expect("root device");
    }

    pub fn set_ignore(&mut self, node: usize, ignore: &[&str]) {
        assert!(
            self.nodes[node].running.is_none(),
            "config of a stopped node"
        );
        self.nodes[node]
            .folders
            .get_mut(&FOLDER)
            .expect("folder configured")
            .ignore = ignore.iter().map(|p| p.to_string()).collect();
    }

    pub fn rescan(&mut self, node: usize) {
        self.note(format!("rescan {node}"));
        self.running(node).handles[&FOLDER]
            .msgs
            .try_send(FolderMsg::Rescan)
            .expect("rescan");
    }

    pub fn write_aged(&mut self, node: usize, rel: &str, content: impl AsRef<[u8]>, age_s: u64) {
        self.note(format!("write {node} {rel} aged {age_s}"));
        let path = self.path(node, rel);
        std::fs::write(&path, content).expect("write");
        let times = std::fs::FileTimes::new()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(age_s));
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .and_then(|file| file.set_times(times))
            .expect("mtime");
        self.touched(node, &[rel]);
    }

    pub async fn check(&self, expect: &Expect) {
        let all: Vec<usize> = (0..self.nodes.len())
            .filter(|node| self.nodes[*node].running.is_some())
            .collect();
        let converge = expect.converge.clone().unwrap_or_else(|| all.clone());
        let mut views = Vec::new();
        let mut unsynced: HashSet<String> = HashSet::new();
        let mut per_node = HashMap::new();
        for node in &all {
            let rows = self.rows(*node).await;
            let needs = self
                .running(*node)
                .store
                .needs_for_folder(FOLDER)
                .await
                .expect("needs");
            let mut ignored: HashSet<String> = rows
                .iter()
                .filter(|row| row.ignored)
                .map(|row| row.file.path.as_str().to_string())
                .collect();
            for need in &needs {
                if need.state == "ignored" {
                    ignored.insert(need.path.as_str().to_string());
                }
            }
            unsynced.extend(ignored.iter().cloned());
            per_node.insert(*node, (rows, needs, ignored));
        }
        for node in &converge {
            let view: Vec<String> = per_node[node]
                .0
                .iter()
                .filter(|row| !unsynced.contains(row.file.path.as_str()))
                .map(|row| {
                    let file = &row.file;
                    format!(
                        "{} {:?} deleted={} {:?} x={} {:?} {} {:?} {:?}",
                        file.path,
                        file.kind,
                        file.deleted,
                        file.hash.map(blake3::Hash::from),
                        file.executable,
                        file.symlink_target,
                        if file.deleted || file.kind == Kind::Dir {
                            0
                        } else {
                            file.mtime_ns
                        },
                        file.modified_by,
                        file.version
                    )
                })
                .collect();
            views.push((*node, view));
        }
        for pair in views.windows(2) {
            let pending: Vec<String> = [pair[0].0, pair[1].0]
                .iter()
                .flat_map(|node| {
                    per_node[node].1.iter().map(move |need| {
                        format!(
                            "node {node}: {} {} {:?} {:?}",
                            need.path, need.state, need.target.version, need.last_error
                        )
                    })
                })
                .collect();
            assert_eq!(
                pair[0].1, pair[1].1,
                "I1 nodes {} and {} differ, needs {pending:?}",
                pair[0].0, pair[1].0
            );
        }
        for node in &converge {
            let root = self.nodes[*node].root();
            let mut found = Vec::new();
            disk_entries(&root, &root, &mut found);
            let contents: Vec<Vec<u8>> = found
                .iter()
                .filter_map(|(_, path)| std::fs::read(path).ok())
                .collect();
            for kept in &expect.kept {
                assert!(
                    contents.contains(kept),
                    "I2 node {node} lost content {:?}",
                    String::from_utf8_lossy(&kept[..kept.len().min(64)])
                );
            }
            for gone in &expect.gone {
                assert!(
                    std::fs::symlink_metadata(root.join(gone)).is_err(),
                    "I3 node {node} resurrected {gone}"
                );
            }
        }
        let mut copies: BTreeMap<(String, [u8; 32]), BTreeSet<String>> = BTreeMap::new();
        for node in &all {
            let (rows, needs, ignored) = &per_node[node];
            let running = self.running(*node);
            for row in rows {
                let path = row.file.path.as_str();
                assert!(
                    !crate::folder::is_permanently_excluded(&row.file.path),
                    "I4 node {node} indexes {path}"
                );
                for (replica, counter) in row.file.version.iter() {
                    assert!(counter < POISON_FLOOR, "I5 poisoned counter on {path}");
                    assert!(
                        running
                            .store
                            .record(replica)
                            .await
                            .expect("record")
                            .is_some(),
                        "I5 node {node} has no record for an axis of {path}"
                    );
                }
                let live_file = !row.file.deleted && row.file.kind == Kind::File;
                if live_file
                    && let Some(origin) = row.file.path.conflict_origin()
                    && let Some(hash) = row.file.hash
                {
                    copies
                        .entry((origin.as_str().to_string(), hash))
                        .or_default()
                        .insert(path.to_string());
                    if let Some(winner) = rows.iter().find(|other| other.file.path == origin)
                        && !winner.file.deleted
                    {
                        assert!(
                            rows.iter().any(|other| !other.file.deleted
                                && other.file.hash == Some(hash)
                                && other.file.seq < winner.file.seq),
                            "I9 node {node}: {origin} precedes its copy {path}; {:#?}",
                            rows.iter()
                                .map(|r| format!(
                                    "{} seq={} {:?} {} by {:?}",
                                    r.file.path,
                                    r.file.seq,
                                    r.file.version,
                                    r.file.size,
                                    r.file.modified_by.as_bytes()[0]
                                ))
                                .collect::<Vec<_>>()
                        );
                    }
                }
                if live_file
                    && !row.ignored
                    && !needs.iter().any(|need| need.path == row.file.path)
                    && !matches!(self.state(*node), FolderStateKind::Paused(_))
                {
                    let on_disk = compute_hash_blocking(&self.path(*node, path))
                        .unwrap_or_else(|e| panic!("I8 node {node} cannot read {path}: {e}"));
                    assert_eq!(Some(on_disk.hash), row.file.hash, "I8 node {node} {path}");
                }
            }
            let root = self.nodes[*node].root();
            let mut found = Vec::new();
            disk_entries(&root, &root, &mut found);
            for (rel, _) in found {
                if ignored.contains(&rel) || matches!(self.state(*node), FolderStateKind::Paused(_))
                {
                    continue;
                }
                let listed = rows
                    .iter()
                    .any(|row| row.file.path.as_str() == rel && !row.file.deleted);
                let skipped = self.nodes[*node].folders[&FOLDER].ignore.contains(&rel);
                assert!(
                    listed || skipped,
                    "I8 node {node} has the unindexed file {rel}"
                );
            }
        }
        for ((origin, _), paths) in copies {
            assert!(paths.len() <= 1, "I7 {origin} has copies {paths:?}");
        }
        assert_eq!(holds::duplicate_issues(), Vec::new(), "I5 counters reused");
        assert_eq!(
            self.net.closes_sent(&Close::ProtocolError),
            0,
            "I6 a session broke the protocol"
        );
    }

    pub async fn finish(mut self) {
        let running: Vec<usize> = (0..self.nodes.len())
            .filter(|node| self.nodes[*node].running.is_some())
            .collect();
        for node in running {
            self.stop(node).await;
        }
    }
}
