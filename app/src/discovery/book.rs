use super::tailscale::{Notification, TailnetNode, TailnetSnapshot, TailnetView};
use crate::identity::TailscaleNode;
use crate::model::DeviceId;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub addr: SocketAddr,
    pub source: Source,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StaticReport {
    pub rejected: Vec<String>,
    pub over_cap: Vec<String>,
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
}

#[derive(Debug)]
struct Success {
    addr: SocketAddr,
    at_ms: i64,
}

#[derive(Debug)]
pub struct AddressBook {
    sync_port: u16,
    static_raw: HashMap<DeviceId, Vec<String>>,
    statics: HashMap<DeviceId, Vec<SocketAddr>>,
    trusted: HashSet<DeviceId>,
    lan: HashMap<DeviceId, LanEntry>,
    lan_order: Vec<DeviceId>,
    success: HashMap<DeviceId, Success>,
    mapped: BTreeMap<DeviceId, String>,
    static_bad: HashSet<(DeviceId, SocketAddr)>,
    tailnet: TailnetView,
}

impl AddressBook {
    pub fn new(sync_port: u16) -> Self {
        Self {
            sync_port,
            static_raw: HashMap::new(),
            statics: HashMap::new(),
            trusted: HashSet::new(),
            lan: HashMap::new(),
            lan_order: Vec::new(),
            success: HashMap::new(),
            mapped: BTreeMap::new(),
            static_bad: HashSet::new(),
            tailnet: TailnetView::default(),
        }
    }

    pub fn set_sync_port(&mut self, port: u16) {
        if port == self.sync_port {
            return;
        }
        self.sync_port = port;
        let raw: Vec<(DeviceId, Vec<String>)> = self
            .static_raw
            .iter()
            .map(|(d, a)| (*d, a.clone()))
            .collect();
        for (device, addresses) in raw {
            self.set_static(device, &addresses);
        }
    }

    pub fn set_static(&mut self, device: DeviceId, addresses: &[String]) -> StaticReport {
        let mut parsed = Vec::new();
        let mut rejected = Vec::new();
        let mut over_cap = Vec::new();
        for text in addresses {
            match parse_static(text, self.sync_port) {
                Some(addr) if parsed.len() < MAX_ADDRS_PER_SOURCE => {
                    if !parsed.contains(&addr) {
                        parsed.push(addr);
                    }
                }
                Some(_) => over_cap.push(text.clone()),
                None => rejected.push(text.clone()),
            }
        }
        self.static_raw.insert(device, addresses.to_vec());
        if parsed.is_empty() {
            self.statics.remove(&device);
            self.static_raw.remove(&device);
        } else {
            self.statics.insert(device, parsed);
        }
        self.static_bad.retain(|(d, _)| *d != device);
        StaticReport { rejected, over_cap }
    }

    pub fn flag_static_bad(&mut self, device: DeviceId, addr: SocketAddr) {
        if self.static_bad.insert((device, addr)) {
            tracing::warn!(
                "static address {addr} answers with the wrong key; skipping it until the config changes"
            );
        }
    }

    pub fn drop_lan_addr(&mut self, device: &DeviceId, addr: SocketAddr) {
        if let Some(entry) = self.lan.get_mut(device) {
            entry.addrs.retain(|a| *a != addr);
        }
    }

    pub fn unmap_device(&mut self, device: &DeviceId) {
        self.mapped.remove(device);
    }

    pub fn node_addrs(&self, stable_id: &str) -> Vec<SocketAddr> {
        self.tailnet
            .node(stable_id)
            .map(|n| {
                n.ips
                    .iter()
                    .map(|ip| SocketAddr::new(*ip, self.sync_port))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn mark_trusted(&mut self, device: DeviceId) {
        self.trusted.insert(device);
    }

    pub fn unmark_trusted(&mut self, device: &DeviceId) {
        self.trusted.remove(device);
    }

    pub fn observe_lan(
        &mut self,
        device: DeviceId,
        addrs: &[SocketAddr],
        name: Option<String>,
    ) -> bool {
        let mut fresh: Vec<SocketAddr> = Vec::new();
        for addr in addrs.iter().take(MAX_ADDRS_PER_SOURCE) {
            if !fresh.contains(addr) {
                fresh.push(*addr);
            }
        }
        let new_address = match self.lan.get(&device) {
            Some(prev) => fresh.iter().any(|a| !prev.addrs.contains(a)),
            None => {
                if self.lan.len() >= MAX_LAN_DEVICES {
                    let victim = self
                        .lan_order
                        .iter()
                        .find(|d| !self.trusted.contains(d))
                        .copied()
                        .unwrap_or_else(|| self.lan_order[0]);
                    self.lan_order.retain(|d| *d != victim);
                    self.lan.remove(&victim);
                }
                self.lan_order.push(device);
                true
            }
        };
        self.lan.insert(device, LanEntry { addrs: fresh, name });
        new_address
    }

    pub fn expire_lan(&mut self, device: &DeviceId) {
        if self.lan.remove(device).is_some() {
            self.lan_order.retain(|d| d != device);
        }
    }

    pub fn lan_peers(&self) -> Vec<LanPeer> {
        let mut out: Vec<LanPeer> = self
            .lan
            .iter()
            .filter(|(_, e)| !e.addrs.is_empty())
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

    pub fn last_success(&self, device: &DeviceId) -> Option<(SocketAddr, i64)> {
        self.success
            .get(device)
            .map(|success| (success.addr, success.at_ms))
    }

    pub fn clear_success(&mut self, device: &DeviceId) {
        self.success.remove(device);
    }

    pub fn devices_for_node(&self, stable_id: &str) -> Vec<DeviceId> {
        self.mapped
            .iter()
            .filter(|(_, stable)| stable.as_str() == stable_id)
            .map(|(device, _)| *device)
            .collect()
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
            if !self.static_bad.contains(&(*device, *addr)) {
                push(*addr, Source::Static);
            }
        }
        if let Some(success) = self.success.get(device)
            && now_ms - success.at_ms < LAST_SUCCESS_TTL_MS
        {
            push(success.addr, Source::LastSuccess);
        }
        if let Some(entry) = self.lan.get(device) {
            for addr in &entry.addrs {
                push(*addr, Source::LanMdns);
            }
        }
        if let Some(node) = self
            .mapped
            .get(device)
            .and_then(|stable| self.tailnet.node(stable))
            .filter(|n| n.online == Some(true))
        {
            for ip in &node.ips {
                push(SocketAddr::new(*ip, self.sync_port), Source::Tailscale);
            }
        }
        out
    }

    pub fn probe_targets(&self, device: &DeviceId) -> Vec<(String, Vec<SocketAddr>)> {
        let skip = self.mapped.get(device);
        self.tailnet
            .probe_candidates()
            .iter()
            .filter(|n| Some(&n.stable_id) != skip)
            .map(|n| {
                (
                    n.stable_id.clone(),
                    n.ips
                        .iter()
                        .map(|ip| SocketAddr::new(*ip, self.sync_port))
                        .collect(),
                )
            })
            .collect()
    }

    pub fn record_mapping(&mut self, device: DeviceId, stable_id: &str) {
        self.mapped.insert(device, stable_id.to_string());
    }

    pub fn mapped_node_online(&self, device: &DeviceId) -> bool {
        self.mapped
            .get(device)
            .and_then(|stable| self.tailnet.node(stable))
            .is_some_and(|n| n.online == Some(true))
    }

    pub fn is_probe_candidate(&self, stable_id: &str) -> bool {
        self.tailnet
            .probe_candidates()
            .iter()
            .any(|n| n.stable_id == stable_id)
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
