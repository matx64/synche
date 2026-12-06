use super::codec::{FRAME_HEADER_LEN, TAG_CLOSE, TAG_FOLDERS, TAG_HELLO};
use super::git_port::{Attachment, GitPeer, GitPipe};
use super::link::{BoxRecv, BoxSend, Link};
use super::messages::{
    Close, FolderState, Folders, GitOpen, GitReply, Head, Hello, IndexBatch, PROTOCOL_VERSION,
    RepoState,
};
use super::session::{
    Applied, CloseSignal, FileServer, FolderExchange, OUTBOUND_CHANNEL, STREAM_PING, SessionConfig,
    SessionDeps, SessionEnd, SessionSet,
};
use super::sim::{SimLink, pair};
use crate::identity::{DeviceKey, NoWhois, TrustStore, fresh_instance, now_unix_ms};
use crate::model::{DeviceId, FileInfo, FolderId, Kind, Version};
use crate::store::{FolderRow, Store, StoreLimits};
use crate::util::hash::ContentHash;
use crate::util::paths::RelativePath;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex as TokioMutex;
use tokio::time::timeout;

pub(crate) mod codec;
pub(crate) mod session;

pub(crate) const WAIT: Duration = Duration::from_secs(5);

pub(crate) const PEER_FOLDER: FolderId = 1;
pub(crate) const UNSHARED_FOLDER: FolderId = 2;
pub(crate) const HELD_HASH: ContentHash = [0xAB; 32];
pub(crate) const UNKNOWN_HASH: ContentHash = [0x00; 32];

pub(crate) const STREAM_SERVE_BYTES: &[u8] = b"held-bytes";

pub(crate) fn serve_hash() -> ContentHash {
    let mut hasher = blake3::Hasher::new();
    hasher.update(STREAM_SERVE_BYTES);
    *hasher.finalize().as_bytes()
}

pub(crate) struct TestNode {
    pub _dirs: TempDir,
    pub key: DeviceKey,
    pub instance: [u8; 16],
    pub store: Arc<Store>,
    pub trust: Arc<TrustStore>,
    pub sessions: Arc<SessionSet>,
    pub close_signal: CloseSignal,
}

pub(crate) async fn test_node() -> TestNode {
    test_node_with_ping_window(Duration::from_secs(5)).await
}

pub(crate) async fn test_node_with_ping_window(window: Duration) -> TestNode {
    test_node_with_parts(
        window,
        Arc::new(NoWhois) as Arc<dyn crate::identity::TailscaleWhois>,
    )
    .await
}

pub(crate) async fn test_node_with_parts(
    window: Duration,
    whois: Arc<dyn crate::identity::TailscaleWhois>,
) -> TestNode {
    let dirs = TempDir::new().expect("temp dir");
    let data_dir = dirs.path().join("data");
    let config_dir = dirs.path().join("config");
    tokio::fs::create_dir_all(&data_dir)
        .await
        .expect("data dir");
    tokio::fs::create_dir_all(&config_dir)
        .await
        .expect("config dir");
    let home = dirs.path().join("home");
    tokio::fs::write(
        config_dir.join("config.toml"),
        format!("home_path = \"{}\"\n", home.display()),
    )
    .await
    .expect("seed config");
    let key = DeviceKey::load_or_create(&data_dir)
        .await
        .expect("device key");
    let local_id = key.id();
    let store = Arc::new(
        Store::open(
            &data_dir,
            local_id,
            Arc::new(key.clone()),
            now_unix_ms(),
            StoreLimits::default(),
        )
        .await
        .expect("store"),
    );
    let load = crate::config::load(&config_dir).await.expect("config load");
    let sessions = SessionSet::with_ping_window(local_id, window);
    let trust = TrustStore::new(load.doc, config_dir, local_id, store.clone(), whois);
    TestNode {
        _dirs: dirs,
        key,
        instance: fresh_instance().expect("instance id"),
        store,
        trust,
        sessions,
        close_signal: CloseSignal::default(),
    }
}

impl TestNode {
    pub fn config(&self) -> SessionConfig {
        SessionConfig {
            device_name: "test-node".to_string(),
            ..SessionConfig::new(self.instance)
        }
    }

