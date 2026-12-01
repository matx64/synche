use crate::domain::RelativePath;
use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use uuid::Uuid;

/// Events broadcast to the GUI over Server-Sent Events to keep the
/// frontend's view of peers and sync directories in sync with the
/// running application.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub enum ServerEvent {
    /// A new peer was discovered or an existing one reconnected.
    PeerConnected {
        id: Uuid,
        addr: IpAddr,
        hostname: String,
        /// Regenerated on every process start; a change signals a peer restart.
        instance_id: Uuid,
        /// Seconds since UNIX epoch — when the peer last announced itself.
        last_seen: u64,
        /// Names of the sync directories this peer is sharing.
        sync_dirs: Vec<RelativePath>,
    },
    /// A peer was evicted (timed out, or explicitly disconnected).
    PeerDisconnected(Uuid),
    /// A sync directory was added to the local config.
    SyncDirectoryAdded(RelativePath),
    /// A sync directory was removed from the local config.
    SyncDirectoryRemoved(RelativePath),
    /// This device started receiving an entry from a peer.
    EntrySyncStarted {
        /// Top-level sync directory the entry belongs to.
        dir: RelativePath,
        /// Full path inside the home directory.
        relative_path: RelativePath,
        /// Peer the entry is being received from.
        peer: Uuid,
    },
    /// An entry finished syncing and was applied to disk.
    EntrySyncCompleted {
        dir: RelativePath,
        relative_path: RelativePath,
        peer: Uuid,
    },
    /// An entry sync was aborted mid-transfer.
    EntrySyncFailed {
        dir: RelativePath,
        relative_path: RelativePath,
        peer: Uuid,
        /// Human-readable failure reason (hash mismatch, oversized, I/O error).
        reason: String,
    },
    /// A conflict copy appeared (created locally or received from a peer),
    /// so the GUI should surface it in the Conflicts list.
    ConflictDetected {
        /// Top-level sync directory the conflict belongs to.
        dir: RelativePath,
        /// Path of the `_CONFLICT_` copy inside the home directory.
        conflict_path: RelativePath,
        /// Path of the original entry the copy diverged from.
        original_path: RelativePath,
    },
    /// A conflict copy was resolved (locally or via a peer's tombstone), so
    /// the GUI should drop it from the Conflicts list.
    ConflictResolved {
        dir: RelativePath,
        conflict_path: RelativePath,
    },
    /// The server is restarting (e.g. after a `home_path` change) — the
    /// GUI should reconnect.
    ServerRestart,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_event_tagged_json() {
        // (label, event, tag, full expected tagged JSON, one row per variant)
        let peer = Uuid::nil();
        let cases: Vec<(&str, ServerEvent, &str, serde_json::Value)> = vec![
            (
                "peer connected",
                ServerEvent::PeerConnected {
                    id: peer,
                    addr: "10.0.0.9".parse().unwrap(),
                    hostname: "laptop".into(),
                    instance_id: peer,
                    last_seen: 1_717_000_000,
                    sync_dirs: vec!["Docs".into()],
                },
                "PeerConnected",
                serde_json::json!({
                    "id": peer.to_string(),
                    "addr": "10.0.0.9",
                    "hostname": "laptop",
                    "instance_id": peer.to_string(),
                    "last_seen": 1_717_000_000,
                    "sync_dirs": ["Docs"],
                }),
            ),
            (
                "peer disconnected",
                ServerEvent::PeerDisconnected(peer),
                "PeerDisconnected",
                serde_json::json!(peer.to_string()),
            ),
            (
                "sync directory added",
                ServerEvent::SyncDirectoryAdded("sync".into()),
                "SyncDirectoryAdded",
                serde_json::json!("sync"),
            ),
            (
                "sync directory removed",
                ServerEvent::SyncDirectoryRemoved("sync".into()),
                "SyncDirectoryRemoved",
                serde_json::json!("sync"),
            ),
            (
                "entry sync started",
                ServerEvent::EntrySyncStarted {
                    dir: "sync".into(),
                    relative_path: "sync/foo.txt".into(),
                    peer,
                },
                "EntrySyncStarted",
                serde_json::json!({
                    "dir": "sync",
                    "relative_path": "sync/foo.txt",
                    "peer": peer.to_string(),
                }),
            ),
            (
                "entry sync completed",
                ServerEvent::EntrySyncCompleted {
                    dir: "sync".into(),
                    relative_path: "sync/foo.txt".into(),
                    peer,
                },
                "EntrySyncCompleted",
                serde_json::json!({
                    "dir": "sync",
                    "relative_path": "sync/foo.txt",
                    "peer": peer.to_string(),
                }),
            ),
            (
                "entry sync failed",
                ServerEvent::EntrySyncFailed {
                    dir: "sync".into(),
                    relative_path: "sync/foo.txt".into(),
                    peer,
                    reason: "Hash mismatch".into(),
                },
                "EntrySyncFailed",
                serde_json::json!({
                    "dir": "sync",
                    "relative_path": "sync/foo.txt",
                    "peer": peer.to_string(),
                    "reason": "Hash mismatch",
                }),
            ),
            (
                "conflict detected",
                ServerEvent::ConflictDetected {
                    dir: "sync".into(),
                    conflict_path: "sync/foo_CONFLICT_1_x_y.txt".into(),
                    original_path: "sync/foo.txt".into(),
                },
                "ConflictDetected",
                serde_json::json!({
                    "dir": "sync",
                    "conflict_path": "sync/foo_CONFLICT_1_x_y.txt",
                    "original_path": "sync/foo.txt",
                }),
            ),
            (
                "conflict resolved",
                ServerEvent::ConflictResolved {
                    dir: "sync".into(),
                    conflict_path: "sync/foo_CONFLICT_1_x_y.txt".into(),
                },
                "ConflictResolved",
                serde_json::json!({
                    "dir": "sync",
                    "conflict_path": "sync/foo_CONFLICT_1_x_y.txt",
                }),
            ),
            (
                "server restart",
                ServerEvent::ServerRestart,
                "ServerRestart",
                serde_json::json!(null),
            ),
        ];

        for (label, event, tag, expected) in cases {
            let json = serde_json::to_value(&event).unwrap();
            assert_eq!(json[tag], expected, "{label}: tagged JSON shape drifted");
        }
    }
}
