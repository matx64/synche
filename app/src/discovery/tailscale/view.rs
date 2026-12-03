use super::parse::{Notification, PeerPatch, TailnetNode, TailnetSnapshot};
use std::collections::HashMap;
use std::net::IpAddr;

#[derive(Debug, Default)]
pub struct TailnetView {
    local: Option<TailnetNode>,
    peers: HashMap<String, TailnetNode>,
    by_node_id: HashMap<u64, String>,
}

impl TailnetView {
    pub fn replace(&mut self, snapshot: TailnetSnapshot) {
        self.local = snapshot.local;
        self.peers.clear();
        self.by_node_id.clear();
        for node in snapshot.peers {
            self.insert(node);
        }
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    fn insert(&mut self, node: TailnetNode) {
        if node.stable_id.is_empty() {
            return;
        }
        if node.node_id != 0 {
            self.by_node_id.insert(node.node_id, node.stable_id.clone());
        }
        self.peers.insert(node.stable_id.clone(), node);
    }

    pub fn apply(&mut self, update: Notification) -> Vec<String> {
        let mut now_online = Vec::new();
        if let Some(snapshot) = update.snapshot {
            let previously: Vec<String> = self
                .peers
                .values()
                .filter(|n| n.online == Some(true))
                .map(|n| n.stable_id.clone())
                .collect();
            self.replace(snapshot);
            now_online.extend(
                self.peers
                    .values()
                    .filter(|n| n.online == Some(true) && !previously.contains(&n.stable_id))
                    .map(|n| n.stable_id.clone()),
            );
        }
        if let Some(local) = update.self_change {
            self.local = Some(local);
        }
        for node in update.changed {
            let was_online = self
                .peers
                .get(&node.stable_id)
                .and_then(|n| n.online)
                .unwrap_or(false);
            let node = match node.online {
                Some(_) => node,
                None => {
                    let mut node = node;
                    node.online = self.peers.get(&node.stable_id).and_then(|n| n.online);
                    node
                }
            };
            if node.online == Some(true) && !was_online {
                now_online.push(node.stable_id.clone());
            }
            self.insert(node);
        }
        for node_id in update.removed {
            if let Some(stable) = self.by_node_id.remove(&node_id) {
                self.peers.remove(&stable);
            }
        }
        now_online.extend(self.apply_patches(&update.patches));
        now_online
    }

    fn apply_patches(&mut self, patches: &[PeerPatch]) -> Vec<String> {
        let mut now_online = Vec::new();
        for patch in patches {
            let Some(stable) = self.by_node_id.get(&patch.node_id) else {
                continue;
            };
            let Some(node) = self.peers.get_mut(stable) else {
                continue;
            };
            if let Some(online) = patch.online {
                if online && node.online != Some(true) {
                    now_online.push(node.stable_id.clone());
                }
                node.online = Some(online);
            }
        }
        now_online
    }

    pub fn node(&self, stable_id: &str) -> Option<&TailnetNode> {
        self.peers.get(stable_id)
    }

    pub fn node_for_ip(&self, ip: IpAddr) -> Option<&TailnetNode> {
        self.peers.values().find(|n| n.ips.contains(&ip))
    }

    pub fn local(&self) -> Option<&TailnetNode> {
        self.local.as_ref()
    }

    pub fn probe_candidates(&self) -> Vec<&TailnetNode> {
        probe_candidates(self.local.as_ref(), self.peers.values())
    }
}

pub fn probe_candidates<'a>(
    local: Option<&TailnetNode>,
    peers: impl IntoIterator<Item = &'a TailnetNode>,
) -> Vec<&'a TailnetNode> {
    let Some(local) = local else {
        return Vec::new();
    };
    if !local.tags.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<&TailnetNode> = peers
        .into_iter()
        .filter(|n| {
            n.online == Some(true)
                && !n.sharee
                && n.tags.is_empty()
                && n.user_id == local.user_id
                && n.user_id != 0
        })
        .collect();
    out.sort_by(|a, b| a.stable_id.cmp(&b.stable_id));
    out
}