    pub async fn hold_folder(&self, folder_id: FolderId, index_id: u64, max_seq: u64) {
        self.store
            .upsert_folder(&FolderRow {
                folder_id,
                name: "docs".to_string(),
                adoption_id: 5,
                index_id,
                max_seq,
                generation: 0,
                root_dev: 0,
                restore_pending: false,
                rejections_overflow: false,
                state: "active".to_string(),
            })
            .await
            .expect("folder row");
    }
}

#[derive(Default)]
pub(crate) struct StubFoldersState {
    pub shared: HashSet<(DeviceId, FolderId)>,
    pub advertise: HashMap<DeviceId, Vec<FolderState>>,
    pub batches: Vec<IndexBatch>,
    pub forwarded: Vec<(DeviceId, IndexBatch)>,
    pub violations: usize,
    pub stall: bool,
}

pub(crate) struct StubFolders {
    pub state: TokioMutex<StubFoldersState>,
    changes: tokio::sync::watch::Sender<u64>,
    offered: std::sync::Mutex<Vec<(DeviceId, FolderId)>>,
}

impl StubFolders {
    pub fn new() -> Arc<Self> {
        let (changes, _) = tokio::sync::watch::channel(0u64);
        Arc::new(Self {
            state: TokioMutex::new(StubFoldersState::default()),
            changes,
            offered: std::sync::Mutex::new(Vec::new()),
        })
    }

    pub async fn bump(&self) {
        self.changes.send_modify(|revision| *revision += 1);
    }

    pub async fn offered(&self) -> Vec<(DeviceId, FolderId)> {
        self.offered.lock().expect("offered lock").clone()
    }

    pub async fn share_with(&self, peer: DeviceId, folder: FolderId) {
        self.state.lock().await.shared.insert((peer, folder));
    }

    pub async fn set_advertise(&self, peer: DeviceId, folders: Vec<FolderState>) {
        self.state.lock().await.advertise.insert(peer, folders);
    }

    pub async fn set_batches(&self, batches: Vec<IndexBatch>) {
        self.state.lock().await.batches = batches;
    }

    pub async fn set_forward(&self, violations: usize, stall: bool) {
        let mut state = self.state.lock().await;
        state.violations = violations;
        state.stall = stall;
    }

    pub async fn forwarded(&self) -> Vec<(DeviceId, IndexBatch)> {
        self.state.lock().await.forwarded.clone()
    }
}

#[async_trait::async_trait]
impl FolderExchange for StubFolders {
    async fn advertise(&self, peer: &DeviceId) -> Vec<FolderState> {
        self.state
            .lock()
            .await
            .advertise
            .get(peer)
            .cloned()
            .unwrap_or_default()
    }

    fn shared(&self, peer: &DeviceId, folder: FolderId) -> bool {
        match self.state.try_lock() {
            Ok(state) => state.shared.contains(&(*peer, folder)),
            Err(_) => false,
        }
    }

    fn offer(&self, peer: &DeviceId, entry: &FolderState) {
        self.offered
            .lock()
            .expect("offered lock")
            .push((*peer, entry.folder_id));
    }

    fn changes(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        Some(self.changes.subscribe())
    }

    async fn outbound(
        &self,
        _peer: &DeviceId,
        _peer_entry: &FolderState,
        _incremental: bool,
    ) -> tokio::sync::mpsc::Receiver<IndexBatch> {
        let (tx, rx) = tokio::sync::mpsc::channel(OUTBOUND_CHANNEL);
        let batches = std::mem::take(&mut self.state.lock().await.batches);
        for batch in batches {
            tx.send(batch).await.expect("batch queue");
        }
        rx
    }

    async fn forward_batch(&self, peer: &DeviceId, batch: IndexBatch) -> Applied {
        let (violations, stall) = {
            let mut state = self.state.lock().await;
            state.forwarded.push((*peer, batch));
            (state.violations, state.stall)
        };
        if stall {
            std::future::pending::<()>().await;
        }
        Applied {
            violations,
            resync: false,
        }
    }
}

pub(crate) struct StubFiles {
    pub content: TokioMutex<HashMap<(FolderId, ContentHash), Vec<u8>>>,
    pub oversize: TokioMutex<HashMap<(FolderId, ContentHash), Vec<u8>>>,
}

