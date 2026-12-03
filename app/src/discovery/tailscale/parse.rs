use serde::Deserialize;
use std::collections::HashMap;
use std::net::IpAddr;
use thiserror::Error;

#[derive(Debug, Error)]
#[error("malformed tailscale payload ({kind:?} at line {line} column {column})")]
pub struct ParseError {
    kind: serde_json::error::Category,
    line: usize,
    column: usize,
}

impl From<serde_json::Error> for ParseError {
    fn from(e: serde_json::Error) -> Self {
        Self {
            kind: e.classify(),
            line: e.line(),
            column: e.column(),
        }
    }
}

pub const TAILSCALE_STATE_RUNNING: i64 = 6;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailnetNode {
    pub stable_id: String,
    pub node_id: u64,
    pub user_id: u64,
    pub ips: Vec<IpAddr>,
    pub online: Option<bool>,
    pub tags: Vec<String>,
    pub sharee: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhoisNode {
    pub stable_id: String,
    pub user_id: u64,
    pub sharee: bool,
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailnetSnapshot {
    pub running: bool,
    pub local: Option<TailnetNode>,
    pub peers: Vec<TailnetNode>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerPatch {
    pub node_id: u64,
    pub online: Option<bool>,
    pub last_seen: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Notification {
    pub suspended: bool,
    pub state: Option<i64>,
    pub snapshot: Option<TailnetSnapshot>,
    pub self_change: Option<TailnetNode>,
    pub changed: Vec<TailnetNode>,
    pub removed: Vec<u64>,
    pub patches: Vec<PeerPatch>,
}

#[derive(Deserialize)]
struct RawStatus {
    #[serde(rename = "BackendState", default)]
    backend_state: String,
    #[serde(rename = "Self")]
    local: Option<RawPeer>,
    #[serde(rename = "Peer")]
    peers: Option<HashMap<String, RawPeer>>,
}

#[derive(Deserialize)]
struct RawPeer {
    #[serde(rename = "ID", default)]
    stable_id: String,
    #[serde(rename = "NodeID", default)]
    node_id: u64,
    #[serde(rename = "UserID", default)]
    user_id: u64,
    #[serde(rename = "TailscaleIPs")]
    ips: Option<Vec<IpAddr>>,
    #[serde(rename = "Online", default)]
    online: bool,
    #[serde(rename = "Tags")]
    tags: Option<Vec<String>>,
    #[serde(rename = "ShareeNode", default)]
    sharee: bool,
    #[serde(rename = "AltSharerUserID", default)]
    alt_sharer: u64,
}

#[derive(Deserialize)]
struct RawNode {
    #[serde(rename = "ID", default)]
    node_id: u64,
    #[serde(rename = "StableID", default)]
    stable_id: String,
    #[serde(rename = "User", default)]
    user_id: u64,
    #[serde(rename = "Sharer", default)]
    sharer: u64,
    #[serde(rename = "Addresses")]
    addresses: Option<Vec<String>>,
    #[serde(rename = "Tags")]
    tags: Option<Vec<String>>,
    #[serde(rename = "Online")]
    online: Option<bool>,
}

#[derive(Deserialize)]
struct RawPatch {
    #[serde(rename = "NodeID", default)]
    node_id: u64,
    #[serde(rename = "Online")]
    online: Option<bool>,
    #[serde(rename = "LastSeen")]
    last_seen: Option<String>,
}

#[derive(Deserialize)]
struct RawNotify {
    #[serde(rename = "Suspended", default)]
    suspended: bool,
    #[serde(rename = "State")]
    state: Option<i64>,
    #[serde(rename = "InitialStatus")]
    initial_status: Option<RawStatus>,
    #[serde(rename = "SelfChange")]
    self_change: Option<RawNode>,
    #[serde(rename = "PeersChanged")]
    changed: Option<Vec<RawNode>>,
    #[serde(rename = "PeersRemoved")]
    removed: Option<Vec<u64>>,
    #[serde(rename = "PeerChangedPatch")]
    patches: Option<Vec<RawPatch>>,
}

#[derive(Deserialize)]
struct RawWhois {
    #[serde(rename = "Node")]
    node: Option<RawWhoisNode>,
    #[serde(rename = "UserProfile")]
    profile: Option<RawWhoisProfile>,
}

#[derive(Deserialize)]
struct RawWhoisNode {
    #[serde(rename = "StableID", default)]
    stable_id: String,
    #[serde(rename = "User", default)]
    user_id: u64,
    #[serde(rename = "Sharer", default)]
    sharer: u64,
    #[serde(rename = "Tags")]
    tags: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct RawWhoisProfile {
    #[serde(rename = "ID", default)]
    user_id: u64,
}

impl From<RawPeer> for TailnetNode {
    fn from(p: RawPeer) -> Self {
        Self {
            stable_id: p.stable_id,
            node_id: p.node_id,
            user_id: p.user_id,
            ips: p.ips.unwrap_or_default(),
            online: Some(p.online),
            tags: p.tags.unwrap_or_default(),
            sharee: p.sharee || p.alt_sharer != 0,
        }
    }
}

impl From<RawNode> for TailnetNode {
    fn from(n: RawNode) -> Self {
        let ips = n
            .addresses
            .unwrap_or_default()
            .iter()
            .filter_map(|prefix| prefix.split('/').next()?.parse().ok())
            .collect();
        Self {
            stable_id: n.stable_id,
            node_id: n.node_id,
            user_id: n.user_id,
            ips,
            online: n.online,
            tags: n.tags.unwrap_or_default(),
            sharee: n.sharer != 0 && n.sharer != n.user_id,
        }
    }
}

impl From<RawStatus> for TailnetSnapshot {
    fn from(s: RawStatus) -> Self {
        let mut peers: Vec<TailnetNode> = s
            .peers
            .unwrap_or_default()
            .into_values()
            .map(TailnetNode::from)
            .filter(|n| !n.stable_id.is_empty())
            .collect();
        peers.sort_by(|a, b| a.stable_id.cmp(&b.stable_id));
        Self {
            running: s.backend_state == "Running",
            local: s.local.map(TailnetNode::from),
            peers,
        }
    }
}

pub fn parse_status(body: &[u8]) -> Result<TailnetSnapshot, ParseError> {
    Ok(serde_json::from_slice::<RawStatus>(body)?.into())
}

pub fn parse_notification(line: &[u8]) -> Result<Notification, ParseError> {
    let raw: RawNotify = serde_json::from_slice(line)?;
    Ok(Notification {
        suspended: raw.suspended,
        state: raw.state,
        snapshot: raw.initial_status.map(TailnetSnapshot::from),
        self_change: raw.self_change.map(TailnetNode::from),
        changed: raw
            .changed
            .unwrap_or_default()
            .into_iter()
            .map(TailnetNode::from)
            .collect(),
        removed: raw.removed.unwrap_or_default(),
        patches: raw
            .patches
            .unwrap_or_default()
            .into_iter()
            .map(|p| PeerPatch {
                node_id: p.node_id,
                online: p.online,
                last_seen: p.last_seen,
            })
            .collect(),
    })
}

pub fn parse_whois(body: &[u8]) -> Result<Option<WhoisNode>, ParseError> {
    let raw: RawWhois = serde_json::from_slice(body)?;
    let Some(node) = raw.node else {
        return Ok(None);
    };
    let user_id = if node.user_id != 0 {
        node.user_id
    } else {
        raw.profile.map(|p| p.user_id).unwrap_or(0)
    };
    Ok(Some(WhoisNode {
        stable_id: node.stable_id,
        user_id,
        sharee: node.sharer != 0 && node.sharer != user_id,
        tags: node.tags.unwrap_or_default(),
    }))
}
