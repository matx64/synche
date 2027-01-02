use super::{
    HELD_HASH, PEER_FOLDER, RawPeer, RunningSession, STREAM_SERVE_BYTES, StubFiles, StubFolders,
    StubGit, TestNode, UNKNOWN_HASH, UNSHARED_FOLDER, WAIT, batch_for, expect_end, file_info,
    hello_for, next_tags, pair_on_node, peer_folder_entry, prepared_session, sender_session,
    serve_hash, session_deps, session_pair, spawn_acceptor, spawn_dialer, test_node,
};
use crate::identity::{DeviceKey, fresh_instance, now_unix_ms};
use crate::model::{DeviceId, FolderId, ReplicaRecord};
use crate::net::codec::{
    TAG_CLOSE, TAG_FOLDERS, TAG_INDEX, TAG_INDEX_UPDATE, TAG_REPLICAS, TAG_REPO_STATE,
};
use crate::net::git_port::GitPeer;
use crate::net::link::Link;
use crate::net::messages::{
    CAP_GIT, Close, FolderState, Folders, Head, Hello, IndexBatch, ObjectFormat, PROTOCOL_VERSION,
    Replicas, RepoState,
};
use crate::net::session::{Applied, PullError, STREAM_FILE, STREAM_GIT, STREAM_PING, pull};
use crate::net::sim::{Sabotage, SimLink, pair};
use crate::store::VerifiedRecord;
use ed25519_dalek::SigningKey;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};

async fn open_session(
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
    let peer = RawPeer::open(&sim.dialer).await;
    (peer, session, sim.dialer, folders, files)
}

struct BurstFolders {
    remote: DeviceId,
}

#[async_trait::async_trait]
impl crate::net::session::FolderExchange for BurstFolders {
    async fn advertise(&self, _peer: &DeviceId) -> Vec<FolderState> {
        vec![peer_folder_entry(7, 1, None)]
    }

    fn shared(&self, peer: &DeviceId, folder: FolderId) -> bool {
        *peer == self.remote && folder == PEER_FOLDER
    }

    async fn outbound(
        &self,
        _peer: &DeviceId,
        _peer_entry: &FolderState,
        _incremental: bool,
    ) -> mpsc::Receiver<IndexBatch> {
        let (tx, rx) = mpsc::channel(crate::net::session::OUTBOUND_CHANNEL);
        tokio::spawn(async move {
            for i in 0..5000u64 {
                let mut batch = batch_for(PEER_FOLDER, Vec::new());
                batch.last_seq = i;
                if tx.send(batch).await.is_err() {
                    return;
                }
            }
        });
        rx
    }

    async fn forward_batch(&self, _peer: &DeviceId, _batch: IndexBatch) -> Applied {
        Applied::default()
    }
}

/// Table T1: session admission and enforcement, one row per peer behavior.
enum GitProbe {
    Stream,
    State(FolderId),
}