impl StubFiles {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            content: TokioMutex::new(HashMap::new()),
            oversize: TokioMutex::new(HashMap::new()),
        })
    }

    pub async fn hold(&self, folder: FolderId, hash: ContentHash, bytes: &[u8]) {
        self.content
            .lock()
            .await
            .insert((folder, hash), bytes.to_vec());
    }

    pub async fn hold_oversize(&self, folder: FolderId, hash: ContentHash, bytes: &[u8]) {
        self.oversize
            .lock()
            .await
            .insert((folder, hash), bytes.to_vec());
    }
}

#[async_trait::async_trait]
impl FileServer for StubFiles {
    async fn lookup(&self, folder: FolderId, hash: &ContentHash) -> Option<u64> {
        let content = self.content.lock().await;
        if let Some(bytes) = content.get(&(folder, *hash)) {
            return Some(bytes.len() as u64);
        }
        drop(content);
        self.oversize
            .lock()
            .await
            .get(&(folder, *hash))
            .map(|bytes| bytes.len() as u64)
    }

    async fn stream(
        &self,
        folder: FolderId,
        hash: &ContentHash,
        offset: u64,
        tx: &mut BoxSend,
    ) -> std::io::Result<()> {
        let bytes = {
            let content = self.content.lock().await;
            match content.get(&(folder, *hash)) {
                Some(bytes) => bytes.clone(),
                None => {
                    let oversize = self.oversize.lock().await;
                    oversize.get(&(folder, *hash)).cloned().ok_or_else(|| {
                        std::io::Error::new(std::io::ErrorKind::NotFound, "content vanished")
                    })?
                }
            }
        };
        let start = offset.min(bytes.len() as u64) as usize;
        tx.write_all(&bytes[start..]).await?;
        if self.oversize.lock().await.contains_key(&(folder, *hash)) {
            tx.write_all(&[0xFF; 16]).await?;
        }
        Ok(())
    }
}

pub(crate) struct RawPeer {
    pub tx: BoxSend,
    pub rx: BoxRecv,
}

impl RawPeer {
    pub async fn open(link: &SimLink) -> Self {
        let (tx, rx) = link.open_bi().await.expect("open raw control stream");
        Self { tx, rx }
    }

    pub async fn send_hello(&mut self, hello: &Hello) {
        let payload = postcard::to_allocvec(hello).expect("encode hello");
        self.send_unchecked_frame(TAG_HELLO, &payload).await;
    }

    pub async fn send_unchecked_frame(&mut self, tag: u8, payload: &[u8]) {
        let mut frame = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
        frame.push(tag);
        frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        frame.extend_from_slice(payload);
        self.tx.write_all(&frame).await.expect("write raw frame");
    }

    pub async fn send_raw(&mut self, bytes: &[u8]) {
        self.tx.write_all(bytes).await.expect("write raw bytes");
    }

    pub async fn recv_frame(&mut self) -> std::io::Result<(u8, Vec<u8>)> {
        timeout(WAIT, super::codec::read_frame(&mut self.rx))
            .await
            .expect("frame read timed out")
            .map_err(|error| std::io::Error::other(error.to_string()))
    }

    pub async fn read_peer_exchange(&mut self) {
        let (tag, _) = self.recv_frame().await.expect("peer hello");
        assert_eq!(tag, TAG_HELLO, "first frame from the session is Hello");
        loop {
            let (tag, _) = self.recv_frame().await.expect("peer exchange frame");
            if tag == TAG_CLOSE || tag == TAG_FOLDERS {
                break;
            }
        }
    }

    pub async fn handshake(&mut self, hello: &Hello) {
        self.send_hello(hello).await;
        self.read_peer_exchange().await;
        let folders = Folders {
            folders: Vec::new(),
            more: false,
            partial: false,
        };
        if let Ok(payload) = postcard::to_allocvec(&folders) {
            let mut frame = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
            frame.push(TAG_FOLDERS);
            frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            frame.extend_from_slice(&payload);
            let _ = self.tx.write_all(&frame).await;
        }
    }

    pub async fn send_folders(&mut self, folders: &Folders) {
        let payload = postcard::to_allocvec(folders).expect("encode folders");
        self.send_unchecked_frame(TAG_FOLDERS, &payload).await;
    }

