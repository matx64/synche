use super::dialer::is_wrong_key;
use super::tailscale::{
    Notification, TailnetView, WhoisNode, parse_notification, parse_status, parse_whois,
    probe_candidates, whois_node,
};
use crate::identity::{DeviceKey, TailscaleNode};
use crate::net::endpoint::{EndpointOptions, NetEndpoint};
use std::time::Duration;
use tokio::time::timeout;

async fn serve_incoming(ep: std::sync::Arc<NetEndpoint>) {
    while let Some(handshake) = ep.next_connection().await {
        drop(handshake);
    }
}

const STATUS: &str = r#"{
  "Version": "1.82.0-t0123456789",
  "BackendState": "Running",
  "Self": {
    "ID": "nSELF1CNTRL", "NodeID": 101, "PublicKey": "nodekey:1111",
    "HostName": "laptop", "DNSName": "laptop.tail1234.ts.net.", "OS": "linux",
    "UserID": 1001, "TailscaleIPs": ["100.101.102.103", "fd7a:115c:a1e0::1"],
    "Online": true, "InNetworkMap": true
  },
  "Peer": {
    "nodekey:2222": {
      "ID": "nPHONE1CNTRL", "NodeID": 102, "HostName": "phone", "OS": "android",
      "UserID": 1001, "TailscaleIPs": ["100.64.0.2"], "Online": true, "Active": true,
      "Addrs": null, "Relay": "fra"
    },
    "nodekey:3333": {
      "ID": "nTABLET1CNTRL", "NodeID": 103, "HostName": "tablet", "OS": "iOS",
      "UserID": 1001, "TailscaleIPs": ["100.64.0.3", "fd7a:115c:a1e0::3"], "Online": false,
      "LastSeen": "2026-11-30T10:00:00Z"
    },
    "nodekey:4444": {
      "ID": "nFRIEND1CNTRL", "NodeID": 104, "HostName": "friend-pc", "OS": "windows",
      "UserID": 2002, "TailscaleIPs": ["100.64.0.4"], "Online": true, "ShareeNode": true
    },
    "nodekey:5555": {
      "ID": "nSERVER1CNTRL", "NodeID": 105, "HostName": "server", "OS": "linux",
      "UserID": 2147455555, "TailscaleIPs": ["100.64.0.5"], "Online": true,
      "Tags": ["tag:server"]
    },
    "nodekey:6666": {
      "ID": "nOTHER1CNTRL", "NodeID": 106, "HostName": "other-user-pc", "OS": "macOS",
      "UserID": 3003, "TailscaleIPs": ["100.64.0.6"], "Online": true
    },
    "nodekey:7777": {
      "ID": "nSHAREE1CNTRL", "NodeID": 107, "HostName": "shared-to-me", "OS": "linux",
      "UserID": 1001, "TailscaleIPs": ["100.64.0.7"], "Online": true, "ShareeNode": true
    },
    "nodekey:8888": {
      "ID": "nTAGGED1CNTRL", "NodeID": 108, "HostName": "own-tagged", "OS": "linux",
      "UserID": 1001, "TailscaleIPs": ["100.64.0.8"], "Online": true,
      "Tags": ["tag:mine"]
    }
  },
  "User": {
    "1001": {"ID": 1001, "LoginName": "alice@example.com", "DisplayName": "Alice Example", "ProfilePicURL": "https://example.com/alice.png"},
    "2002": {"ID": 2002, "LoginName": "bob@example.org", "DisplayName": "Bob Friend", "ProfilePicURL": ""}
  }
}"#;

const WHOIS: &str = r#"{
  "Node": {
    "ID": 102, "StableID": "nPHONE1CNTRL", "Name": "phone.tail1234.ts.net.",
    "User": 0, "Sharer": 0, "Addresses": ["100.64.0.2/32"], "Tags": null, "Online": true
  },
  "UserProfile": {
    "ID": 1001, "LoginName": "alice@example.com", "DisplayName": "Alice Example",
    "ProfilePicURL": "https://example.com/alice.png"
  },
  "CapMap": {}
}"#;

