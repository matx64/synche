use crate::identity::trust::classify_addr;
use crate::identity::{
    Admission, TailscaleNode, TailscaleWhois, TrustError, Vouch, fresh_instance, now_unix_ms,
};
use crate::model::{DeviceId, FolderId};
use crate::net::messages::{Close, FolderState};
use crate::net::tests::{
    RawPeer, StubFiles, StubFolders, TestNode, WAIT, expect_end, hello_for, spawn_acceptor,
    spawn_dialer, test_node, test_node_with_parts, test_node_with_ping_window,
};
use crate::store::FolderRow;
use crate::store::Store;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::{sleep, timeout};

const FOLDER: FolderId = 0xB000_0000_0000_0000_0000_0000_0000_0001;
const UNKNOWN_FOLDER: FolderId = 0xB000_0000_0000_0000_0000_0000_0000_0002;

struct FixedWhois {
    local: Option<TailscaleNode>,
    remote: TailscaleNode,
}

#[async_trait::async_trait]
impl TailscaleWhois for FixedWhois {
    async fn local_node(&self) -> Option<TailscaleNode> {
        self.local.clone()
    }

    async fn whois(&self, _addr: SocketAddr) -> Option<TailscaleNode> {
        Some(self.remote.clone())
    }
}

fn tailnet_addr(last: u8) -> SocketAddr {
    SocketAddr::from(([100, 64, 0, last], 40000))
}

fn lan_addr(last: u8) -> SocketAddr {
    SocketAddr::from(([192, 168, 1, last], 40000))
}

async fn folder_row(store: &Store, folder: FolderId) {
    store
        .upsert_folder(&FolderRow {
            folder_id: folder,
            name: "docs".to_string(),
            adoption_id: 5,
            index_id: 0,
            max_seq: 0,
            generation: 0,
            root_dev: 0,
            restore_pending: false,
            rejections_overflow: false,
            state: "active".to_string(),
        })
        .await
        .expect("folder row");
}

async fn paired_nodes() -> (TestNode, TestNode) {
    let a = test_node().await;
    let b = test_node().await;
    a.trust.pair(b.key.id(), "peer-b").await.expect("pair a->b");
    b.trust.pair(a.key.id(), "peer-a").await.expect("pair b->a");
    (a, b)
}

async fn ordered_paired_nodes() -> (TestNode, TestNode) {
    loop {
        let (a, b) = paired_nodes().await;
        if a.key.id().as_bytes() < b.key.id().as_bytes() {
            return (a, b);
        }
    }
}