    pub async fn read_to_close(&mut self) -> Option<Close> {
        loop {
            let (tag, payload) = self.recv_frame().await.expect("frames until Close");
            if tag == TAG_CLOSE {
                return Some(postcard::from_bytes(&payload).expect("close frame"));
            }
        }
    }

    pub async fn send_batch(&mut self, tag: u8, batch: &IndexBatch) {
        let payload = postcard::to_allocvec(batch).expect("encode batch");
        self.send_unchecked_frame(tag, &payload).await;
    }
}

pub(crate) fn serve_probe_pongs(link: SimLink) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let Ok((mut tx, mut rx)) = link.accept_bi().await else {
                return;
            };
            let mut type_byte = [0u8; 1];
            if tokio::io::AsyncReadExt::read_exact(&mut rx, &mut type_byte)
                .await
                .is_err()
            {
                return;
            }
            if type_byte[0] == STREAM_PING {
                let mut payload = [0u8; 1];
                if tokio::io::AsyncReadExt::read_exact(&mut rx, &mut payload)
                    .await
                    .is_err()
                {
                    return;
                }
                if tokio::io::AsyncWriteExt::write_all(&mut tx, &payload)
                    .await
                    .is_err()
                {
                    return;
                }
            }
        }
    })
}

pub(crate) fn hello_for(name: &str, instance: [u8; 16]) -> Hello {
    Hello {
        protocol: PROTOCOL_VERSION,
        app_version: "test".to_string(),
        device_name: name.to_string(),
        capabilities: 0,
        instance,
        replicas_have: None,
    }
}

pub(crate) fn file_info(path: &str, axes: &[(u64, u64)]) -> FileInfo {
    FileInfo {
        path: RelativePath::try_new(path).expect("path"),
        kind: Kind::File,
        size: 1,
        mtime_ns: 0,
        executable: false,
        hash: Some([0x11; 32]),
        symlink_target: None,
        deleted: false,
        version: Version::from_pairs(axes.to_vec()),
        modified_by: DeviceId::from_bytes([0x22; 32]),
        seq: 1,
    }
}

pub(crate) fn batch_for(folder: FolderId, files: Vec<FileInfo>) -> IndexBatch {
    let last_seq = files.iter().map(|file| file.seq).max().unwrap_or(0);
    IndexBatch {
        folder_id: folder,
        index_id: 7,
        files,
        last_seq,
        epoch: 3,
    }
}

pub(crate) fn peer_folder_entry(
    index_id: u64,
    epoch: u64,
    progress: Option<(u64, u64)>,
) -> FolderState {
    FolderState {
        folder_id: PEER_FOLDER,
        shared: true,
        name_hint: "docs".to_string(),
        index_id,
        max_seq: 0,
        progress,
        vouches: Vec::new(),
        epoch,
        restart: false,
        paused: false,
    }
}

#[derive(Default)]
pub(crate) struct StubGit {
    pub received: std::sync::atomic::AtomicUsize,
    changes: tokio::sync::watch::Sender<u64>,
}

#[async_trait::async_trait]
impl GitPeer for StubGit {
    async fn serve(&self, _: &GitOpen) -> Result<Box<dyn GitPipe>, GitReply> {
        Err(GitReply::NotARepo)
    }

    async fn states(&self, _: &DeviceId) -> Vec<RepoState> {
        Vec::new()
    }

    fn changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.changes.subscribe()
    }

    fn attach(&self, _: &DeviceId, _: &str, _: Arc<dyn Link>) -> Attachment {
        Box::new(())
    }

    fn received(&self, _: &DeviceId, _: RepoState) {
        self.received
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    async fn offered(&self, _: &DeviceId, _: FolderId, _: &str, _: &Head) {}

    async fn forget_peer(&self, _: &DeviceId) {}
}

pub(crate) struct RunningSession {
    pub handle: tokio::task::JoinHandle<SessionEnd>,
}

pub(crate) async fn expect_end(session: RunningSession) -> SessionEnd {
    timeout(WAIT, session.handle)
        .await
        .expect("session did not end")
        .expect("session task panicked")
}