const WHOIS_TAGGED: &str = r#"{
  "Node": {
    "ID": 108, "StableID": "nTAGGED1CNTRL", "Name": "own-tagged.tail1234.ts.net.",
    "User": 1001, "Sharer": 0, "Addresses": ["100.64.0.8/32"], "Tags": ["tag:mine"], "Online": true
  },
  "UserProfile": {
    "ID": 1001, "LoginName": "alice@example.com", "DisplayName": "Alice Example",
    "ProfilePicURL": "https://example.com/alice.png"
  },
  "CapMap": {}
}"#;

const WHOIS_SHAREE: &str = r#"{
  "Node": {
    "ID": 107, "StableID": "nSHAREE1CNTRL", "Name": "shared-to-me.tail1234.ts.net.",
    "User": 1001, "Sharer": 2002, "Addresses": ["100.64.0.7/32"], "Tags": null, "Online": true
  },
  "UserProfile": {
    "ID": 1001, "LoginName": "alice@example.com", "DisplayName": "Alice Example",
    "ProfilePicURL": "https://example.com/alice.png"
  },
  "CapMap": {}
}"#;

const PII: [&str; 5] = [
    "alice@example.com",
    "Alice Example",
    "alice.png",
    "bob@example.org",
    "Bob Friend",
];

