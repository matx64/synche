use super::{Vouch, merge_vouches, now_unix_ms, rfc3339_utc, select_vouches};
use crate::config::{ConfigDoc, IntroducedBy};
use crate::model::{DeviceId, FolderId};
use crate::store::{Store, StoreError};
use async_trait::async_trait;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock as StdRwLock};
use std::time::Duration;
use thiserror::Error;
use tokio::sync::Mutex;

pub const MAX_PENDING_REQUESTS: usize = 16;
pub const REQUEST_TTL: Duration = Duration::from_secs(10 * 60);
pub const REQUEST_RATE_WINDOW: Duration = Duration::from_secs(60);

const TAILNET_V4_FIRST: u8 = 100;
const TAILNET_V4_SECOND_MASK: u8 = 0b1100_0000;
const TAILNET_V4_SECOND: u8 = 0b0100_0000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnPath {
    Tailnet(SocketAddr),
    Lan,
    Relay,
    Unknown,
}

impl ConnPath {
    pub fn is_direct_tailnet(&self) -> bool {
        matches!(self, ConnPath::Tailnet(_))
    }

    pub fn addr(&self) -> Option<SocketAddr> {
        match self {
            ConnPath::Tailnet(addr) => Some(*addr),
            _ => None,
        }
    }
}

pub fn classify_addr(addr: SocketAddr) -> ConnPath {
    if is_tailnet_addr(addr.ip()) {
        ConnPath::Tailnet(addr)
    } else {
        ConnPath::Lan
    }
}

