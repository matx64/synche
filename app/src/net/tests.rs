use super::codec::{FRAME_HEADER_LEN, TAG_CLOSE, TAG_FOLDERS, TAG_HELLO, TAG_INDEX, TAG_REPLICAS};
use super::link::{BoxRecv, BoxSend, Link};
use super::messages::{Close, FolderState, Folders, Hello, IndexBatch, PROTOCOL_VERSION};
use super::session::{
    CloseSignal, FileServer, FolderExchange, PullError, STREAM_GIT, SessionConfig, SessionDeps,
    SessionEnd, SessionSet, pull,
};
use super::sim::{SimLink, SimPair, pair};
use crate::identity::{DeviceKey, NoWhois, TrustStore, fresh_instance, now_unix_ms};
use crate::model::{DeviceId, FileInfo, FolderId, Kind, Version};
use crate::store::{Store, StoreLimits};
use crate::util::hash::ContentHash;
use crate::util::paths::RelativePath;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex as TokioMutex;
use tokio::time::timeout;

pub(crate) const WAIT: Duration = Duration::from_secs(5);

pub(crate) const PEER_FOLDER: FolderId = 1;
pub(crate) const UNSHARED_FOLDER: FolderId = 2;
pub(crate) const HELD_HASH: ContentHash = [0xAB; 32];
pub(crate) const UNKNOWN_HASH: ContentHash = [0x00; 32];

const STREAM_SERVE_BYTES: &[u8] = b"held-bytes";

fn serve_hash() -> ContentHash {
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
    let trust = TrustStore::new(load.doc, config_dir, local_id, store.clone(), whois);
    TestNode {
        _dirs: dirs,
        key,
        instance: fresh_instance(),
        store,
        trust,
        sessions: SessionSet::with_ping_window(local_id, window),
        close_signal: CloseSignal::default(),
    }
}

impl TestNode {
    pub fn config(&self) -> SessionConfig {
        SessionConfig {
            device_name: "test-node".to_string(),
            instance: self.instance,
            ..SessionConfig::default()
        }
    }
}

#[derive(Default)]
pub(crate) struct StubFoldersState {
    pub shared: HashSet<(DeviceId, FolderId)>,
    pub advertise: HashMap<DeviceId, Vec<FolderState>>,
    pub forwarded: Vec<(DeviceId, IndexBatch)>,
}

pub(crate) struct StubFolders {
    pub state: TokioMutex<StubFoldersState>,
}

impl StubFolders {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: TokioMutex::new(StubFoldersState::default()),
        })
    }

    pub async fn share_with(&self, peer: DeviceId, folder: FolderId) {
        self.state.lock().await.shared.insert((peer, folder));
    }

    pub async fn set_advertise(&self, peer: DeviceId, folders: Vec<FolderState>) {
        self.state.lock().await.advertise.insert(peer, folders);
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

    async fn outbound(
        &self,
        _peer: &DeviceId,
        _peer_entry: &FolderState,
        _incremental: bool,
    ) -> Vec<IndexBatch> {
        Vec::new()
    }

    async fn forward_batch(&self, peer: &DeviceId, batch: IndexBatch) {
        self.state.lock().await.forwarded.push((*peer, batch));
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

    pub async fn handshake(&mut self, hello: &Hello) {
        self.send_hello(hello).await;
        let (tag, _) = self.recv_frame().await.expect("peer hello");
        assert_eq!(tag, TAG_HELLO, "first frame from the session is Hello");
        loop {
            let (tag, payload) = self.recv_frame().await.expect("peer exchange frame");
            if tag == TAG_CLOSE {
                return;
            }
            if tag == TAG_REPLICAS {
                continue;
            }
            assert_eq!(tag, TAG_FOLDERS, "unexpected frame tag {tag}");
            let frame: Folders = postcard::from_bytes(&payload).expect("folders frame");
            if !frame.more {
                break;
            }
        }
        let complete = Folders {
            folders: Vec::new(),
            more: false,
            partial: false,
        };
        let payload = postcard::to_allocvec(&complete).expect("encode folders");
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
    node.trust.pair(remote, "raw-peer").await.expect("pair");
    let folders = StubFolders::new();
    let files = StubFiles::new();
    let sim = pair();
    let session = spawn_acceptor(&node, sim.acceptor, remote, folders.clone(), files.clone()).await;
    let mut peer = RawPeer::open(&sim.dialer).await;
    peer.handshake(&hello_for("raw-peer", fresh_instance()))
        .await;
    (node, peer, session, sim.dialer, folders, files)
}

#[derive(serde::Serialize)]
struct WireFile<'a> {
    path: &'a str,
    kind: u8,
    size: u64,
    mtime_ns: i64,
    executable: bool,
    hash: Option<[u8; 32]>,
    symlink_target: Option<String>,
    deleted: bool,
    version: Vec<(u64, u64)>,
    modified_by: [u8; 32],
    seq: u64,
}

#[derive(serde::Serialize)]
struct WireBatch<'a> {
    folder_id: u128,
    index_id: u64,
    files: Vec<WireFile<'a>>,
    last_seq: u64,
    epoch: u64,
}

