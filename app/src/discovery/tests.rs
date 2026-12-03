use super::tailscale::{
    Notification, TailnetView, parse_notification, parse_status, probe_candidates,
};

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
    }
  },
  "User": {
    "1001": {"ID": 1001, "LoginName": "alice@example.com", "DisplayName": "Alice Example", "ProfilePicURL": "https://example.com/alice.png"},
    "2002": {"ID": 2002, "LoginName": "bob@example.org", "DisplayName": "Bob Friend", "ProfilePicURL": ""}
  }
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

#[test]
fn tailscale_localapi_parsers() {
    let snapshot = parse_status(STATUS.as_bytes()).unwrap();
    assert!(snapshot.running);
    let local = snapshot.local.clone().unwrap();
    assert_eq!(local.user_id, 1001);
    assert_eq!(local.ips.len(), 2);
    assert_eq!(snapshot.peers.len(), 5, "status: every peer is listed");
    let phone = snapshot
        .peers
        .iter()
        .find(|n| n.stable_id == "nPHONE1CNTRL")
        .unwrap();
    assert_eq!(
        (phone.node_id, phone.user_id, phone.online, phone.ips.len()),
        (102, 1001, true, 1),
        "status: ids, user, online flag and ips"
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
    let tablet = snapshot
        .peers
        .iter()
        .find(|n| n.stable_id == "nTABLET1CNTRL")
        .unwrap();
    assert!(!tablet.online);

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
            name: "peers changed use the node shape",
            line: r#"{"PeersChanged":[{"ID":107,"StableID":"nNEW1CNTRL","User":1001,"Addresses":["100.64.0.7/32","fd7a:115c:a1e0::7/128"],"Tags":null,"Online":true,"Name":"new.tail1234.ts.net."}],"PeersRemoved":[104]}"#,
            check: |n| {
                n.changed.len() == 1
                    && n.changed[0].stable_id == "nNEW1CNTRL"
                    && n.changed[0].ips.len() == 2
                    && n.changed[0].online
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
}