async fn git_capability(remote: DeviceId) {
    let rows = [
        ("git stream, the peer lacks git", true, 0, GitProbe::Stream),
        ("git stream, we lack git", false, CAP_GIT, GitProbe::Stream),
        (
            "repo state, the peer lacks git",
            true,
            0,
            GitProbe::State(PEER_FOLDER),
        ),
        (
            "repo state, we lack git",
            false,
            CAP_GIT,
            GitProbe::State(PEER_FOLDER),
        ),
        (
            "repo state for an unshared folder",
            true,
            CAP_GIT,
            GitProbe::State(UNSHARED_FOLDER),
        ),
    ];
    for (row, ours, theirs, probe) in rows {
        let node = test_node().await;
        node.trust.pair(remote, "raw-peer").await.expect("pair");
        let folders = StubFolders::new();
        folders.share_with(remote, PEER_FOLDER).await;
        let git = Arc::new(StubGit::default());
        let mut deps = session_deps(&node, folders, StubFiles::new());
        deps.git = ours.then(|| git.clone() as Arc<dyn GitPeer>);
        let sim = pair();
        let session = RunningSession {
            handle: tokio::spawn(crate::net::session::run(
                Arc::new(sim.acceptor),
                remote,
                false,
                deps,
            )),
        };
        let mut peer = RawPeer::open(&sim.dialer).await;
        let mut hello = hello_for("raw-peer", fresh_instance().expect("instance id"));
        hello.capabilities = theirs;
        peer.send_hello(&hello).await;
        let (_, payload) = peer.recv_frame().await.expect("hello");
        let answered: Hello = postcard::from_bytes(&payload).expect("hello");
        assert_eq!(answered.capabilities == CAP_GIT, ours, "{row}: advertised");
        peer.send_folders(&Folders {
            folders: Vec::new(),
            more: false,
            partial: false,
        })
        .await;
        let mut streams = Vec::new();
        for _ in 0..3 {
            match probe {
                GitProbe::Stream => {
                    let mut stream = loop {
                        if node.sessions.is_live(&remote) {
                            break sim.dialer.open_bi().await.expect("git stream");
                        }
                        tokio::task::yield_now().await;
                    };
                    stream.0.write_all(&[STREAM_GIT]).await.expect("type byte");
                    streams.push(stream);
                }
                GitProbe::State(folder_id) => {
                    let state = RepoState {
                        folder_id,
                        repo: String::new(),
                        object_format: ObjectFormat::Sha1,
                        head: Head::Unborn("main".to_string()),
                        head_stamp: (0, DeviceId::from_bytes([0; 32])),
                        worktrees: Vec::new(),
                        linked: Vec::new(),
                        unlinked: Vec::new(),
                        marks: Vec::new(),
                        refs: [0; 32],
                    };
                    let payload = postcard::to_allocvec(&state).expect("state");
                    peer.send_unchecked_frame(TAG_REPO_STATE, &payload).await;
                }
            }
        }
        assert_eq!(
            expect_end(session).await.sent,
            Some(Close::ProtocolError),
            "{row}"
        );
        assert_eq!(git.received.load(Ordering::SeqCst), 0, "{row}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_wire_session() {
    let remote = DeviceId::from_bytes([0x55; 32]);
    {
        let node = test_node().await;
        let (mut peer, session, _link, _folders, _files) = open_session(&node, remote).await;
        let mut hello = hello_for("raw-peer", fresh_instance().expect("instance id"));
        hello.protocol = PROTOCOL_VERSION + 1;
        peer.send_hello(&hello).await;
        assert_eq!(
            peer.read_to_close().await,
            Some(Close::ProtocolError),
            "a newer Hello.protocol"
        );
        let end = expect_end(session).await;
        assert_eq!(end.sent, Some(Close::ProtocolError));
        drop(node);
    }
    {
        let node = test_node().await;
        let (mut peer, session, _link, _folders, _files) = open_session(&node, remote).await;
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
        let node = test_node().await;
        let (peer, session, link, ..) = open_session(&node, remote).await;
        for stream_type in [STREAM_FILE, STREAM_GIT] {
            let mut stream = link.open_bi().await.expect("open pre-admission stream");
            stream
                .0
                .write_all(&[stream_type])
                .await
                .expect("write type byte");
            let mut byte = [0u8; 1];
            let read = timeout(WAIT, stream.1.read(&mut byte))
                .await
                .expect("pre-admission stream is answered");
            assert!(
                !matches!(read, Ok(n) if n > 0),
                "file and git streams are reset before admission"
            );
        }
        let mut ping = link.open_bi().await.expect("open pre-admission ping");
        ping.0
            .write_all(&[STREAM_PING, 0x33])
            .await
            .expect("write ping");
        let mut echoed = [0u8; 1];
        timeout(WAIT, ping.1.read_exact(&mut echoed))
            .await
            .expect("ping answered before admission")
            .expect("read pong");
        assert_eq!(echoed[0], 0x33, "pings are answered before admission");
        session.handle.abort();
        drop((peer, node));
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
    git_capability(remote).await;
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
        let batch = batch_for(PEER_FOLDER, vec![file_info("a.txt", &[(1, 1)])]);
        for _ in 0..3 {
            peer.send_batch(TAG_INDEX, &batch).await;
        }
        let end = expect_end(session).await;
        assert_eq!(
            end.sent,
            Some(Close::ProtocolError),
            "a batch for a folder the peer never declared is a protocol violation"
        );
        assert!(
            folders.forwarded().await.is_empty(),
            "an undeclared batch is never forwarded"
        );
        drop(node);
    }
    {
        let (node, mut peer, session, _link, _folders, _files) = session_pair(remote).await;
        node.hold_folder(PEER_FOLDER, 1, 3).await;
        peer.send_folders(&Folders {
            folders: vec![FolderState {
                vouches: vec![crate::identity::Vouch {
                    device: DeviceId::from_bytes([0x33; 32]),
                    revoked: false,
                }],
                ..peer_folder_entry(1, 1, None)
            }],
            more: false,
            partial: false,
        })
        .await;
        let payload = postcard::to_allocvec(&Close::Normal).expect("encode close");
        peer.send_unchecked_frame(TAG_CLOSE, &payload).await;
        let _ = timeout(WAIT, session.handle).await;
        let stored = node.store.vouches_for(PEER_FOLDER).await.expect("vouches");
        assert!(
            stored.is_empty(),
            "vouches from a peer we do not share the folder with are not stored"
        );
        drop(node);
    }
    {
        let (node, mut peer, session, _link, folders, _files) = session_pair(remote).await;
        node.hold_folder(PEER_FOLDER, 1, 1).await;
        peer.send_folders(&Folders {
            folders: vec![FolderState {
                vouches: vec![crate::identity::Vouch {
                    device: DeviceId::from_bytes([0x44; 32]),
                    revoked: false,
                }],
                ..peer_folder_entry(2, 2, None)
            }],
            more: false,
            partial: false,
        })
        .await;
        let mut offered = false;
        for _ in 0..50 {
            if folders
                .offered()
                .await
                .iter()
                .any(|(peer, folder)| *peer == remote && *folder == PEER_FOLDER)
            {
                offered = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(offered, "the unshared entry became an offer");
        folders.share_with(remote, PEER_FOLDER).await;
        folders.bump().await;
        let mut stored = Vec::new();
        for _ in 0..50 {
            stored = node.store.vouches_for(PEER_FOLDER).await.expect("vouches");
            if !stored.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            !stored.is_empty(),
            "a share accepted after the greeting replays the peer's vouches"
        );
        drop((node, peer, session));
    }
    for (violations, stall, expected) in
        [(3, false, Close::ProtocolError), (0, true, Close::Shutdown)]
    {
        let (node, mut peer, session, _link, folders, _files) = session_pair(remote).await;
        folders.share_with(remote, PEER_FOLDER).await;
        folders.set_forward(violations, stall).await;
        peer.send_folders(&Folders {
            folders: vec![peer_folder_entry(1, 1, None)],
            more: false,
            partial: false,
        })
        .await;
        let batch = batch_for(PEER_FOLDER, vec![file_info("a.txt", &[(1, 1)])]);
        peer.send_batch(TAG_INDEX, &batch).await;
        if stall {
            timeout(WAIT, async {
                while folders.forwarded().await.is_empty() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("batch reaches the stalled folder");
            node.close_signal.signal(Close::Shutdown);
        }
        let end = expect_end(session).await;
        assert_eq!(
            end.sent,
            Some(expected),
            "violations returned by forward_batch count at once, and a stalled forward ends with the session"
        );
        drop(node);
    }
    {
        let (node, mut peer, session, _link, folders, _files) = session_pair(remote).await;
        folders.share_with(remote, PEER_FOLDER).await;
        peer.send_folders(&Folders {
            folders: vec![peer_folder_entry(1, 1, None)],
            more: false,
            partial: false,
        })
        .await;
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
        let (node, mut peer, session, link, folders, _files) = session_pair(remote).await;
        folders.share_with(remote, PEER_FOLDER).await;
        peer.send_folders(&Folders {
            folders: vec![peer_folder_entry(1, 1, None)],
            more: false,
            partial: false,
        })
        .await;
        for i in 0..3u64 {
            let mut stream = link.open_bi().await.expect("open probe stream");
            stream
                .0
                .write_all(&[STREAM_PING, 0x00])
                .await
                .expect("write probe");
            let batch = batch_for(PEER_FOLDER, vec![file_info("a.txt", &[(10 + i, 1)])]);
            peer.send_batch(TAG_INDEX, &batch).await;
        }
        let payload = postcard::to_allocvec(&Close::Normal).expect("encode close");
        peer.send_unchecked_frame(TAG_CLOSE, &payload).await;
        let end = expect_end(session).await;
        assert_eq!(
            end.received,
            Some(Close::Normal),
            "control frames stay aligned while streams are accepted mid-exchange"
        );
        assert!(
            end.problem.is_none(),
            "no desync problem with interleaved streams: {:?}",
            end.problem
        );
        let forwarded = folders.forwarded().await;
        assert_eq!(
            forwarded.len(),
            3,
            "every interleaved control frame is still decoded and forwarded"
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
            STREAM_SERVE_BYTES.len() as u64,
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
        let size = pull(
            &link,
            PEER_FOLDER,
            &serve_hash(),
            0,
            STREAM_SERVE_BYTES.len() as u64,
            &mut hasher,
            &mut sink,
        )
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
        let error = pull(
            &link,
            PEER_FOLDER,
            &UNKNOWN_HASH,
            0,
            STREAM_SERVE_BYTES.len() as u64,
            &mut hasher,
            &mut sink,
        )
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
        let error = pull(
            &link,
            PEER_FOLDER,
            &serve_hash(),
            0,
            STREAM_SERVE_BYTES.len() as u64,
            &mut hasher,
            &mut sink,
        )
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
        let error = pull(
            &link,
            PEER_FOLDER,
            &serve_hash(),
            0,
            wrong.len() as u64,
            &mut hasher,
            &mut sink,
        )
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
    {
        let node = test_node().await;
        let folders = StubFolders::new();
        folders.share_with(remote, PEER_FOLDER).await;
        folders
            .set_advertise(remote, vec![peer_folder_entry(42, 4, None)])
            .await;
        node.hold_folder(PEER_FOLDER, 42, 10).await;
        node.store
            .mark_index_sent(PEER_FOLDER, &remote, 42, 5)
            .await
            .expect("seed index_sent");
        let (mut peer, session, _link, _files) =
            prepared_session(&node, remote, folders.clone()).await;
        let first = batch_for(PEER_FOLDER, vec![file_info("a.txt", &[(1, 1)])]);
        let second = batch_for(PEER_FOLDER, vec![file_info("b.txt", &[(2, 2)])]);
        let second_last_seq = second.last_seq;
        folders.set_batches(vec![first, second]).await;
        peer.send_folders(&Folders {
            folders: vec![peer_folder_entry(42, 9, Some((42, 3)))],
            more: false,
            partial: false,
        })
        .await;
        let mut frames = Vec::new();
        for _ in 0..2 {
            let (tag, payload) = peer.recv_frame().await.expect("index frame");
            assert_eq!(tag, TAG_INDEX_UPDATE, "claim at or below our sent record");
            frames.push(postcard::from_bytes::<IndexBatch>(&payload).expect("batch"));
        }
        assert_eq!(frames.len(), 2, "sender drains the whole outbound queue");
        assert_eq!(frames[0].folder_id, PEER_FOLDER);
        assert_eq!(
            frames[0].epoch, 9,
            "batch epoch is overwritten with the peer's epoch"
        );
        assert_eq!(
            frames[0].index_id, 7,
            "incremental batches keep the producer index_id"
        );
        let sent = node
            .store
            .index_sent(PEER_FOLDER, &remote)
            .await
            .expect("index_sent")
            .expect("index_sent recorded before the frame left");
        assert_eq!(sent, (7, second_last_seq), "progress advances");
        drop((node, peer));
        let _ = timeout(WAIT, session.handle).await;
    }
    {
        let node = test_node().await;
        let folders = StubFolders::new();
        folders.share_with(remote, PEER_FOLDER).await;
        folders
            .set_advertise(remote, vec![peer_folder_entry(42, 4, None)])
            .await;
        node.hold_folder(PEER_FOLDER, 42, 10).await;
        node.store
            .mark_index_sent(PEER_FOLDER, &remote, 42, 5)
            .await
            .expect("seed index_sent");
        let (mut peer, session, _link, _files) =
            prepared_session(&node, remote, folders.clone()).await;
        let first = batch_for(PEER_FOLDER, vec![file_info("a.txt", &[(1, 1)])]);
        let full_last_seq = first.last_seq;
        folders.set_batches(vec![first]).await;
        peer.send_folders(&Folders {
            folders: vec![peer_folder_entry(42, 9, Some((42, 7)))],
            more: false,
            partial: false,
        })
        .await;
        let (tag, payload) = peer.recv_frame().await.expect("index frame");
        assert_eq!(
            tag, TAG_INDEX,
            "a claim above our sent record forces a full index"
        );
        let frame = postcard::from_bytes::<IndexBatch>(&payload).expect("batch");
        assert_ne!(
            frame.index_id, 42,
            "the full index carries the producer index_id, not the rotated-out one"
        );
        let stored = node
            .store
            .folder_index_id(PEER_FOLDER)
            .await
            .expect("folder row")
            .expect("folder index_id");
        assert_ne!(stored, 42, "the rotation is persisted on the folder row");
        let sent = node
            .store
            .index_sent(PEER_FOLDER, &remote)
            .await
            .expect("index_sent")
            .expect("index_sent under the new index_id");
        assert_eq!(sent, (frame.index_id, full_last_seq), "progress resets");
        drop((node, peer));
        let _ = timeout(WAIT, session.handle).await;
    }
    {
        let node = test_node().await;
        let (mut peer, session, _link, _folders, _files) = open_session(&node, remote).await;
        let signing = SigningKey::from_bytes(&[0x0B; 32]);
        let record =
            VerifiedRecord::verify(ReplicaRecord::sign(&signing, [7u8; 16])).expect("record");
        node.store
            .insert_records(&[record])
            .await
            .expect("seed records");
        let records_id = node.store.records_id();
        node.store
            .mark_records_sent(&remote, records_id, 5)
            .await
            .expect("seed records_sent");
        let mut hello = hello_for("raw-peer", fresh_instance().expect("instance id"));
        hello.replicas_have = Some((records_id, 7));
        peer.send_hello(&hello).await;
        let mut replicas = None;
        loop {
            let (tag, payload) = peer.recv_frame().await.expect("exchange frame");
            if tag == TAG_REPLICAS {
                replicas =
                    Some(postcard::from_bytes::<Replicas>(&payload).expect("replicas frame"));
                break;
            }
            if tag == TAG_CLOSE {
                break;
            }
        }
        let frame = replicas.expect("replicas frame after a stale claim");
        assert_ne!(
            frame.records_id, records_id,
            "a claim above our sent record rotates records_id"
        );
        assert_eq!(frame.records.len(), 1, "the full record list is re-sent");
        drop((node, peer));
        let _ = timeout(WAIT, session.handle).await;
    }
    {
        let node = test_node().await;
        let a_remote = DeviceId::from_bytes([0x61; 32]);
        let b_remote = DeviceId::from_bytes([0x62; 32]);
        let (peer_a, session_a, link_a, _folders_a, _files_a) = pair_on_node(&node, a_remote).await;
        let (mut peer_b, session_b, _link_b, _folders_b, _files_b) =
            pair_on_node(&node, b_remote).await;
        for _ in 0..3 {
            let mut stream = link_a.open_bi().await.expect("violation stream");
            stream.0.write_all(&[7u8]).await.expect("write type byte");
        }
        let end_a = expect_end(session_a).await;
        assert_eq!(
            end_a.sent,
            Some(Close::ProtocolError),
            "violations close only their own session"
        );
        let payload = postcard::to_allocvec(&Close::Normal).expect("encode close");
        peer_b.send_unchecked_frame(TAG_CLOSE, &payload).await;
        let end_b = expect_end(session_b).await;
        assert_eq!(
            end_b.received,
            Some(Close::Normal),
            "a sibling session on the same node is unaffected by the other session's violations"
        );
        drop((node, peer_a));
    }
    {
        let node = test_node().await;
        let batch = batch_for(PEER_FOLDER, vec![file_info("a.txt", &[(9, 1)])]);
        let (mut peer, session, _link, _folders, _files) = sender_session(
            &node,
            remote,
            vec![peer_folder_entry(7, 1, None)],
            vec![batch],
        )
        .await;
        peer.send_hello(&hello_for(
            "raw-peer",
            fresh_instance().expect("instance id"),
        ))
        .await;
        peer.read_peer_exchange().await;
        let mut entry = peer_folder_entry(8, 1, None);
        entry.paused = true;
        peer.send_folders(&Folders {
            folders: vec![entry],
            more: false,
            partial: false,
        })
        .await;
        let tags = next_tags(&mut peer, Duration::from_millis(500)).await;
        assert!(
            !tags.contains(&TAG_INDEX) && !tags.contains(&TAG_INDEX_UPDATE),
            "a paused peer entry starts no sender: {tags:?}"
        );
        drop((node, peer));
        let _ = timeout(WAIT, session.handle).await;
    }
    {
        let node = test_node().await;
        let batch = batch_for(PEER_FOLDER, vec![file_info("a.txt", &[(9, 1)])]);
        let (mut peer, session, _link, _folders, _files) = sender_session(
            &node,
            remote,
            vec![peer_folder_entry(7, 1, None)],
            vec![batch],
        )
        .await;
        peer.send_hello(&hello_for(
            "raw-peer",
            fresh_instance().expect("instance id"),
        ))
        .await;
        peer.read_peer_exchange().await;
        let mut entry = peer_folder_entry(8, 1, None);
        entry.shared = false;
        peer.send_folders(&Folders {
            folders: vec![entry],
            more: false,
            partial: false,
        })
        .await;
        let tags = next_tags(&mut peer, Duration::from_millis(500)).await;
        assert!(
            !tags.contains(&TAG_INDEX),
            "an unshared peer entry starts no sender: {tags:?}"
        );
        drop((node, peer));
        let _ = timeout(WAIT, session.handle).await;
    }
    {
        let node = test_node().await;
        let (mut peer, session, _link, folders, _files) = sender_session(
            &node,
            remote,
            vec![peer_folder_entry(7, 1, None)],
            Vec::new(),
        )
        .await;
        peer.send_hello(&hello_for(
            "raw-peer",
            fresh_instance().expect("instance id"),
        ))
        .await;
        peer.read_peer_exchange().await;
        peer.send_folders(&Folders {
            folders: vec![peer_folder_entry(8, 1, None)],
            more: false,
            partial: false,
        })
        .await;
        let _ = next_tags(&mut peer, Duration::from_millis(300)).await;
        node.store
            .author_counter(now_unix_ms())
            .await
            .expect("author");
        let replica = node.store.replica().await.expect("replica");
        folders
            .set_batches(vec![batch_for(
                PEER_FOLDER,
                vec![file_info("a.txt", &[(replica, 1)])],
            )])
            .await;
        let mut entry = peer_folder_entry(8, 2, None);
        entry.restart = true;
        peer.send_folders(&Folders {
            folders: vec![entry],
            more: false,
            partial: true,
        })
        .await;
        let tags = next_tags(&mut peer, Duration::from_millis(500)).await;
        assert_eq!(
            tags.first(),
            Some(&TAG_REPLICAS),
            "a replica created mid-session flushes its record before the batch that uses it: {tags:?}"
        );
        drop((node, peer));
        let _ = timeout(WAIT, session.handle).await;
    }
    {
        let node = test_node().await;
        node.store
            .author_counter(now_unix_ms())
            .await
            .expect("author");
        let recs = node.store.records_for_send(0).await.expect("records");
        let max = recs.last().map(|(_, r)| *r).expect("one record");
        node.store
            .mark_records_sent(&remote, node.store.records_id(), max)
            .await
            .expect("mark");
        let (mut peer, session, _link, _folders, _files) = sender_session(
            &node,
            remote,
            vec![peer_folder_entry(7, 1, None)],
            Vec::new(),
        )
        .await;
        peer.send_hello(&hello_for(
            "raw-peer",
            fresh_instance().expect("instance id"),
        ))
        .await;
        let mut got = 0usize;
        loop {
            let (tag, payload) = peer.recv_frame().await.expect("exchange frame");
            if tag == TAG_REPLICAS {
                let frame = postcard::from_bytes::<Replicas>(&payload).expect("replicas frame");
                got += frame.records.len();
            }
            if tag == TAG_FOLDERS {
                break;
            }
        }
        assert_eq!(
            got,
            recs.len(),
            "Hello with replicas_have = None must get every record"
        );
        drop((node, peer));
        let _ = timeout(WAIT, session.handle).await;
    }
    {
        let node = test_node().await;
        node.store
            .author_counter(now_unix_ms())
            .await
            .expect("author");
        let before = node.store.records_id();
        let (mut peer, session, _link, _folders, _files) = sender_session(
            &node,
            remote,
            vec![peer_folder_entry(7, 1, None)],
            Vec::new(),
        )
        .await;
        let mut hello = hello_for("raw-peer", fresh_instance().expect("instance id"));
        hello.replicas_have = Some((before, 50));
        peer.send_hello(&hello).await;
        peer.read_peer_exchange().await;
        assert_ne!(
            node.store.records_id(),
            before,
            "claim on our records_id with nothing ever sent must rotate"
        );
        drop((node, peer));
        let _ = timeout(WAIT, session.handle).await;
    }
    {
        let node = test_node().await;
        node.hold_folder(PEER_FOLDER, 7, 10).await;
        let (mut peer, session, _link, _folders, _files) = sender_session(
            &node,
            remote,
            vec![peer_folder_entry(7, 1, None)],
            Vec::new(),
        )
        .await;
        peer.send_hello(&hello_for(
            "raw-peer",
            fresh_instance().expect("instance id"),
        ))
        .await;
        peer.read_peer_exchange().await;
        peer.send_folders(&Folders {
            folders: vec![peer_folder_entry(8, 1, Some((7, 150)))],
            more: false,
            partial: false,
        })
        .await;
        let _ = next_tags(&mut peer, Duration::from_millis(300)).await;
        assert_ne!(
            node.store.folder_index_id(PEER_FOLDER).await.expect("id"),
            Some(7),
            "progress claim with no index_sent must rotate"
        );
        drop((node, peer));
        let _ = timeout(WAIT, session.handle).await;
    }
    {
        let node = test_node().await;
        node.trust.pair(remote, "raw-peer").await.expect("pair");
        let folders = StubFolders::new();
        folders.share_with(remote, PEER_FOLDER).await;
        folders
            .set_advertise(remote, vec![peer_folder_entry(7, 1, None)])
            .await;
        node.hold_folder(PEER_FOLDER, 7, 10).await;
        let files = StubFiles::new();
        let sim = pair();
        sim.dialer.set_outbound(Sabotage {
            fragment_after: Some(3),
            ..Sabotage::default()
        });
        let session = spawn_acceptor(&node, sim.acceptor, remote, folders.clone(), files).await;
        let mut peer = RawPeer::open(&sim.dialer).await;
        peer.send_hello(&hello_for(
            "raw-peer",
            fresh_instance().expect("instance id"),
        ))
        .await;
        peer.read_peer_exchange().await;
        peer.send_folders(&Folders {
            folders: vec![peer_folder_entry(8, 1, None)],
            more: false,
            partial: false,
        })
        .await;
        let split = batch_for(PEER_FOLDER, vec![file_info("a.txt", &[(1, 1)])]);
        let payload = postcard::to_allocvec(&split).expect("encode batch");
        peer.send_unchecked_frame(TAG_INDEX, &payload).await;
        let mut probe = sim.dialer.open_bi().await.expect("probe stream mid-frame");
        probe
            .0
            .write_all(&[STREAM_PING, 0xAB])
            .await
            .expect("write probe byte");
        let clean = batch_for(PEER_FOLDER, vec![file_info("b.txt", &[(2, 2)])]);
        peer.send_batch(TAG_INDEX_UPDATE, &clean).await;
        let payload = postcard::to_allocvec(&Close::Normal).expect("encode close");
        peer.send_unchecked_frame(TAG_CLOSE, &payload).await;
        let end = expect_end(session).await;
        assert_eq!(
            end.received,
            Some(Close::Normal),
            "control stream stays aligned while a frame is half-delivered: {:?}",
            end.problem
        );
        assert_eq!(end.sent, None);
        assert_eq!(
            folders.forwarded().await.len(),
            2,
            "both batches decoded across the half-delivered frame"
        );
        drop((node, peer));
    }
    {
        let (node, mut peer, session, link, _folders, _files) = session_pair(remote).await;
        let mut probe = link.open_bi().await.expect("open ping stream");
        probe
            .0
            .write_all(&[STREAM_PING, 0xAB])
            .await
            .expect("write ping");
        let mut echoed = [0u8; 1];
        probe.1.read_exact(&mut echoed).await.expect("ping echoed");
        assert_eq!(echoed[0], 0xAB, "type-15 ping echoes one payload byte");
        let payload = postcard::to_allocvec(&Close::Normal).expect("encode close");
        peer.send_unchecked_frame(TAG_CLOSE, &payload).await;
        let end = expect_end(session).await;
        assert_eq!(end.sent, None, "a ping stream is not a violation");
        drop(node);
    }
    {
        let (node, peer, session, link, folders, files) = session_pair(remote).await;
        folders.share_with(remote, PEER_FOLDER).await;
        let wrong = b"abc".to_vec();
        files.hold(PEER_FOLDER, serve_hash(), &wrong).await;
        let mut hasher = blake3::Hasher::new();
        let mut sink = Vec::new();
        let error = pull(
            &link,
            PEER_FOLDER,
            &serve_hash(),
            0,
            STREAM_SERVE_BYTES.len() as u64,
            &mut hasher,
            &mut sink,
        )
        .await
        .expect_err("size mismatch must be rejected");
        assert!(
            matches!(error, PullError::SizeMismatch),
            "Response::Ok{{size}} mismatching the expected size: {error:?}"
        );
        assert!(
            sink.is_empty(),
            "rejected before any body byte reached the sink"
        );
        drop((node, peer, session));
    }
    {
        let node = test_node().await;
        let burst_remote = DeviceKey::generate().expect("device key").id();
        node.trust
            .pair(burst_remote, "raw-peer")
            .await
            .expect("pair");
        let folders = Arc::new(BurstFolders {
            remote: burst_remote,
        });
        let files = StubFiles::new();
        let sim = pair();
        let deps = crate::net::session::SessionDeps {
            trust: node.trust.clone(),
            store: node.store.clone(),
            folders,
            files,
            sessions: node.sessions.clone(),
            close_signal: node.close_signal.clone(),
            config: node.config(),
            admitted: None,
            git: None,
        };
        let _session = tokio::spawn(crate::net::session::run(
            Arc::new(sim.acceptor),
            burst_remote,
            false,
            deps,
        ));
        let mut peer = RawPeer::open(&sim.dialer).await;
        peer.send_hello(&hello_for(
            "raw-peer",
            fresh_instance().expect("instance id"),
        ))
        .await;
        peer.read_peer_exchange().await;
        peer.send_folders(&Folders {
            folders: vec![peer_folder_entry(7, 1, None)],
            more: false,
            partial: false,
        })
        .await;
        let _ = timeout(Duration::from_millis(300), sleep(Duration::ZERO)).await;
        let mut entry = peer_folder_entry(7, 2, None);
        entry.restart = true;
        peer.send_folders(&Folders {
            folders: vec![entry],
            more: false,
            partial: true,
        })
        .await;
        let mut n = 0usize;
        loop {
            match timeout(
                Duration::from_millis(500),
                crate::net::codec::read_frame(&mut peer.rx),
            )
            .await
            {
                Err(_) => break,
                Ok(Err(e)) => {
                    panic!("frame {n} after a displaced sender keeps the stream aligned: {e}")
                }
                Ok(Ok((tag, payload))) => {
                    if tag == TAG_INDEX {
                        postcard::from_bytes::<IndexBatch>(&payload)
                            .expect("index frame decodes whole");
                    }
                    n += 1;
                    if n > 20000 {
                        break;
                    }
                }
            }
        }
        assert!(
            n > 1000,
            "sender replacement between frames never splits a frame: {n}"
        );
        drop(node);
    }
    {
        let node = test_node().await;
        let (mut peer, session, _link, _folders, _files) = sender_session(
            &node,
            remote,
            vec![peer_folder_entry(7, 1, None)],
            Vec::new(),
        )
        .await;
        peer.send_hello(&hello_for(
            "raw-peer",
            fresh_instance().expect("instance id"),
        ))
        .await;
        peer.read_peer_exchange().await;
        let entry = FolderState {
            folder_id: UNSHARED_FOLDER,
            shared: true,
            name_hint: "sneaky".to_string(),
            index_id: 9,
            max_seq: 0,
            progress: None,
            vouches: Vec::new(),
            epoch: 1,
            restart: false,
            paused: false,
            worktree: false,
        };
        peer.send_folders(&Folders {
            folders: vec![entry],
            more: false,
            partial: false,
        })
        .await;
        let batch = batch_for(UNSHARED_FOLDER, vec![file_info("a.txt", &[(1, 1)])]);
        for _ in 0..3 {
            peer.send_batch(TAG_INDEX, &batch).await;
        }
        let end = expect_end(session).await;
        assert_eq!(
            end.sent,
            Some(Close::ProtocolError),
            "a peer-declared folder we never share cannot launder its batches"
        );
        drop((node, peer));
    }
    {
        let node = test_node().await;
        node.trust.pair(remote, "raw-peer").await.expect("pair");
        let sim = crate::net::sim::pair();
        let folders = StubFolders::new();
        folders.share_with(remote, PEER_FOLDER).await;
        folders
            .set_advertise(remote, vec![peer_folder_entry(7, 1, None)])
            .await;
        let session = spawn_acceptor(
            &node,
            sim.acceptor,
            remote,
            folders.clone(),
            StubFiles::new(),
        )
        .await;
        sim.dialer.set_outbound(crate::net::sim::Sabotage {
            delay_ms: Some(1),
            ..crate::net::sim::Sabotage::default()
        });
        let mut peer = RawPeer::open(&sim.dialer).await;
        peer.send_hello(&hello_for(
            "raw-peer",
            fresh_instance().expect("instance id"),
        ))
        .await;
        peer.read_peer_exchange().await;
        peer.send_folders(&Folders {
            folders: vec![peer_folder_entry(7, 1, None)],
            more: false,
            partial: false,
        })
        .await;
        let total = 500usize;
        let send_budget = Duration::from_millis(300);
        for i in 0..total {
            let mut batch = batch_for(PEER_FOLDER, vec![file_info("a.txt", &[(1, 1)])]);
            batch.last_seq = i as u64;
            let started = std::time::Instant::now();
            timeout(send_budget, peer.send_batch(TAG_INDEX_UPDATE, &batch))
                .await
                .expect("batch send is not stalled by the sim pipeline");
            let took = started.elapsed();
            assert!(
                took < Duration::from_millis(250),
                "batch {i} send took {took:?}; a writer parked on a full pipeline must wake as the pipeline drains"
            );
        }
        let payload = postcard::to_allocvec(&Close::Normal).expect("encode close");
        timeout(send_budget, peer.send_unchecked_frame(TAG_CLOSE, &payload))
            .await
            .expect("close send is not stalled by the sim pipeline");
        let end = timeout(WAIT, expect_end(session))
            .await
            .expect("session ends");
        assert_eq!(
            end.received,
            Some(Close::Normal),
            "writer wakes after the pipeline drains: {:?}",
            end.problem
        );
        assert_eq!(
            folders.forwarded().await.len(),
            total,
            "every batch of a saturated pipeline is forwarded"
        );
        drop(node);
    }
    {
        let (node, _peer, _session, link, _folders, _files) = session_pair(remote).await;
        let mut probe = link
            .open_bi()
            .await
            .expect("open ping stream during exchange");
        probe
            .0
            .write_all(&[STREAM_PING, 0x5A])
            .await
            .expect("write ping");
        let mut echoed = [0u8; 1];
        timeout(WAIT, probe.1.read_exact(&mut echoed))
            .await
            .expect("ping echoed while the session is still exchanging")
            .expect("read pong");
        assert_eq!(
            echoed[0], 0x5A,
            "streams are answered from the moment the control stream is open"
        );
        drop(node);
    }
    {
        let a = test_node().await;
        let b = test_node().await;
        let a_id = a.key.id();
        let b_id = b.key.id();
        a.trust.pair(b_id, "crossed-a").await.expect("pair a");
        b.trust.pair(a_id, "crossed-b").await.expect("pair b");
        let sim1 = crate::net::sim::pair();
        let sim2 = crate::net::sim::pair();
        let a1 = spawn_dialer(&a, sim1.dialer, b_id, StubFolders::new(), StubFiles::new()).await;
        let b2 = spawn_dialer(&b, sim2.dialer, a_id, StubFolders::new(), StubFiles::new()).await;
        let b1 = spawn_acceptor(
            &b,
            sim1.acceptor,
            a_id,
            StubFolders::new(),
            StubFiles::new(),
        )
        .await;
        let a2 = spawn_acceptor(
            &a,
            sim2.acceptor,
            b_id,
            StubFolders::new(),
            StubFiles::new(),
        )
        .await;
        let smaller_is_a = a_id.as_bytes() < b_id.as_bytes();
        let (mut retired, kept) = if smaller_is_a {
            let kept = (a1, b1);
            (vec![a2, b2], kept)
        } else {
            let kept = (a2, b2);
            (vec![a1, b1], kept)
        };
        let displaced_done = timeout(WAIT, async {
            while !retired.iter().all(|s| s.handle.is_finished()) {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(
            displaced_done.is_ok(),
            "the displaced connection of a crossed dial ends"
        );
        sleep(Duration::from_millis(200)).await;
        assert!(
            !kept.0.handle.is_finished() && !kept.1.handle.is_finished(),
            "exactly one connection survives a crossed dial"
        );
        let r1 = expect_end(retired.pop().expect("retired session")).await;
        let r2 = expect_end(retired.pop().expect("retired session")).await;
        assert!(
            r1.sent == Some(Close::Duplicate) || r2.sent == Some(Close::Duplicate),
            "the displaced connection of a crossed dial closes with Duplicate: {r1:?} {r2:?}"
        );
        a.close_signal.signal(Close::Shutdown);
        b.close_signal.signal(Close::Shutdown);
        drop((a, b, kept));
    }
}