/// Table T1: framing and payload limits, one row per misbehaving frame.
#[tokio::test]
async fn test_wire_codec() {
    async fn start_row(remote_byte: u8) -> (TestNode, RawPeer, RunningSession, SimLink) {
        let remote = DeviceId::from_bytes([remote_byte; 32]);
        let (node, peer, session, link, _folders, _files) = session_pair(remote).await;
        (node, peer, session, link)
    }

    async fn expect_bare_close(
        row: &str,
        node: TestNode,
        peer: &mut RawPeer,
        session: RunningSession,
    ) {
        let end = expect_end(session).await;
        assert_eq!(
            end.sent, None,
            "{row}: a bare protocol close must not send a Close frame ({:?})",
            end.sent
        );
        let problem = end.problem.as_deref().unwrap_or_default();
        assert!(
            problem.contains("bad control frame")
                || problem.contains("first control frame")
                || problem.contains("peer closed the control stream")
                || problem.contains("connection closed"),
            "{row}: unexpected problem {problem:?}"
        );
        drop(node);
        let mut sink = Vec::new();
        let _ = timeout(WAIT, peer.rx.read_to_end(&mut sink)).await;
    }

    {
        let (node, mut peer, session, _link) = start_row(0xA1).await;
        let mut header = vec![TAG_HELLO];
        header.extend_from_slice(&4097u32.to_le_bytes());
        peer.send_raw(&header).await;
        expect_bare_close("length above the per-type cap", node, &mut peer, session).await;
    }

    {
        let (node, mut peer, session, _link) = start_row(0xA2).await;
        peer.send_raw(&[TAG_HELLO, 0xFF, 0xFF, 0xFF, 0xFF]).await;
        expect_bare_close("length prefix u32::MAX", node, &mut peer, session).await;
    }

    {
        let (node, mut peer, session, _link) = start_row(0xA3).await;
        let long_target = "a".repeat(4097);
        let batch = IndexBatch {
            files: vec![FileInfo {
                symlink_target: Some(long_target),
                ..file_info("target.txt", &[(1, 1)])
            }],
            ..batch_for(PEER_FOLDER, Vec::new())
        };
        peer.send_batch(TAG_INDEX, &batch).await;
        expect_bare_close(
            "symlink target above the field cap",
            node,
            &mut peer,
            session,
        )
        .await;
    }

    {
        let (node, mut peer, session, _link) = start_row(0xA4).await;
        let mut axes = Vec::new();
        for i in 0..=4096u64 {
            axes.push((i, 1));
        }
        let batch = batch_for(PEER_FOLDER, vec![file_info("a.txt", &axes)]);
        peer.send_batch(TAG_INDEX, &batch).await;
        expect_bare_close(
            "version vector above the field cap",
            node,
            &mut peer,
            session,
        )
        .await;
    }

    {
        let (node, mut peer, session, _link) = start_row(0xA5).await;
        let long_path = "a".repeat(4097);
        let wire = over_long_path_batch(&long_path);
        peer.send_unchecked_frame(TAG_INDEX, &wire).await;
        expect_bare_close(
            "path above the field cap on the wire",
            node,
            &mut peer,
            session,
        )
        .await;
    }

    {
        let (node, mut peer, session, _link) = start_row(0xA6).await;
        let mut truncated = vec![TAG_FOLDERS, 0x40, 0x00, 0x00, 0x00];
        truncated.extend_from_slice(&[0u8; 16]);
        peer.send_raw(&truncated).await;
        peer.tx.shutdown().await.expect("shutdown");
        expect_bare_close("frame truncated mid-payload", node, &mut peer, session).await;
    }

    {
        let (node, mut peer, session, _link) = start_row(0xA7).await;
        peer.send_unchecked_frame(TAG_CLOSE, &[0x7F, 0x00]).await;
        expect_bare_close("payload fails to decode", node, &mut peer, session).await;
    }

    {
        let (node, mut peer, session, _link) = start_row(0xA8).await;
        peer.send_unchecked_frame(99, &[0x00]).await;
        expect_bare_close("unknown tag", node, &mut peer, session).await;
    }

    {
        let healthy_node = test_node().await;
        let healthy_remote = DeviceId::from_bytes([0xB1; 32]);
        healthy_node
            .trust
            .pair(healthy_remote, "healthy")
            .await
            .expect("pair");
        let healthy_folders = StubFolders::new();
        let healthy_files = StubFiles::new();
        let healthy_sim: SimPair = pair();
        let healthy = spawn_acceptor(
            &healthy_node,
            healthy_sim.acceptor,
            healthy_remote,
            healthy_folders.clone(),
            healthy_files.clone(),
        )
        .await;
        let mut healthy_peer = RawPeer::open(&healthy_sim.dialer).await;
        healthy_peer
            .handshake(&hello_for("healthy", fresh_instance()))
            .await;

        let (node, mut peer, session, _link) = start_row(0xA9).await;
        let mut truncated = vec![TAG_FOLDERS, 0x40, 0x00, 0x00, 0x00];
        truncated.extend_from_slice(&[0u8; 16]);
        peer.send_raw(&truncated).await;
        peer.tx.shutdown().await.expect("shutdown");
        expect_bare_close(
            "truncated frame; other sessions unaffected",
            node,
            &mut peer,
            session,
        )
        .await;

        assert!(
            !healthy.handle.is_finished(),
            "other sessions unaffected: healthy session ended early"
        );
        let payload = postcard::to_allocvec(&Close::Normal).expect("encode close");
        healthy_peer.send_unchecked_frame(TAG_CLOSE, &payload).await;
        let end = expect_end(healthy).await;
        assert_eq!(end.received, Some(Close::Normal));
    }
}