fn is_tailnet_addr(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.octets()[0] == TAILNET_V4_FIRST
                && v4.octets()[1] & TAILNET_V4_SECOND_MASK == TAILNET_V4_SECOND
        }
        IpAddr::V6(v6) => {
            v6.segments()[0] == 0xfd7a && v6.segments()[1] == 0x115c && v6.segments()[2] == 0xa1e0
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailscaleNode {
    pub user_id: u64,
    pub tags: Vec<String>,
}

#[async_trait]
pub trait TailscaleWhois: Send + Sync {
    async fn local_node(&self) -> Option<TailscaleNode>;
    async fn whois(&self, addr: SocketAddr) -> Option<TailscaleNode>;
}

pub struct NoWhois;

#[async_trait]
impl TailscaleWhois for NoWhois {
    async fn local_node(&self) -> Option<TailscaleNode> {
        None
    }

    async fn whois(&self, _addr: SocketAddr) -> Option<TailscaleNode> {
        None
    }
}

pub fn auto_approve_ok(local: &TailscaleNode, remote: &TailscaleNode, path: &ConnPath) -> bool {
    path.is_direct_tailnet()
        && local.user_id == remote.user_id
        && local.tags.is_empty()
        && remote.tags.is_empty()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    Trusted,
    PairingPending,
    NotTrusted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingRequest {
    pub key: DeviceId,
    pub name: String,
    pub at_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordOutcome {
    Recorded,
    AlreadyPending,
    RateLimited,
    CapacityFull,
}

#[derive(Default)]
pub struct PairingRequests {
    entries: Mutex<Vec<PendingRequest>>,
    last_note: Mutex<HashMap<DeviceId, i64>>,
}

impl PairingRequests {
    pub async fn note(&self, key: DeviceId, name: &str, now_ms: i64) -> RecordOutcome {
        let mut entries = self.entries.lock().await;
        let ttl_ms = REQUEST_TTL.as_millis() as i64;
        entries.retain(|entry| now_ms - entry.at_ms < ttl_ms);
        if entries.iter().any(|entry| entry.key == key) {
            return RecordOutcome::AlreadyPending;
        }
        let mut last = self.last_note.lock().await;
        if let Some(previous) = last.get(&key)
            && now_ms - previous < REQUEST_RATE_WINDOW.as_millis() as i64
        {
            return RecordOutcome::RateLimited;
        }
        if entries.len() >= MAX_PENDING_REQUESTS {
            return RecordOutcome::CapacityFull;
        }
        entries.push(PendingRequest {
            key,
            name: name.to_string(),
            at_ms: now_ms,
        });
        let rate_window = REQUEST_RATE_WINDOW.as_millis() as i64;
        last.retain(|_, at| now_ms - *at < rate_window);
        last.insert(key, now_ms);
        RecordOutcome::Recorded
    }

    pub async fn take(&self, key: &DeviceId) -> Option<PendingRequest> {
        let mut entries = self.entries.lock().await;
        let ttl_ms = REQUEST_TTL.as_millis() as i64;
        let now_ms = crate::identity::now_unix_ms();
        entries.retain(|entry| now_ms - entry.at_ms < ttl_ms);
        let index = entries.iter().position(|entry| entry.key == *key)?;
        Some(entries.remove(index))
    }

    pub async fn list(&self, now_ms: i64) -> Vec<PendingRequest> {
        let mut entries = self.entries.lock().await;
        let ttl_ms = REQUEST_TTL.as_millis() as i64;
        entries.retain(|entry| now_ms - entry.at_ms < ttl_ms);
        entries.clone()
    }

    pub async fn drop_from(&self, key: &DeviceId) {
        self.entries.lock().await.retain(|entry| entry.key != *key);
        self.last_note.lock().await.remove(key);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub home_path: PathBuf,
    pub relays: String,
    pub lan_discovery: bool,
    pub tailscale_auto_approve: bool,
}

#[derive(Debug, Error)]
pub enum TrustError {
    #[error(transparent)]
    Config(#[from] crate::config::ConfigError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("device {0} has no pending pairing request")]
    NoRequest(DeviceId),
    #[error("device {0} is not paired")]
    NotPaired(DeviceId),
}

#[derive(Clone)]
struct Snapshot {
    local: DeviceId,
    devices: HashMap<DeviceId, (String, Vec<String>)>,
    revoked: HashSet<DeviceId>,
}

pub struct TrustStore {
    snapshot: StdRwLock<Snapshot>,
    pairing: PairingRequests,
    auto_approve: AtomicBool,
    whois: Arc<dyn TailscaleWhois>,
    store: Arc<Store>,
    doc: Mutex<ConfigDoc>,
    config_dir: PathBuf,
    revision: tokio::sync::watch::Sender<u64>,
}

impl TrustStore {
    pub fn new(
        doc: ConfigDoc,
        config_dir: PathBuf,
        local: DeviceId,
        store: Arc<Store>,
        whois: Arc<dyn TailscaleWhois>,
    ) -> Arc<Self> {
        let snapshot = Self::snapshot_from(doc.config(), local);
        let auto_approve = doc.config().tailscale_auto_approve;
        Arc::new(Self {
            snapshot: StdRwLock::new(snapshot),
            pairing: PairingRequests::default(),
            auto_approve: AtomicBool::new(auto_approve),
            whois,
            store,
            doc: Mutex::new(doc),
            config_dir,
            revision: tokio::sync::watch::channel(0).0,
        })
    }

    pub fn revision(&self) -> u64 {
        *self.revision.borrow()
    }

    pub fn changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.revision.subscribe()
    }

    fn bump_revision(&self) {
        self.revision.send_modify(|revision| *revision += 1);
    }

    pub fn accepted_keys(&self) -> HashSet<DeviceId> {
        let snapshot = self.snapshot.read().expect("trust snapshot lock");
        let mut keys = HashSet::new();
        keys.insert(snapshot.local);
        keys.extend(snapshot.devices.keys().copied());
        keys.extend(snapshot.revoked.iter().copied());
        keys
    }

    fn snapshot_from(config: &crate::config::Config, local: DeviceId) -> Snapshot {
        let mut devices = HashMap::new();
        for device in &config.devices {
            devices.insert(device.id, (device.name.clone(), device.addresses.clone()));
        }
        let mut revoked = HashSet::new();
        for device in &config.revoked {
            revoked.insert(device.id);
        }
        Snapshot {
            local,
            devices,
            revoked,
        }
    }

    pub fn local_id(&self) -> DeviceId {
        self.snapshot.read().expect("trust snapshot lock").local
    }

    pub fn is_trusted(&self, key: &DeviceId) -> bool {
        self.snapshot
            .read()
            .expect("trust snapshot lock")
            .devices
            .contains_key(key)
    }

    pub fn is_revoked(&self, key: &DeviceId) -> bool {
        self.snapshot
            .read()
            .expect("trust snapshot lock")
            .revoked
            .contains(key)
    }

    pub fn revoked_keys(&self) -> HashSet<DeviceId> {
        self.snapshot
            .read()
            .expect("trust snapshot lock")
            .revoked
            .clone()
    }

    pub fn device_name(&self, key: &DeviceId) -> Option<String> {
        self.snapshot
            .read()
            .expect("trust snapshot lock")
            .devices
            .get(key)
            .map(|(name, _)| name.clone())
    }

    pub fn devices(&self) -> Vec<(DeviceId, String)> {
        self.snapshot
            .read()
            .expect("trust snapshot lock")
            .devices
            .iter()
            .map(|(id, (name, _))| (*id, name.clone()))
            .collect()
    }

    pub fn set_auto_approve(&self, on: bool) {
        self.auto_approve.store(on, Ordering::Relaxed);
    }

    pub fn auto_approve(&self) -> bool {
        self.auto_approve.load(Ordering::Relaxed)
    }

    pub async fn settings(&self) -> Settings {
        let config = self.doc.lock().await.config().clone();
        Settings {
            home_path: config.home_path,
            relays: config.relays.as_text(),
            lan_discovery: config.lan_discovery,
            tailscale_auto_approve: config.tailscale_auto_approve,
        }
    }

    pub async fn modify_config(
        &self,
        apply: impl FnOnce(&mut crate::config::ConfigDoc),
    ) -> Result<(), TrustError> {
        let mut doc = self.doc.lock().await;
        apply(&mut doc);
        doc.save(&self.config_dir).await?;
        let snapshot = Self::snapshot_from(doc.config(), self.local_id());
        *self.snapshot.write().expect("trust snapshot lock") = snapshot;
        Ok(())
    }

    pub fn pairing(&self) -> &PairingRequests {
        &self.pairing
    }

    pub async fn pending_requests(&self) -> Vec<PendingRequest> {
        self.pairing.list(now_unix_ms()).await
    }

    pub async fn key_accepted(&self, folder: FolderId, key: &DeviceId) -> bool {
        {
            let snapshot = self.snapshot.read().expect("trust snapshot lock");
            if key == &snapshot.local
                || snapshot.devices.contains_key(key)
                || snapshot.revoked.contains(key)
            {
                return true;
            }
        }
        match self.store.vouches_for(folder).await {
            Ok(vouches) => vouches.iter().any(|v| v.device == *key),
            Err(_) => false,
        }
    }

    pub async fn admit(
        self: &Arc<Self>,
        key: &DeviceId,
        name: &str,
        path: &ConnPath,
        now_ms: i64,
    ) -> Admission {
        if self.is_revoked(key) {
            return Admission::NotTrusted;
        }
        if self.is_trusted(key) {
            return Admission::Trusted;
        }
        if matches!(self.store.any_revoked_vouch(key).await, Ok(true)) {
            return Admission::NotTrusted;
        }
        if self.auto_approve.load(Ordering::Relaxed)
            && let Some(addr) = path.addr()
            && let (Some(local), Some(remote)) =
                (self.whois.local_node().await, self.whois.whois(addr).await)
            && auto_approve_ok(&local, &remote, path)
            && self.pair_auto(*key, name).await.is_ok()
        {
            return Admission::Trusted;
        }
        match self.pairing.note(*key, name, now_ms).await {
            RecordOutcome::Recorded | RecordOutcome::AlreadyPending => Admission::PairingPending,
            RecordOutcome::RateLimited | RecordOutcome::CapacityFull => Admission::NotTrusted,
        }
    }

    pub async fn pair(&self, key: DeviceId, name: &str) -> Result<(), TrustError> {
        self.pair_inner_result(key, name, IntroducedBy::Pairing)
            .await
    }

    async fn pair_auto(&self, key: DeviceId, name: &str) -> Result<(), TrustError> {
        self.pair_inner_result(key, name, IntroducedBy::TailscaleAuto)
            .await
    }

    pub async fn pair_inner_result(
        &self,
        key: DeviceId,
        name: &str,
        introduced_by: IntroducedBy,
    ) -> Result<(), TrustError> {
        let mut doc = self.doc.lock().await;
        doc.add_device(key, name, Vec::new(), introduced_by);
        doc.save(&self.config_dir).await?;
        let snapshot = Self::snapshot_from(doc.config(), self.local_id());
        *self.snapshot.write().expect("trust snapshot lock") = snapshot;
        drop(doc);
        self.bump_revision();
        Ok(())
    }

    pub async fn accept(&self, key: &DeviceId) -> Result<PendingRequest, TrustError> {
        let request = self
            .pairing
            .take(key)
            .await
            .ok_or_else(|| TrustError::NoRequest(*key))?;
        if self.is_revoked(key) {
            return Err(TrustError::NoRequest(*key));
        }
        self.pair_inner_result(*key, &request.name, IntroducedBy::Pairing)
            .await?;
        Ok(request)
    }

    pub async fn reject(&self, key: &DeviceId) -> bool {
        self.pairing.take(key).await.is_some()
    }

    pub async fn revoke(&self, key: &DeviceId) -> Result<(), TrustError> {
        {
            let mut doc = self.doc.lock().await;
            if !doc.revoke_device(*key, &rfc3339_utc(now_unix_ms())) {
                return Err(TrustError::NotPaired(*key));
            }
            doc.save(&self.config_dir).await?;
            let snapshot = Self::snapshot_from(doc.config(), self.local_id());
            *self.snapshot.write().expect("trust snapshot lock") = snapshot;
        }
        self.pairing.drop_from(key).await;
        self.bump_revision();
        Ok(())
    }

    pub async fn store_vouches(
        self: &Arc<Self>,
        folder: FolderId,
        sender: &DeviceId,
        incoming: &[Vouch],
    ) -> Result<(), TrustError> {
        if self.store.folder_max_seq(folder).await?.is_none() {
            return Ok(());
        }
        if !sender_vouches_accepted(self, sender).await {
            return Ok(());
        }
        let current = self.store.vouches_for(folder).await?;
        let merged = merge_vouches(&current, incoming);
        let referenced = referenced_keys(self, folder).await;
        let selected = select_vouches(&referenced, &merged);
        if same_vouches(&current, &selected) {
            return Ok(());
        }
        self.store.set_vouches(folder, &selected).await?;
        self.bump_revision();
        Ok(())
    }

    pub async fn clear_vouches(&self, folder: FolderId) -> Result<u64, TrustError> {
        let removed = self.store.clear_vouches(folder).await?;
        self.bump_revision();
        Ok(removed)
    }

    pub async fn folder_vouches_for_peer(
        self: &Arc<Self>,
        folder: FolderId,
        receiver: &DeviceId,
    ) -> Result<Vec<Vouch>, TrustError> {
        let mut candidates = {
            let snapshot = self.snapshot.read().expect("trust snapshot lock");
            let mut candidates = vec![Vouch {
                device: snapshot.local,
                revoked: false,
            }];
            for key in snapshot.devices.keys() {
                candidates.push(Vouch {
                    device: *key,
                    revoked: false,
                });
            }
            for key in snapshot.revoked.iter() {
                candidates.push(Vouch {
                    device: *key,
                    revoked: true,
                });
            }
            candidates
        };
        for vouch in self.store.vouches_for(folder).await? {
            candidates.push(vouch);
        }
        candidates.retain(|vouch| vouch.device != *receiver);
        let referenced = referenced_keys(self, folder).await;
        Ok(select_vouches(&referenced, &candidates))
    }
}

fn same_vouches(a: &[Vouch], b: &[Vouch]) -> bool {
    let key = |vouches: &[Vouch]| {
        vouches
            .iter()
            .map(|vouch| (vouch.device, vouch.revoked))
            .collect::<BTreeSet<_>>()
    };
    key(a) == key(b)
}

async fn sender_vouches_accepted(trust: &Arc<TrustStore>, sender: &DeviceId) -> bool {
    trust.is_trusted(sender)
}

async fn referenced_keys(trust: &Arc<TrustStore>, folder: FolderId) -> BTreeSet<DeviceId> {
    trust
        .store
        .referenced_devices(folder)
        .await
        .unwrap_or_default()
        .into_iter()
        .collect()
}
