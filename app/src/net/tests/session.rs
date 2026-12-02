use super::{
    HELD_HASH, PEER_FOLDER, RawPeer, RunningSession, STREAM_SERVE_BYTES, StubFiles, StubFolders,
    TestNode, UNKNOWN_HASH, UNSHARED_FOLDER, WAIT, batch_for, expect_end, file_info, hello_for,
    pair_on_node, peer_folder_entry, prepared_session, serve_hash, session_pair, spawn_acceptor,
    test_node,
};
use crate::identity::fresh_instance;
use crate::model::{DeviceId, ReplicaRecord};
use crate::net::codec::{TAG_CLOSE, TAG_INDEX, TAG_INDEX_UPDATE, TAG_REPLICAS};
use crate::net::link::Link;
use crate::net::messages::{Close, FolderState, Folders, IndexBatch, Replicas};
use crate::net::session::{PullError, STREAM_GIT, STREAM_PING, pull};
use crate::net::sim::{SimLink, pair};
use crate::store::VerifiedRecord;
use ed25519_dalek::SigningKey;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::time::timeout;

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

/// Table T1: session admission and enforcement, one row per peer behavior.
#[tokio::test]
async fn test_wire_session() {
    let remote = DeviceId::from_bytes([0x55; 32]);

    {
        let node = test_node().await;
        let (mut peer, session, _link, _folders, _files) = open_session(&node, remote).await;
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
        drop(node);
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
        drop(node);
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
        let mut hello = hello_for("raw-peer", fresh_instance());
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
        drop(node);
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
}