struct Row {
    name: &'static str,
    line: &'static str,
    check: fn(&Notification) -> bool,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tailscale_localapi_parsers() {
    let snapshot = parse_status(STATUS.as_bytes()).unwrap();
    assert!(snapshot.running);
    let local = snapshot.local.clone().unwrap();
    assert_eq!(local.user_id, 1001);
    assert_eq!(local.ips.len(), 2);
    assert_eq!(snapshot.peers.len(), 7, "status: every peer is listed");
    let phone = snapshot
        .peers
        .iter()
        .find(|n| n.stable_id == "nPHONE1CNTRL")
        .unwrap();
    assert_eq!(
        (
            phone.node_id,
            phone.user_id,
            phone.online,
            phone.ips.len(),
            phone.sharee,
            phone.tags.is_empty()
        ),
        (102, 1001, Some(true), 1, false, true),
        "status: ids, user, online flag, ips, sharer and tags"
    );
    let server = snapshot
        .peers
        .iter()
        .find(|n| n.stable_id == "nSERVER1CNTRL")
        .unwrap();
    assert_eq!(server.tags, vec!["tag:server"], "status: tags");
    let friend = snapshot
        .peers
        .iter()
        .find(|n| n.stable_id == "nFRIEND1CNTRL")
        .unwrap();
    assert!(friend.sharee, "status: shared-in node is flagged");
    let sharee = snapshot
        .peers
        .iter()
        .find(|n| n.stable_id == "nSHAREE1CNTRL")
        .unwrap();
    assert!(
        sharee.sharee && sharee.user_id == 1001,
        "status: a sharee node can carry the local UserID"
    );
    let tablet = snapshot
        .peers
        .iter()
        .find(|n| n.stable_id == "nTABLET1CNTRL")
        .unwrap();
    assert_eq!(tablet.online, Some(false));

    let rows = [
        Row {
            name: "peer patch carries online and last-seen",
            line: r#"{"PeerChangedPatch":[{"NodeID":103,"Online":true},{"NodeID":102,"Online":false,"LastSeen":"2026-12-01T08:30:00Z"}]}"#,
            check: |n| {
                n.patches.len() == 2
                    && n.patches[0].node_id == 103
                    && n.patches[0].online == Some(true)
                    && n.patches[1].online == Some(false)
                    && n.patches[1].last_seen.as_deref() == Some("2026-12-01T08:30:00Z")
                    && !n.suspended
            },
        },
        Row {
            name: "suspended asks for a resubscribe",
            line: r#"{"Version":"1.82.0","Suspended":true}"#,
            check: |n| n.suspended,
        },
        Row {
            name: "backend state rides on the bus",
            line: r#"{"Version":"1.82.0","State":4}"#,
            check: |n| n.state == Some(4),
        },
        Row {
            name: "running state notification",
            line: r#"{"Version":"1.82.0","State":6}"#,
            check: |n| n.state == Some(6),
        },
        Row {
            name: "peers changed use the node shape",
            line: r#"{"PeersChanged":[{"ID":109,"StableID":"nNEW1CNTRL","User":1001,"Addresses":["100.64.0.9/32","fd7a:115c:a1e0::9/128"],"Tags":null,"Online":true,"Name":"new.tail1234.ts.net."},{"ID":103,"StableID":"nTABLET1CNTRL","User":1001,"Addresses":["100.64.0.3/32"],"Tags":null,"Online":null,"Name":"tablet.tail1234.ts.net."}],"PeersRemoved":[104]}"#,
            check: |n| {
                n.changed.len() == 2
                    && n.changed[0].stable_id == "nNEW1CNTRL"
                    && n.changed[0].ips.len() == 2
                    && n.changed[0].online == Some(true)
                    && n.changed[1].stable_id == "nTABLET1CNTRL"
                    && n.changed[1].online.is_none()
                    && n.removed == vec![104]
            },
        },
        Row {
            name: "initial status with profiles",
            line: r#"{"InitialStatus":{"BackendState":"Running","Self":{"ID":"nSELF1CNTRL","NodeID":101,"UserID":1001,"TailscaleIPs":["100.101.102.103"],"Online":true},"Peer":null,"User":{"1001":{"ID":1001,"LoginName":"alice@example.com","DisplayName":"Alice Example","ProfilePicURL":"https://example.com/alice.png"}}},"UserProfiles":{"1001":{"ID":1001,"LoginName":"alice@example.com","DisplayName":"Alice Example","ProfilePicURL":"https://example.com/alice.png"}}}"#,
            check: |n| {
                n.snapshot
                    .as_ref()
                    .is_some_and(|s| s.running && s.peers.is_empty())
            },
        },
    ];
    let mut dump = format!("{snapshot:?}");
    for row in &rows {
        let parsed = parse_notification(row.line.as_bytes()).unwrap();
        assert!((row.check)(&parsed), "{}", row.name);
        dump.push_str(&format!("{parsed:?}"));
    }
    for pii in PII {
        assert!(!dump.contains(pii), "{pii} must not survive parsing");
    }

    let whois = whois_node(WHOIS.as_bytes());
    assert_eq!(
        whois,
        Some(TailscaleNode {
            user_id: 1001,
            tags: Vec::new(),
        }),
        "whois: node user falls back to the profile id, zero sharer is not a sharee"
    );
    assert_eq!(
        parse_whois(WHOIS.as_bytes()).unwrap().unwrap(),
        WhoisNode {
            stable_id: "nPHONE1CNTRL".to_string(),
            user_id: 1001,
            sharee: false,
            tags: Vec::new(),
        },
        "whois parse keeps the node shape"
    );
    dump.push_str(&format!("{whois:?}"));
    let tagged = whois_node(WHOIS_TAGGED.as_bytes());
    assert_eq!(
        tagged,
        Some(TailscaleNode {
            user_id: 1001,
            tags: vec!["tag:mine".to_string()],
        }),
        "whois: tags survive parsing so the auto-approve gate can reject them"
    );
    dump.push_str(&format!("{tagged:?}"));
    let sharee = whois_node(WHOIS_SHAREE.as_bytes());
    assert_eq!(
        sharee, None,
        "whois: a non-zero sharer distinct from the owner marks a sharee node"
    );
    dump.push_str(&format!("{sharee:?}"));
    for pii in PII {
        assert!(!dump.contains(pii), "{pii} must not survive parsing");
    }
    assert!(parse_whois(b"{}").unwrap().is_none());
    assert!(parse_whois(b"not json").is_err());

    let err = parse_notification(br#"{"Suspended":"alice@example.com"}"#).unwrap_err();
    assert!(
        !err.to_string().contains("alice"),
        "parse errors never echo payload text"
    );
    assert!(parse_notification(b"not json").is_err());

    let mut view = TailnetView::default();
    view.replace(snapshot);
    let ids = |view: &TailnetView| -> Vec<String> {
        view.probe_candidates()
            .iter()
            .map(|n| n.stable_id.clone())
            .collect()
    };
    assert_eq!(
        ids(&view),
        vec!["nPHONE1CNTRL"],
        "probe: only online, untagged, same-user, non-shared nodes"
    );
    let online = view.apply(parse_notification(rows[0].line.as_bytes()).unwrap());
    assert_eq!(
        online,
        vec!["nTABLET1CNTRL"],
        "patch reports the node that came online"
    );
    assert_eq!(
        ids(&view),
        vec!["nTABLET1CNTRL"],
        "patch applied to the node by NodeID"
    );

    let online = view.apply(parse_notification(rows[4].line.as_bytes()).unwrap());
    assert_eq!(
        online,
        vec!["nNEW1CNTRL"],
        "peers changed reports the node that came online"
    );
    assert_eq!(
        ids(&view),
        vec!["nNEW1CNTRL", "nTABLET1CNTRL"],
        "probe follows the changed peer set"
    );
    assert!(
        view.node("nFRIEND1CNTRL").is_none(),
        "peers removed drops the node from the view"
    );
    assert_eq!(
        view.node("nTABLET1CNTRL").unwrap().online,
        Some(true),
        "an Online:null full-node update keeps the previous online value"
    );

    let tagged_local = {
        let mut local = view.local().unwrap().clone();
        local.tags = vec!["tag:ci".to_string()];
        local
    };
    let peers: Vec<_> = view.probe_candidates().into_iter().cloned().collect();
    assert!(
        probe_candidates(Some(&tagged_local), peers.iter()).is_empty(),
        "a tagged local node probes nothing"
    );
    assert!(probe_candidates(None, peers.iter()).is_empty());

    let prober = std::sync::Arc::new(
        NetEndpoint::bind_with(
            &DeviceKey::generate().expect("device key"),
            &EndpointOptions::new(0),
        )
        .await
        .unwrap(),
    );
    let owner = std::sync::Arc::new(
        NetEndpoint::bind_with(
            &DeviceKey::generate().expect("device key"),
            &EndpointOptions::new(0),
        )
        .await
        .unwrap(),
    );
    let impostor = std::sync::Arc::new(
        NetEndpoint::bind_with(
            &DeviceKey::generate().expect("device key"),
            &EndpointOptions::new(0),
        )
        .await
        .unwrap(),
    );
    let loopback = |endpoint: &NetEndpoint| {
        std::net::SocketAddr::from((
            std::net::Ipv4Addr::LOCALHOST,
            endpoint.local_socket().unwrap().port(),
        ))
    };
    let owner_addr = loopback(&owner);
    let impostor_addr = loopback(&impostor);
    let owner_id = owner.id();
    tokio::spawn(serve_incoming(owner.clone()));
    tokio::spawn(serve_incoming(impostor.clone()));
    let wrong = match timeout(
        Duration::from_secs(5),
        prober.connect(owner_id, &[impostor_addr]),
    )
    .await
    .expect("the wrong-key dial completes")
    {
        Err(e) => e,
        Ok(_) => panic!("the impostor must not answer the owner's id"),
    };
    assert!(
        is_wrong_key(&wrong.to_string()),
        "a dial to an address owned by another key classifies as wrong-key: {wrong}"
    );
    let clean_dialer = std::sync::Arc::new(
        NetEndpoint::bind_with(
            &DeviceKey::generate().expect("device key"),
            &EndpointOptions::new(0),
        )
        .await
        .unwrap(),
    );
    timeout(
        Duration::from_secs(5),
        clean_dialer.connect(owner_id, &[owner_addr]),
    )
    .await
    .expect("the right-key dial completes")
    .expect("the owner endpoint answers its own id");
    owner.close().await;
    impostor.close().await;
    prober.close().await;
    clean_dialer.close().await;
}
