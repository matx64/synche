use super::tailscale::{Notification, TailnetNode, TailnetSnapshot, TailnetView};
use crate::identity::TailscaleNode;
use crate::model::DeviceId;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};

pub const LAN_TTL_MS: i64 = 2 * 60 * 1000;
pub const LAST_SUCCESS_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;
const MAX_LAN_DEVICES: usize = 512;
const MAX_ADDRS_PER_SOURCE: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Source {
    LanMdns,
    Static,
    Tailscale,
    LastSuccess,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Candidate {
    pub addr: SocketAddr,
    pub source: Source,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanPeer {
    pub id: DeviceId,
    pub name: Option<String>,
    pub addrs: Vec<SocketAddr>,
}

#[derive(Debug)]
struct LanEntry {
    addrs: Vec<SocketAddr>,
    name: Option<String>,
    seen_ms: i64,
}

#[derive(Debug)]
struct Success {
    addr: SocketAddr,
    at_ms: i64,
}

#[derive(Debug)]
pub struct AddressBook {
    sync_port: u16,
    statics: HashMap<DeviceId, Vec<SocketAddr>>,
    lan: HashMap<DeviceId, LanEntry>,
    success: HashMap<DeviceId, Success>,
    mapped: HashMap<DeviceId, String>,
    tailnet: TailnetView,
}

impl AddressBook {
    pub fn new(sync_port: u16) -> Self {
        Self {
            sync_port,
            statics: HashMap::new(),
            lan: HashMap::new(),
            success: HashMap::new(),
            mapped: HashMap::new(),
            tailnet: TailnetView::default(),
        }
    }

    pub fn set_sync_port(&mut self, port: u16) {
        self.sync_port = port;
    }

    pub fn set_static(&mut self, device: DeviceId, addresses: &[String]) -> Vec<String> {
        let mut parsed = Vec::new();
        let mut rejected = Vec::new();
        for text in addresses {
            match parse_static(text, self.sync_port) {
                Some(addr) if parsed.len() < MAX_ADDRS_PER_SOURCE => {
                    if !parsed.contains(&addr) {
                        parsed.push(addr);
                    }
                }
                _ => rejected.push(text.clone()),
            }
        }
        if parsed.is_empty() {
            self.statics.remove(&device);
        } else {
            self.statics.insert(device, parsed);
        }
        rejected
    }

    pub fn observe_lan(
        &mut self,
        device: DeviceId,
        addrs: &[SocketAddr],
        name: Option<String>,
        now_ms: i64,
    ) -> bool {
        if !self.lan.contains_key(&device) && self.lan.len() >= MAX_LAN_DEVICES {
            self.lan.retain(|_, e| now_ms - e.seen_ms < LAN_TTL_MS);
            if self.lan.len() >= MAX_LAN_DEVICES {
                return false;
            }
        }
        let mut fresh: Vec<SocketAddr> = Vec::new();
        for addr in addrs.iter().take(MAX_ADDRS_PER_SOURCE) {
            if !fresh.contains(addr) {
                fresh.push(*addr);
            }
        }
        let known_fresh = |entry: &LanEntry| now_ms - entry.seen_ms < LAN_TTL_MS;
        let new_address = match self.lan.get(&device) {
            Some(prev) if known_fresh(prev) => fresh.iter().any(|a| !prev.addrs.contains(a)),
            _ => !fresh.is_empty(),
        };
        self.lan.insert(
            device,
            LanEntry {
                addrs: fresh,
                name,
                seen_ms: now_ms,
            },
        );
        new_address
    }

    pub fn expire_lan(&mut self, device: &DeviceId) {
        self.lan.remove(device);
    }

    pub fn lan_peers(&self, now_ms: i64) -> Vec<LanPeer> {
        let mut out: Vec<LanPeer> = self
            .lan
            .iter()
            .filter(|(_, e)| now_ms - e.seen_ms < LAN_TTL_MS && !e.addrs.is_empty())
            .map(|(id, e)| LanPeer {
                id: *id,
                name: e.name.clone(),
                addrs: e.addrs.clone(),
            })
            .collect();
        out.sort_by(|a, b| a.id.as_bytes().cmp(b.id.as_bytes()));
        out
    }

    pub fn load_seen(
        &mut self,
        device: DeviceId,
        last_seen_ms: Option<i64>,
        last_addr: Option<&str>,
        stable_id: Option<String>,
    ) {
        if let (Some(at_ms), Some(addr)) = (last_seen_ms, last_addr.and_then(|a| a.parse().ok())) {
            self.success.insert(device, Success { addr, at_ms });
        }
        if let Some(stable) = stable_id {
            self.mapped.insert(device, stable);
        }
    }

    pub fn record_success(
        &mut self,
        device: DeviceId,
        addr: SocketAddr,
        now_ms: i64,
    ) -> Option<String> {
        self.success.insert(
            device,
            Success {
                addr,
                at_ms: now_ms,
            },
        );
        let stable = self.tailnet.node_for_ip(addr.ip())?.stable_id.clone();
        self.mapped.insert(device, stable.clone());
        Some(stable)
    }

    pub fn is_mapped(&self, device: &DeviceId) -> bool {
        self.mapped.contains_key(device)
    }

    pub fn device_for_node(&self, stable_id: &str) -> Option<DeviceId> {
        self.mapped
            .iter()
            .find(|(_, stable)| stable.as_str() == stable_id)
            .map(|(device, _)| *device)
    }

    pub fn replace_tailnet(&mut self, snapshot: TailnetSnapshot) {
        self.tailnet.replace(snapshot);
    }

    pub fn clear_tailnet(&mut self) {
        self.tailnet.clear();
    }

    pub fn apply_tailnet(&mut self, update: Notification) -> Vec<String> {
        self.tailnet.apply(update)
    }

    pub fn candidates(&self, device: &DeviceId, now_ms: i64) -> Vec<Candidate> {
        let mut out: Vec<Candidate> = Vec::new();
        let mut push = |addr: SocketAddr, source: Source| {
            if !out.iter().any(|c| c.addr == addr) {
                out.push(Candidate { addr, source });
            }
        };
        for addr in self.statics.get(device).into_iter().flatten() {
            push(*addr, Source::Static);
        }
        if let Some(success) = self.success.get(device)
            && now_ms - success.at_ms < LAST_SUCCESS_TTL_MS
        {
            push(success.addr, Source::LastSuccess);
        }
        if let Some(entry) = self.lan.get(device)
            && now_ms - entry.seen_ms < LAN_TTL_MS
        {
            for addr in &entry.addrs {
                push(*addr, Source::LanMdns);
            }
        }
        match self.mapped.get(device) {
            Some(stable) => {
                if let Some(node) = self.tailnet.node(stable).filter(|n| n.online) {
                    for ip in &node.ips {
                        push(SocketAddr::new(*ip, self.sync_port), Source::Tailscale);
                    }
                }
            }
            None => {
                for node in self.tailnet.probe_candidates() {
                    if self.mapped.values().any(|s| *s == node.stable_id) {
                        continue;
                    }
                    for ip in &node.ips {
                        push(SocketAddr::new(*ip, self.sync_port), Source::Tailscale);
                    }
                }
            }
        }
        out
    }

    pub fn local_node(&self) -> Option<TailscaleNode> {
        self.tailnet.local().map(node_tailscale)
    }

    pub fn node_for_ip(&self, ip: IpAddr) -> Option<TailscaleNode> {
        self.tailnet.node_for_ip(ip).map(node_tailscale)
    }
}

fn node_tailscale(node: &TailnetNode) -> TailscaleNode {
    TailscaleNode {
        user_id: node.user_id,
        tags: node.tags.clone(),
    }
}

fn parse_static(text: &str, default_port: u16) -> Option<SocketAddr> {
    let text = text.trim();
    if let Ok(addr) = text.parse::<SocketAddr>() {
        return Some(addr);
    }
    text.parse::<IpAddr>()
        .ok()
        .map(|ip| SocketAddr::new(ip, default_port))
}
