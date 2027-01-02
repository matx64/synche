use super::{
    PEER_FOLDER, RawPeer, RunningSession, StubFiles, StubFolders, TestNode, WAIT, batch_for,
    expect_end, file_info, hello_for, session_pair, spawn_acceptor, test_node,
};
use crate::identity::fresh_instance;
use crate::model::{DeviceId, FileInfo};
use crate::net::codec::{
    CodecError, TAG_CLOSE, TAG_FOLDERS, TAG_GIT_OPEN, TAG_GIT_REPLY, TAG_HELLO, TAG_INDEX,
    TAG_REPO_STATE, encode,
};
use crate::net::messages::{
    Close, ControlMsg, GitOpen, GitReply, GitService, Head, IndexBatch, LinkedWorktree,
    MAX_NAME_HINT_BYTES, ObjectFormat, RepoState, WorktreeInfo, WorktreeMark,
};
use crate::net::sim::{SimLink, pair};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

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
        let healthy_sim = pair();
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
            .handshake(&hello_for(
                "healthy",
                fresh_instance().expect("instance id"),
            ))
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

    git_messages();
}

fn git_messages() {
    let long_path = "a/".repeat(2048) + "a";
    let long_component = "a".repeat(256);
    let state = RepoState {
        folder_id: PEER_FOLDER,
        repo: "nested/repo".to_string(),
        object_format: ObjectFormat::Sha256,
        head: Head::Branch("main".to_string(), "a1".repeat(32)),
        head_stamp: (9, DeviceId::from_bytes([9; 32])),
        worktrees: Vec::new(),
        marks: Vec::new(),
        linked: Vec::new(),
        unlinked: Vec::new(),
        refs: [7; 32],
    };
    let worktree = |path: &str| WorktreeInfo {
        path: path.to_string(),
        head: Head::Unborn("main".to_string()),
    };
    let mark = |path: &str, counter: u64| WorktreeMark {
        path: path.to_string(),
        counter,
        removed: true,
    };
    let linked = |name: &str| LinkedWorktree {
        folder_id: PEER_FOLDER,
        name: name.to_string(),
        head: Head::Unborn("main".to_string()),
    };
    let rows = [
        ("a state decodes", state.clone(), None),
        (
            "a linked worktree decodes",
            RepoState {
                linked: vec![linked("side")],
                unlinked: vec![PEER_FOLDER],
                ..state.clone()
            },
            None,
        ),
        (
            "too many linked worktrees",
            RepoState {
                linked: vec![linked("w"); 257],
                ..state.clone()
            },
            Some("linked worktrees"),
        ),
        (
            "too many unlinked worktrees",
            RepoState {
                unlinked: vec![PEER_FOLDER; 257],
                ..state.clone()
            },
            Some("linked worktrees"),
        ),
        (
            "linked worktree name above the cap",
            RepoState {
                linked: vec![linked(&"n".repeat(MAX_NAME_HINT_BYTES + 1))],
                ..state.clone()
            },
            Some("linked worktree name"),
        ),
        (
            "the folder root decodes",
            RepoState {
                repo: String::new(),
                head: Head::Detached("0f".repeat(32)),
                ..state.clone()
            },
            None,
        ),
        (
            "repo path above the cap",
            RepoState {
                repo: long_path.clone(),
                ..state.clone()
            },
            Some("repo path"),
        ),
        (
            "repo component above the cap",
            RepoState {
                repo: long_component.clone(),
                ..state.clone()
            },
            Some("repo path"),
        ),
        (
            "oid of the other object format",
            RepoState {
                object_format: ObjectFormat::Sha1,
                ..state.clone()
            },
            Some("head oid"),
        ),
        (
            "oid that is not lowercase hex",
            RepoState {
                head: Head::Detached("A1".repeat(32)),
                ..state.clone()
            },
            Some("head oid"),
        ),
        (
            "head stamp counter at the store boundary",
            RepoState {
                head_stamp: (i64::MAX as u64, DeviceId::from_bytes([9; 32])),
                ..state.clone()
            },
            Some("head stamp"),
        ),
        (
            "head stamp counter one below the store boundary",
            RepoState {
                head_stamp: (i64::MAX as u64 - 1, DeviceId::from_bytes([9; 32])),
                ..state.clone()
            },
            None,
        ),
        (
            "branch name above the cap",
            RepoState {
                head: Head::Unborn("b".repeat(4097)),
                ..state.clone()
            },
            Some("head name"),
        ),
        (
            "a branch name with a control character",
            RepoState {
                head: Head::Branch("bad\u{7}name".to_string(), "a1".repeat(32)),
                ..state.clone()
            },
            Some("head name"),
        ),
        (
            "a branch name with a double slash",
            RepoState {
                head: Head::Branch("bad//name".to_string(), "a1".repeat(32)),
                ..state.clone()
            },
            Some("head name"),
        ),
        (
            "a branch component starting with a dot",
            RepoState {
                head: Head::Branch("bad/.hidden".to_string(), "a1".repeat(32)),
                ..state.clone()
            },
            Some("head name"),
        ),
        (
            "a branch component ending in .lock",
            RepoState {
                head: Head::Branch("bad/name.lock".to_string(), "a1".repeat(32)),
                ..state.clone()
            },
            Some("head name"),
        ),
        (
            "a branch name with a trailing slash",
            RepoState {
                head: Head::Branch("bad/name/".to_string(), "a1".repeat(32)),
                ..state.clone()
            },
            Some("head name"),
        ),
        (
            "too many worktrees",
            RepoState {
                worktrees: vec![worktree("w"); 257],
                ..state.clone()
            },
            Some("worktrees"),
        ),
        (
            "worktree path above the cap",
            RepoState {
                worktrees: vec![worktree(&long_component)],
                ..state.clone()
            },
            Some("repo path"),
        ),
        (
            "too many worktree marks",
            RepoState {
                marks: vec![mark("w", 1); 257],
                ..state.clone()
            },
            Some("worktree marks"),
        ),
        (
            "worktree mark counter that cannot grow",
            RepoState {
                marks: vec![mark("w", i64::MAX as u64)],
                ..state.clone()
            },
            Some("worktree mark"),
        ),
        (
            "worktree mark path above the cap",
            RepoState {
                marks: vec![mark(&long_component, 1)],
                ..state.clone()
            },
            Some("repo path"),
        ),
    ];
    for (row, sent, refused) in rows {
        let payload = encode(TAG_REPO_STATE, &sent).expect(row);
        match (ControlMsg::decode(TAG_REPO_STATE, &payload), refused) {
            (Ok(ControlMsg::RepoState(got)), None) => assert_eq!(got, sent, "{row}"),
            (Err(CodecError::FieldCap(field)), Some(want)) => assert_eq!(field, want, "{row}"),
            (got, _) => panic!("{row}: {got:?}"),
        }
    }

    let rows = [
        ("an open decodes", "nested/repo", true),
        ("open path above the cap", long_path.as_str(), false),
        (
            "open component above the cap",
            long_component.as_str(),
            false,
        ),
    ];
    for (row, repo, accepted) in rows {
        let sent = GitOpen {
            folder_id: PEER_FOLDER,
            repo: repo.to_string(),
            service: GitService::UploadPack,
        };
        let payload = encode(TAG_GIT_OPEN, &sent).expect(row);
        match GitOpen::decode(&payload) {
            Ok(got) => assert!(accepted && got == sent, "{row}"),
            Err(CodecError::FieldCap("repo path")) => assert!(!accepted, "{row}"),
            Err(e) => panic!("{row}: {e}"),
        }
    }

    let replies = [
        GitReply::Accepted,
        GitReply::NotARepo,
        GitReply::Unshared,
        GitReply::Busy,
    ];
    for (byte, reply) in (0u8..).zip(replies) {
        assert_eq!(
            encode(TAG_GIT_REPLY, &reply).expect("reply"),
            [byte],
            "{reply:?} keeps its wire value"
        );
    }
}