/// Table T2: device admission, pairing, and duplicate session handling.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_admission_and_pairing() {
    {
        let whois = Arc::new(FixedWhois {
            local: Some(TailscaleNode {
                user_id: 7,
                tags: Vec::new(),
            }),
            remote: TailscaleNode {
                user_id: 7,
                tags: Vec::new(),
            },
        });
        let node = test_node_with_parts(Duration::from_secs(5), whois).await;
        node.trust.set_auto_approve(true);
        let remote = DeviceId::from_bytes([0xC1; 32]);
        let admission = node
            .trust
            .admit(
                &remote,
                "phone",
                &classify_addr(tailnet_addr(1)),
                now_unix_ms(),
            )
            .await;
        assert_eq!(admission, Admission::Trusted, "same user, untagged, direct");
        assert!(node.trust.is_trusted(&remote));
        assert!(node.trust.pending_requests().await.is_empty());
    }

    {
        let whois = Arc::new(FixedWhois {
            local: Some(TailscaleNode {
                user_id: 7,
                tags: Vec::new(),
            }),
            remote: TailscaleNode {
                user_id: 9,
                tags: Vec::new(),
            },
        });
        let node = test_node_with_parts(Duration::from_secs(5), whois).await;
        node.trust.set_auto_approve(true);
        let remote = DeviceId::from_bytes([0xC2; 32]);
        let admission = node
            .trust
            .admit(
                &remote,
                "other-user",
                &classify_addr(tailnet_addr(2)),
                now_unix_ms(),
            )
            .await;
        assert_eq!(admission, Admission::PairingPending, "different user");
        assert!(!node.trust.is_trusted(&remote));
        let requests = node.trust.pending_requests().await;
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].key, remote);
    }

    {
        let whois = Arc::new(FixedWhois {
            local: Some(TailscaleNode {
                user_id: 7,
                tags: Vec::new(),
            }),
            remote: TailscaleNode {
                user_id: 7,
                tags: vec!["tagged".to_string()],
            },
        });
        let node = test_node_with_parts(Duration::from_secs(5), whois).await;
        node.trust.set_auto_approve(true);
        let remote = DeviceId::from_bytes([0xC3; 32]);
        let admission = node
            .trust
            .admit(
                &remote,
                "tagged",
                &classify_addr(tailnet_addr(3)),
                now_unix_ms(),
            )
            .await;
        assert_eq!(admission, Admission::PairingPending, "tagged node");
        assert!(!node.trust.is_trusted(&remote));
    }

    {
        let whois = Arc::new(FixedWhois {
            local: Some(TailscaleNode {
                user_id: 7,
                tags: vec!["tag:local".to_string()],
            }),
            remote: TailscaleNode {
                user_id: 7,
                tags: Vec::new(),
            },
        });
        let node = test_node_with_parts(Duration::from_secs(5), whois).await;
        node.trust.set_auto_approve(true);
        let remote = DeviceId::from_bytes([0xC8; 32]);
        let admission = node
            .trust
            .admit(
                &remote,
                "same-user-but-local-tagged",
                &classify_addr(tailnet_addr(8)),
                now_unix_ms(),
            )
            .await;
        assert_eq!(
            admission,
            Admission::PairingPending,
            "tagged local node refuses auto-approve"
        );
        assert!(!node.trust.is_trusted(&remote));
    }

    {
        let whois = Arc::new(FixedWhois {
            local: Some(TailscaleNode {
                user_id: 7,
                tags: Vec::new(),
            }),
            remote: TailscaleNode {
                user_id: 7,
                tags: Vec::new(),
            },
        });
        let node = test_node_with_parts(Duration::from_secs(5), whois).await;
        node.trust.set_auto_approve(true);
        let remote = DeviceId::from_bytes([0xC4; 32]);
        let admission = node
            .trust
            .admit(&remote, "lan", &classify_addr(lan_addr(4)), now_unix_ms())
            .await;
        assert_eq!(admission, Admission::PairingPending, "non-tailnet path");
        assert!(!node.trust.is_trusted(&remote));
    }

    {
        let node = test_node().await;
        let remote = DeviceId::from_bytes([0xD1; 32]);
        let folders = StubFolders::new();
        let files = StubFiles::new();
        let sim = crate::net::sim::pair();
        let session = spawn_acceptor(&node, sim.acceptor, remote, folders, files).await;
        let mut peer = RawPeer::open(&sim.dialer).await;
        peer.send_hello(&hello_for("phone", fresh_instance().expect("instance id")))
            .await;
        assert_eq!(
            peer.read_to_close().await,
            Some(Close::PairingPending),
            "unpaired key connects"
        );
        let end = expect_end(session).await;
        assert_eq!(end.sent, Some(Close::PairingPending));
        let requests = node.trust.pending_requests().await;
        assert_eq!(requests.len(), 1, "pairing request is recorded");
        assert_eq!(requests[0].key, remote);
        assert_eq!(requests[0].name, "phone");
    }

    {
        let node = test_node().await;
        let remote = DeviceId::from_bytes([0xD2; 32]);
        node.trust.pair(remote, "ex-device").await.expect("pair");
        node.trust.revoke(&remote).await.expect("revoke");
        let folders = StubFolders::new();
        let files = StubFiles::new();
        let sim = crate::net::sim::pair();
        let session = spawn_acceptor(&node, sim.acceptor, remote, folders, files).await;
        let mut peer = RawPeer::open(&sim.dialer).await;
        peer.send_hello(&hello_for(
            "ex-device",
            fresh_instance().expect("instance id"),
        ))
        .await;
        assert_eq!(
            peer.read_to_close().await,
            Some(Close::NotTrusted),
            "revoked key connects"
        );
        let end = expect_end(session).await;
        assert_eq!(end.sent, Some(Close::NotTrusted));
        assert!(
            node.trust.pending_requests().await.is_empty(),
            "a revoked key records no pairing request"
        );
    }

    {
        let (a, b) = paired_nodes().await;
        let a_id = a.key.id();
        let b_id = b.key.id();
        folder_row(&b.store, FOLDER).await;
        let vouch_target = DeviceId::from_bytes([0xE1; 32]);
        let offer = FolderState {
            folder_id: FOLDER,
            shared: true,
            name_hint: "docs".to_string(),
            index_id: 1,
            max_seq: 0,
            progress: None,
            vouches: vec![Vouch {
                device: vouch_target,
                revoked: false,
            }],
            epoch: 1,
            restart: false,
            paused: false,
            worktree: false,
        };
        let mut unknown_offer = offer.clone();
        unknown_offer.folder_id = UNKNOWN_FOLDER;
        let a_folders = StubFolders::new();
        a_folders
            .set_advertise(b_id, vec![offer, unknown_offer])
            .await;
        let b_folders = StubFolders::new();
        b_folders.share_with(a_id, FOLDER).await;
        let sim = crate::net::sim::pair();
        let a_session = spawn_dialer(&a, sim.dialer, b_id, a_folders, StubFiles::new()).await;
        let b_session = spawn_acceptor(&b, sim.acceptor, a_id, b_folders, StubFiles::new()).await;
        sleep(Duration::from_millis(150)).await;
        assert!(
            !a_session.handle.is_finished() && !b_session.handle.is_finished(),
            "sessions stay established on both ends"
        );
        let known = b.store.vouches_for(FOLDER).await.expect("vouches");
        assert_eq!(
            known,
            vec![Vouch {
                device: vouch_target,
                revoked: false,
            }],
            "folder offer with a folder row stores the vouch"
        );
        let unknown = b.store.vouches_for(UNKNOWN_FOLDER).await.expect("vouches");
        assert!(
            unknown.is_empty(),
            "folder offer without a folder row is skipped"
        );
        a.close_signal.signal(Close::Shutdown);
        b.close_signal.signal(Close::Shutdown);
        expect_end(a_session).await;
        expect_end(b_session).await;
    }

    {
        let a = test_node().await;
        let b = test_node().await;
        let a_id = a.key.id();
        let b_id = b.key.id();
        a.trust.pair(b_id, "peer-b").await.expect("pair a->b");
        let a_folders = StubFolders::new();
        let b_folders = StubFolders::new();
        let sim = crate::net::sim::pair();
        let a_session = spawn_dialer(&a, sim.dialer, b_id, a_folders, StubFiles::new()).await;
        let b_session = spawn_acceptor(&b, sim.acceptor, a_id, b_folders, StubFiles::new()).await;
        let a_end = expect_end(a_session).await;
        let b_end = expect_end(b_session).await;
        assert_eq!(
            a_end.received,
            Some(Close::PairingPending),
            "pairing accepted on one side only: no session"
        );
        assert_eq!(b_end.sent, Some(Close::PairingPending));
        let requests = b.trust.pending_requests().await;
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].key, a_id);
    }

    {
        let (a, b) = ordered_paired_nodes().await;
        let a_id = a.key.id();
        let b_id = b.key.id();
        let sim1 = crate::net::sim::pair();
        let sim2 = crate::net::sim::pair();
        let a1 = spawn_dialer(&a, sim1.dialer, b_id, StubFolders::new(), StubFiles::new()).await;
        let b1 = spawn_acceptor(
            &b,
            sim1.acceptor,
            a_id,
            StubFolders::new(),
            StubFiles::new(),
        )
        .await;
        let b2 = spawn_dialer(&b, sim2.dialer, a_id, StubFolders::new(), StubFiles::new()).await;
        let a2 = spawn_acceptor(
            &a,
            sim2.acceptor,
            b_id,
            StubFolders::new(),
            StubFiles::new(),
        )
        .await;
        let a_smaller = a.key.id().as_bytes() < b.key.id().as_bytes();
        let (kept, displaced) = if a_smaller {
            ((&a1, &b1), (&a2, &b2))
        } else {
            ((&a2, &b2), (&a1, &b1))
        };
        let displaced_done = timeout(WAIT, async {
            while !(displaced.0.handle.is_finished() && displaced.1.handle.is_finished()) {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(
            displaced_done.is_ok(),
            "the displaced connection of a simultaneous dial ends"
        );
        sleep(Duration::from_millis(200)).await;
        assert!(
            !kept.0.handle.is_finished() && !kept.1.handle.is_finished(),
            "exactly one connection survives a simultaneous dial"
        );
        let a2_end = timeout(WAIT, a2.handle)
            .await
            .expect("a2 end")
            .expect("a2 ok");
        let b2_end = timeout(WAIT, b2.handle)
            .await
            .expect("b2 end")
            .expect("b2 ok");
        assert!(
            a2_end.sent == Some(Close::Duplicate) || b2_end.sent == Some(Close::Duplicate),
            "simultaneous dial: a displaced side closes with Duplicate (a={a2_end:?}, b={b2_end:?})"
        );
        sleep(Duration::from_millis(50)).await;
        assert!(
            !a1.handle.is_finished() && !b1.handle.is_finished(),
            "the A-dialed connection survives"
        );
        a.close_signal.signal(Close::Shutdown);
        b.close_signal.signal(Close::Shutdown);
        expect_end(a1).await;
        expect_end(b1).await;
    }

    {
        let node = test_node().await;
        let remote = DeviceId::from_bytes([0xF0; 32]);
        node.trust.pair(remote, "twice").await.expect("pair");
        let sim1 = crate::net::sim::pair();
        let sim2 = crate::net::sim::pair();
        let s1 = spawn_acceptor(
            &node,
            sim1.acceptor,
            remote,
            StubFolders::new(),
            StubFiles::new(),
        )
        .await;
        let mut p1 = RawPeer::open(&sim1.dialer).await;
        let instance = fresh_instance().expect("instance id");
        p1.handshake(&hello_for("twice", instance)).await;
        let _pongs = crate::net::tests::serve_probe_pongs(sim1.dialer);
        let s2 = spawn_acceptor(
            &node,
            sim2.acceptor,
            remote,
            StubFolders::new(),
            StubFiles::new(),
        )
        .await;
        let mut p2 = RawPeer::open(&sim2.dialer).await;
        p2.handshake(&hello_for("twice", instance)).await;
        let end2 = expect_end(s2).await;
        assert_eq!(
            end2.sent,
            Some(Close::Duplicate),
            "second session from the same process is refused"
        );
        node.close_signal.signal(Close::Shutdown);
        expect_end(s1).await;
    }

    {
        let node = test_node_with_ping_window(Duration::from_millis(100)).await;
        let remote = DeviceId::from_bytes([0xF1; 32]);
        node.trust.pair(remote, "dup").await.expect("pair");
        let sim1 = crate::net::sim::pair();
        let sim2 = crate::net::sim::pair();
        let s1 = spawn_acceptor(
            &node,
            sim1.acceptor,
            remote,
            StubFolders::new(),
            StubFiles::new(),
        )
        .await;
        let mut p1 = RawPeer::open(&sim1.dialer).await;
        p1.handshake(&hello_for("dup", [1u8; 16])).await;
        let _pongs = crate::net::tests::serve_probe_pongs(sim1.dialer);
        let s2 = spawn_acceptor(
            &node,
            sim2.acceptor,
            remote,
            StubFolders::new(),
            StubFiles::new(),
        )
        .await;
        let mut p2 = RawPeer::open(&sim2.dialer).await;
        p2.handshake(&hello_for("dup", [2u8; 16])).await;
        let end1 = expect_end(s1).await;
        let end2 = expect_end(s2).await;
        assert_eq!(
            end1.sent,
            Some(Close::DuplicateIdentity),
            "the live older process is ejected"
        );
        assert_eq!(
            end2.sent,
            Some(Close::DuplicateIdentity),
            "the second live process loses"
        );
        assert_eq!(
            node.sessions.error(&remote).as_deref(),
            Some(crate::net::session::DUPLICATED_IDENTITY_ERROR),
        );
    }

    {
        let node = test_node_with_ping_window(Duration::from_millis(100)).await;
        let remote = DeviceId::from_bytes([0xF2; 32]);
        node.trust.pair(remote, "app").await.expect("pair");
        let sim1 = crate::net::sim::pair();
        let s1 = spawn_acceptor(
            &node,
            sim1.acceptor,
            remote,
            StubFolders::new(),
            StubFiles::new(),
        )
        .await;
        let mut p1 = RawPeer::open(&sim1.dialer).await;
        p1.handshake(&hello_for("app", [1u8; 16])).await;
        drop(p1);
        drop(sim1.dialer);
        let end1 = expect_end(s1).await;
        assert!(
            end1.problem.is_some() || end1.sent == Some(Close::DuplicateIdentity),
            "dead process frees the session (end1={end1:?})"
        );
        let sim2 = crate::net::sim::pair();
        let s2 = spawn_acceptor(
            &node,
            sim2.acceptor,
            remote,
            StubFolders::new(),
            StubFiles::new(),
        )
        .await;
        let mut p2 = RawPeer::open(&sim2.dialer).await;
        p2.handshake(&hello_for("app", [2u8; 16])).await;
        sleep(Duration::from_millis(50)).await;
        assert!(
            !s2.handle.is_finished(),
            "reconnect replaces the dead session"
        );
        assert!(node.sessions.error(&remote).is_none());
        node.close_signal.signal(Close::Shutdown);
        expect_end(s2).await;
    }

    {
        let node = test_node_with_ping_window(Duration::from_millis(100)).await;
        let remote = DeviceId::from_bytes([0xF5; 32]);
        node.trust.pair(remote, "gone").await.expect("pair");
        let sim1 = crate::net::sim::pair();
        let s1 = spawn_acceptor(
            &node,
            sim1.acceptor,
            remote,
            StubFolders::new(),
            StubFiles::new(),
        )
        .await;
        let mut p1 = RawPeer::open(&sim1.dialer).await;
        p1.handshake(&hello_for("gone", [1u8; 16])).await;
        sim1.dialer.partition();
        let sim2 = crate::net::sim::pair();
        let s2 = spawn_acceptor(
            &node,
            sim2.acceptor,
            remote,
            StubFolders::new(),
            StubFiles::new(),
        )
        .await;
        let mut p2 = RawPeer::open(&sim2.dialer).await;
        p2.handshake(&hello_for("gone", [2u8; 16])).await;
        sleep(Duration::from_millis(50)).await;
        assert!(
            !s2.handle.is_finished(),
            "an unreachable peer's claim is replaced without ejecting the newcomer"
        );
        assert!(node.sessions.error(&remote).is_none());
        node.close_signal.signal(Close::Shutdown);
        expect_end(s1).await;
        expect_end(s2).await;
    }

    {
        let node = test_node().await;
        let remote = DeviceId::from_bytes([0xF6; 32]);
        node.trust.pair(remote, "first").await.expect("pair");
        node.trust.revoke(&remote).await.expect("revoke");
        let revoked = node
            .trust
            .admit(&remote, "again", &classify_addr(lan_addr(6)), now_unix_ms())
            .await;
        assert_eq!(revoked, Admission::NotTrusted, "revoked key is refused");
        node.trust.pair(remote, "again").await.expect("re-pair");
        let repaired = node
            .trust
            .admit(&remote, "again", &classify_addr(lan_addr(6)), now_unix_ms())
            .await;
        assert_eq!(
            repaired,
            Admission::Trusted,
            "pairing clears the revoked entry so the key can re-join"
        );
    }

    {
        let node = test_node().await;
        let remote = DeviceId::from_bytes([0xF7; 32]);
        folder_row(&node.store, FOLDER).await;
        node.store
            .set_vouches(
                FOLDER,
                &[Vouch {
                    device: remote,
                    revoked: true,
                }],
            )
            .await
            .expect("sticky vouch");
        let admission = node
            .trust
            .admit(
                &remote,
                "sticky",
                &classify_addr(lan_addr(7)),
                now_unix_ms(),
            )
            .await;
        assert_eq!(
            admission,
            Admission::NotTrusted,
            "a revoked vouch on any folder blocks admission before pairing"
        );
        assert!(node.trust.pending_requests().await.is_empty());
    }

    {
        let node = test_node().await;
        let remote = DeviceId::from_bytes([0xF3; 32]);
        let admission = node
            .trust
            .admit(
                &remote,
                "requester",
                &classify_addr(lan_addr(5)),
                now_unix_ms(),
            )
            .await;
        assert_eq!(admission, Admission::PairingPending);
        let accepted = node.trust.accept(&remote).await;
        assert!(accepted.is_ok());
        assert!(node.trust.is_trusted(&remote));
        let missing = node.trust.accept(&DeviceId::from_bytes([0xF4; 32])).await;
        assert!(
            matches!(missing, Err(TrustError::NoRequest(_))),
            "accept without a pending request fails"
        );
    }

    {
        let node = test_node_with_ping_window(Duration::from_millis(100)).await;
        let remote = DeviceId::from_bytes([0xF8; 32]);
        node.trust.pair(remote, "revoked-mid").await.expect("pair");
        let sim1 = crate::net::sim::pair();
        let s1 = spawn_acceptor(
            &node,
            sim1.acceptor,
            remote,
            StubFolders::new(),
            StubFiles::new(),
        )
        .await;
        let mut p1 = RawPeer::open(&sim1.dialer).await;
        p1.handshake(&hello_for(
            "revoked-mid",
            fresh_instance().expect("instance id"),
        ))
        .await;
        node.sessions.note_revoked(&remote);
        let end1 = expect_end(s1).await;
        assert_eq!(
            end1.sent,
            Some(Close::NotTrusted),
            "revoking a device closes its live session"
        );
        let sim2 = crate::net::sim::pair();
        let s2 = spawn_acceptor(
            &node,
            sim2.acceptor,
            remote,
            StubFolders::new(),
            StubFiles::new(),
        )
        .await;
        let mut p2 = RawPeer::open(&sim2.dialer).await;
        p2.send_hello(&hello_for(
            "revoked-mid",
            fresh_instance().expect("instance id"),
        ))
        .await;
        assert_eq!(
            p2.read_to_close().await,
            Some(Close::NotTrusted),
            "a claim for a noted-revoked key is refused even after admission"
        );
        expect_end(s2).await;
        drop((node, p1));
    }

    {
        let node = test_node_with_ping_window(Duration::from_millis(100)).await;
        let remote = DeviceId::from_bytes([0xF9; 32]);
        node.trust
            .pair(remote, "revoked-early")
            .await
            .expect("pair");
        let sim = crate::net::sim::pair();
        let session = spawn_acceptor(
            &node,
            sim.acceptor,
            remote,
            StubFolders::new(),
            StubFiles::new(),
        )
        .await;
        let mut peer = RawPeer::open(&sim.dialer).await;
        peer.send_hello(&hello_for(
            "revoked-early",
            fresh_instance().expect("instance id"),
        ))
        .await;
        peer.read_peer_exchange().await;
        node.sessions.note_revoked(&remote);
        let end = expect_end(session).await;
        assert_eq!(
            end.sent,
            Some(Close::NotTrusted),
            "a revoked peer that never sends Folders is still ejected"
        );
        drop((node, peer));
    }
}