pub(crate) fn session_deps(
    node: &TestNode,
    folders: Arc<StubFolders>,
    files: Arc<StubFiles>,
) -> SessionDeps {
    SessionDeps {
        trust: node.trust.clone(),
        store: node.store.clone(),
        folders,
        files,
        sessions: node.sessions.clone(),
        close_signal: node.close_signal.clone(),
        config: node.config(),
        admitted: None,
        git: None,
    }
}

pub(crate) async fn spawn_acceptor(
    node: &TestNode,
    acceptor: SimLink,
    remote: DeviceId,
    folders: Arc<StubFolders>,
    files: Arc<StubFiles>,
) -> RunningSession {
    let deps = session_deps(node, folders, files);
    let handle = tokio::spawn(super::session::run(Arc::new(acceptor), remote, false, deps));
    RunningSession { handle }
}

pub(crate) async fn spawn_dialer(
    node: &TestNode,
    dialer: SimLink,
    remote: DeviceId,
    folders: Arc<StubFolders>,
    files: Arc<StubFiles>,
) -> RunningSession {
    let deps = session_deps(node, folders, files);
    let handle = tokio::spawn(super::session::run(Arc::new(dialer), remote, true, deps));
    RunningSession { handle }
}

pub(crate) async fn pair_on_node(
    node: &TestNode,
    remote: DeviceId,
) -> (
    RawPeer,
    RunningSession,
    SimLink,
    Arc<StubFolders>,
    Arc<StubFiles>,
) {
    node.trust.pair(remote, "raw-peer").await.expect("pair");
    let folders = StubFolders::new();
    let files = StubFiles::new();
    let sim = pair();
    let session = spawn_acceptor(node, sim.acceptor, remote, folders.clone(), files.clone()).await;
    let mut peer = RawPeer::open(&sim.dialer).await;
    peer.handshake(&hello_for(
        "raw-peer",
        fresh_instance().expect("instance id"),
    ))
    .await;
    (peer, session, sim.dialer, folders, files)
}

pub(crate) async fn prepared_session(
    node: &TestNode,
    remote: DeviceId,
    folders: Arc<StubFolders>,
) -> (RawPeer, RunningSession, SimLink, Arc<StubFiles>) {
    node.trust.pair(remote, "raw-peer").await.expect("pair");
    let files = StubFiles::new();
    let sim = pair();
    let session = spawn_acceptor(node, sim.acceptor, remote, folders.clone(), files.clone()).await;
    let mut peer = RawPeer::open(&sim.dialer).await;
    peer.handshake(&hello_for(
        "raw-peer",
        fresh_instance().expect("instance id"),
    ))
    .await;
    (peer, session, sim.dialer, files)
}

pub(crate) async fn sender_session(
    node: &TestNode,
    remote: DeviceId,
    advertise: Vec<FolderState>,
    batches: Vec<IndexBatch>,
) -> (
    RawPeer,
    RunningSession,
    SimLink,
    Arc<StubFolders>,
    Arc<StubFiles>,
) {
    node.trust.pair(remote, "raw-peer").await.expect("pair");
    let folders = StubFolders::new();
    folders.share_with(remote, PEER_FOLDER).await;
    folders.set_advertise(remote, advertise).await;
    folders.set_batches(batches).await;
    let files = StubFiles::new();
    let sim = pair();
    let session = spawn_acceptor(node, sim.acceptor, remote, folders.clone(), files.clone()).await;
    let peer = RawPeer::open(&sim.dialer).await;
    (peer, session, sim.dialer, folders, files)
}

pub(crate) async fn next_tags(peer: &mut RawPeer, wait: Duration) -> Vec<u8> {
    let mut tags = Vec::new();
    while let Ok(Ok((tag, _))) = timeout(wait, super::codec::read_frame(&mut peer.rx)).await {
        tags.push(tag);
    }
    tags
}

pub(crate) async fn session_pair(
    remote: DeviceId,
) -> (
    TestNode,
    RawPeer,
    RunningSession,
    SimLink,
    Arc<StubFolders>,
    Arc<StubFiles>,
) {
    let node = test_node().await;
    let (peer, session, link, folders, files) = pair_on_node(&node, remote).await;
    (node, peer, session, link, folders, files)
}