fn over_long_path_batch(path: &str) -> Vec<u8> {
    let batch = WireBatch {
        folder_id: PEER_FOLDER,
        index_id: 7,
        files: vec![WireFile {
            path,
            kind: 0,
            size: 1,
            mtime_ns: 0,
            executable: false,
            hash: Some([0x11; 32]),
            symlink_target: None,
            deleted: false,
            version: vec![(1, 1)],
            modified_by: [0x22; 32],
            seq: 1,
        }],
        last_seq: 1,
        epoch: 3,
    };
    postcard::to_allocvec(&batch).expect("encode wire batch")
}

/// Table T1: session admission and enforcement, one row per peer behavior.
#[tokio::test]
async fn test_wire_session() {
    let remote = DeviceId::from_bytes([0x55; 32]);

    {
        let node = test_node().await;
        node.trust.pair(remote, "raw-peer").await.expect("pair");
        let sim = pair();
        let session = spawn_acceptor(
            &node,
            sim.acceptor,
            remote,
            StubFolders::new(),
            StubFiles::new(),
        )
        .await;
        let mut peer = RawPeer::open(&sim.dialer).await;
        let mut hello = hello_for("raw-peer", fresh_instance());
        hello.protocol = 2;
        peer.send_hello(&hello).await;
        assert_eq!(
            peer.read_to_close().await,
            Some(Close::ProtocolError),
            "Hello.protocol = 2"
        );
        let end = expect_end(session).await;
        assert_eq!(end.sent, Some(Close::ProtocolError));
    }

    {
        let node = test_node().await;
        node.trust.pair(remote, "raw-peer").await.expect("pair");
        let sim = pair();
        let session = spawn_acceptor(
            &node,
            sim.acceptor,
            remote,
            StubFolders::new(),
            StubFiles::new(),
        )
        .await;
        let mut peer = RawPeer::open(&sim.dialer).await;
        let payload = postcard::to_allocvec(&Close::Normal).expect("encode close");
        peer.send_unchecked_frame(TAG_CLOSE, &payload).await;
        let end = expect_end(session).await;
        assert!(
            end.problem
                .as_deref()
                .unwrap_or_default()
                .contains("first control frame"),
            "first frame is not Hello: {:?}",
            end.problem
        );
        assert_eq!(end.sent, None);
        drop(node);
    }

    {
        let (node, peer, session, link, ..) = session_pair(remote).await;
        for stream_type in [7u8, 8, STREAM_GIT] {
            let mut stream = link.open_bi().await.expect("open violation stream");
            stream
                .0
                .write_all(&[stream_type])
                .await
                .expect("write type byte");
        }
        let end = expect_end(session).await;
        assert_eq!(
            end.sent,
            Some(Close::ProtocolError),
            "unknown stream types and a git stream without the capability"
        );
        drop((peer, node));
    }

    {
        let (node, mut peer, session, _link, folders, _files) = session_pair(remote).await;
        let unshared = batch_for(UNSHARED_FOLDER, vec![file_info("a.txt", &[(1, 1)])]);
        for _ in 0..3 {
            peer.send_batch(TAG_INDEX, &unshared).await;
        }
        let end = expect_end(session).await;
        assert_eq!(
            end.sent,
            Some(Close::ProtocolError),
            "batch for a folder not shared with that device"
        );
        assert!(
            folders.forwarded().await.is_empty(),
            "unshared batch must be dropped"
        );
        drop(node);
    }

    {
        let (node, mut peer, session, _link, folders, _files) = session_pair(remote).await;
        folders.share_with(remote, PEER_FOLDER).await;
        let batch = batch_for(PEER_FOLDER, vec![file_info("a.txt", &[(0xDEAD_BEEF, 5)])]);
        peer.send_batch(TAG_INDEX, &batch).await;
        let forwarded = timeout(WAIT, async {
            loop {
                let current = folders.forwarded().await;
                if !current.is_empty() {
                    return current;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("batch not forwarded");
        assert_eq!(
            forwarded.len(),
            1,
            "batch whose row uses a replica not yet sent is still forwarded"
        );
        let payload = postcard::to_allocvec(&Close::Normal).expect("encode close");
        peer.send_unchecked_frame(TAG_CLOSE, &payload).await;
        let end = expect_end(session).await;
        assert_eq!(
            end.received,
            Some(Close::Normal),
            "session stays up after an H2-rejecting batch"
        );
        drop(node);
    }

    {
        let (node, peer, session, link, _folders, _files) = session_pair(remote).await;
        let mut hasher = blake3::Hasher::new();
        let mut sink = Vec::new();
        let error = pull(
            &link,
            UNSHARED_FOLDER,
            &HELD_HASH,
            0,
            &mut hasher,
            &mut sink,
        )
        .await
        .expect_err("unshared request must fail");
        assert!(
            matches!(error, PullError::Unshared),
            "Request for an unshared folder: {error:?}"
        );
        drop((node, peer, session));
    }

    {
        let (node, peer, session, link, folders, files) = session_pair(remote).await;
        folders.share_with(remote, PEER_FOLDER).await;
        files
            .hold(PEER_FOLDER, serve_hash(), STREAM_SERVE_BYTES)
            .await;
        let mut hasher = blake3::Hasher::new();
        let mut sink = Vec::new();
        let size = pull(&link, PEER_FOLDER, &serve_hash(), 0, &mut hasher, &mut sink)
            .await
            .expect("held content must be served");
        assert_eq!(size, STREAM_SERVE_BYTES.len() as u64);
        assert_eq!(sink.as_slice(), STREAM_SERVE_BYTES);
        drop((node, peer, session));
    }

    {
        let (node, peer, session, link, folders, _files) = session_pair(remote).await;
        folders.share_with(remote, PEER_FOLDER).await;
        let mut hasher = blake3::Hasher::new();
        let mut sink = Vec::new();
        let error = pull(&link, PEER_FOLDER, &UNKNOWN_HASH, 0, &mut hasher, &mut sink)
            .await
            .expect_err("unknown hash must not be served");
        assert!(
            matches!(error, PullError::NotAvailable),
            "Request for an unknown hash: {error:?}"
        );
        drop((node, peer, session));
    }

    {
        let (node, peer, session, link, folders, files) = session_pair(remote).await;
        folders.share_with(remote, PEER_FOLDER).await;
        files
            .hold_oversize(PEER_FOLDER, serve_hash(), STREAM_SERVE_BYTES)
            .await;
        let mut hasher = blake3::Hasher::new();
        let mut sink = Vec::new();
        let error = pull(&link, PEER_FOLDER, &serve_hash(), 0, &mut hasher, &mut sink)
            .await
            .expect_err("oversize transfer must be rejected");
        assert!(
            matches!(error, PullError::TooManyBytes),
            "transfer larger than the advertised size: {error:?}"
        );
        drop((node, peer, session));
    }

    {
        let (node, peer, session, link, folders, files) = session_pair(remote).await;
        folders.share_with(remote, PEER_FOLDER).await;
        let wrong = b"not-the-requested-content".to_vec();
        files.hold(PEER_FOLDER, serve_hash(), &wrong).await;
        let mut hasher = blake3::Hasher::new();
        let mut sink = Vec::new();
        let error = pull(&link, PEER_FOLDER, &serve_hash(), 0, &mut hasher, &mut sink)
            .await
            .expect_err("content mismatch must be rejected");
        assert!(
            matches!(error, PullError::HashMismatch),
            "transfer content does not match the requested hash: {error:?}"
        );
        drop((node, peer, session));
    }

    {
        let (node, mut peer, session, _link, _folders, _files) = session_pair(remote).await;
        let payload = postcard::to_allocvec(&Close::Resync).expect("encode close");
        peer.send_unchecked_frame(TAG_CLOSE, &payload).await;
        let end = expect_end(session).await;
        assert_eq!(end.received, Some(Close::Resync), "peer Close.Resync");
        assert_eq!(end.sent, None);
        drop(node);
    }

    {
        let (node, mut peer, session, _link, _folders, _files) = session_pair(remote).await;
        let payload = postcard::to_allocvec(&Close::Normal).expect("encode close");
        peer.send_unchecked_frame(TAG_CLOSE, &payload).await;
        let end = expect_end(session).await;
        assert_eq!(end.received, Some(Close::Normal));
        assert_eq!(end.sent, None);
        assert!(
            node.sessions.error(&remote).is_none(),
            "clean disconnect keeps no error record"
        );
    }
}
