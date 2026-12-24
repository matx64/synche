use super::link::Link;
use super::messages::Close;
use super::transfer::STREAM_PING;
use crate::identity::now_unix_ms;
use crate::model::DeviceId;
use crate::util::sync::MutexExt;
use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::Arc;
use std::sync::{Mutex as StdMutex, MutexGuard};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Notify;
use tokio::time::{Instant, timeout};

pub const DUPLICATE_PING_WINDOW: Duration = Duration::from_secs(5);
const CLAIM_RETRIES: usize = 8;
pub const DUPLICATED_IDENTITY_ERROR: &str = "duplicated identity";

#[derive(Clone)]
struct LiveSession {
    instance: [u8; 16],
    outbound: bool,
    link: Arc<dyn Link>,
    eject: Arc<Notify>,
    eject_reason: Arc<StdMutex<Option<Close>>>,
    capabilities: Option<u64>,
}

impl LiveSession {
    fn eject_with(&self, reason: Close) {
        {
            let mut slot = self.eject_reason.locked();
            if slot.is_none() || reason == Close::NotTrusted {
                *slot = Some(reason);
            }
        }
        self.eject.notify_waiters();
    }
}

struct LiveSet {
    map: StdMutex<HashMap<DeviceId, LiveSession>>,
    ended: StdMutex<HashMap<DeviceId, i64>>,
}

impl LiveSet {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            map: StdMutex::new(HashMap::new()),
            ended: StdMutex::new(HashMap::new()),
        })
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<DeviceId, LiveSession>> {
        self.map.locked()
    }
}

pub enum Claim {
    Keeper(ClaimHandle),
    Loser(Close),
}

pub struct ClaimHandle {
    key: DeviceId,
    eject: Arc<Notify>,
    eject_reason: Arc<StdMutex<Option<Close>>>,
    live: Arc<LiveSet>,
}

impl ClaimHandle {
    pub fn note_capabilities(&self, capabilities: u64) {
        if let Some(session) = self.live.lock().get_mut(&self.key)
            && Arc::ptr_eq(&session.eject, &self.eject)
        {
            session.capabilities = Some(capabilities);
        }
    }

    pub async fn ejected(&self) -> Close {
        loop {
            let notified = self.eject.notified();
            let reason = *self.eject_reason.locked();
            if let Some(close) = reason {
                return close;
            }
            notified.await;
        }
    }
}

impl Drop for ClaimHandle {
    fn drop(&mut self) {
        let mut live = self.live.lock();
        if let Some(existing) = live.get(&self.key)
            && Arc::ptr_eq(&existing.eject, &self.eject)
        {
            live.remove(&self.key);
            self.live.ended.locked().insert(self.key, now_unix_ms());
        }
    }
}

pub struct SessionSet {
    local: DeviceId,
    ping_window: Duration,
    live: Arc<LiveSet>,
    errors: Arc<StdMutex<HashMap<DeviceId, String>>>,
    revoked: Arc<StdMutex<HashSet<DeviceId>>>,
    awaiting: StdMutex<HashSet<DeviceId>>,
}

impl SessionSet {
    pub fn new(local: DeviceId) -> Arc<Self> {
        Self::with_ping_window(local, DUPLICATE_PING_WINDOW)
    }

    pub fn with_ping_window(local: DeviceId, window: Duration) -> Arc<Self> {
        Arc::new(Self {
            local,
            ping_window: window,
            live: LiveSet::new(),
            errors: Arc::new(StdMutex::new(HashMap::new())),
            revoked: Arc::new(StdMutex::new(HashSet::new())),
            awaiting: StdMutex::new(HashSet::new()),
        })
    }

    pub fn link(&self, key: &DeviceId) -> Option<Arc<dyn Link>> {
        self.live
            .lock()
            .get(key)
            .map(|session| session.link.clone())
    }

    pub fn note_revoked(&self, key: &DeviceId) {
        self.revoked.locked().insert(*key);
        self.eject_revoked(key);
    }

    pub fn clear_revoked(&self, key: &DeviceId) {
        self.revoked.locked().remove(key);
    }

    fn is_revoked(&self, key: &DeviceId) -> bool {
        self.revoked.locked().contains(key)
    }

    fn eject_revoked(&self, key: &DeviceId) {
        let existing = self.live.lock().get(key).cloned();
        if let Some(session) = existing {
            session.eject_with(Close::NotTrusted);
        }
    }

    pub fn note_awaiting_accept(&self, key: &DeviceId, awaiting: bool) {
        let mut set = self.awaiting.locked();
        if awaiting {
            set.insert(*key);
        } else {
            set.remove(key);
        }
    }

    pub fn is_awaiting_accept(&self, key: &DeviceId) -> bool {
        self.awaiting.locked().contains(key)
    }

    pub fn is_live(&self, key: &DeviceId) -> bool {
        self.live.lock().contains_key(key)
    }

    pub fn capabilities(&self, key: &DeviceId) -> Option<u64> {
        self.live
            .lock()
            .get(key)
            .and_then(|session| session.capabilities)
    }

    pub fn ended_at(&self, key: &DeviceId) -> Option<i64> {
        self.live.ended.locked().get(key).copied()
    }

    pub fn live_keys(&self) -> Vec<DeviceId> {
        self.live.lock().keys().copied().collect()
    }

    pub fn error(&self, key: &DeviceId) -> Option<String> {
        self.errors.locked().get(key).cloned()
    }

    pub async fn claim(
        &self,
        key: &DeviceId,
        instance: [u8; 16],
        outbound: bool,
        link: Arc<dyn Link>,
        deadline: Instant,
    ) -> Claim {
        if self.is_revoked(key) {
            self.eject_revoked(key);
            return Claim::Loser(Close::NotTrusted);
        }
        let mut decision = None;
        for attempt in 0..CLAIM_RETRIES {
            if attempt > 0 && Instant::now() + self.ping_window > deadline {
                break;
            }
            decision = self
                .claim_decision(key, instance, outbound, link.clone())
                .await;
            if decision.is_some() {
                break;
            }
        }
        let decision = decision.unwrap_or(Claim::Loser(Close::Duplicate));
        if self.is_revoked(key) {
            self.eject_revoked(key);
            return Claim::Loser(Close::NotTrusted);
        }
        decision
    }

    async fn claim_decision(
        &self,
        key: &DeviceId,
        instance: [u8; 16],
        outbound: bool,
        link: Arc<dyn Link>,
    ) -> Option<Claim> {
        let existing = {
            let mut live = self.live.lock();
            match live.get(key) {
                None => {
                    let session = LiveSession {
                        instance,
                        outbound,
                        link: link.clone(),
                        eject: Arc::new(Notify::new()),
                        eject_reason: Arc::new(StdMutex::new(None)),
                        capabilities: None,
                    };
                    let handle = ClaimHandle {
                        key: *key,
                        eject: session.eject.clone(),
                        eject_reason: session.eject_reason.clone(),
                        live: self.live.clone(),
                    };
                    live.insert(*key, session);
                    self.errors.locked().remove(key);
                    return Some(Claim::Keeper(handle));
                }
                Some(existing) => existing.clone(),
            }
        };
        if existing.instance == instance {
            let alive = timeout(self.ping_window, probe_pong(&existing.link))
                .await
                .is_ok_and(|pong| pong.is_ok());
            if !alive {
                return self.replace(key, instance, outbound, link, Close::Duplicate, &existing);
            }
            if existing.outbound == outbound {
                return Some(Claim::Loser(Close::Duplicate));
            }
            let self_is_smaller = self.local.as_bytes() < key.as_bytes();
            let existing_survives = if self_is_smaller {
                existing.outbound
            } else {
                !existing.outbound
            };
            if existing_survives {
                return Some(Claim::Loser(Close::Duplicate));
            }
            self.replace(key, instance, outbound, link, Close::Duplicate, &existing)
        } else {
            let alive = timeout(self.ping_window, probe_pong(&existing.link))
                .await
                .is_ok_and(|pong| pong.is_ok());
            let dead = !alive;
            let still_same = self
                .live
                .lock()
                .get(key)
                .is_some_and(|current| Arc::ptr_eq(&current.link, &existing.link));
            if !still_same {
                return None;
            }
            if dead {
                self.replace(
                    key,
                    instance,
                    outbound,
                    link,
                    Close::DuplicateIdentity,
                    &existing,
                )
            } else {
                existing.eject_with(Close::DuplicateIdentity);
                self.errors
                    .locked()
                    .insert(*key, DUPLICATED_IDENTITY_ERROR.to_string());
                Some(Claim::Loser(Close::DuplicateIdentity))
            }
        }
    }

    fn replace(
        &self,
        key: &DeviceId,
        instance: [u8; 16],
        outbound: bool,
        link: Arc<dyn Link>,
        ejected_with: Close,
        previous: &LiveSession,
    ) -> Option<Claim> {
        let keeper = {
            let mut live = self.live.lock();
            let still_previous = live
                .get(key)
                .is_some_and(|current| Arc::ptr_eq(&current.link, &previous.link));
            if still_previous {
                let session = LiveSession {
                    instance,
                    outbound,
                    link: link.clone(),
                    eject: Arc::new(Notify::new()),
                    eject_reason: Arc::new(StdMutex::new(None)),
                    capabilities: None,
                };
                let handle = ClaimHandle {
                    key: *key,
                    eject: session.eject.clone(),
                    eject_reason: session.eject_reason.clone(),
                    live: self.live.clone(),
                };
                live.insert(*key, session);
                self.errors.locked().remove(key);
                Some(handle)
            } else {
                None
            }
        };
        let reason = if keeper.is_some() && self.is_revoked(key) {
            Close::NotTrusted
        } else {
            ejected_with
        };
        previous.eject_with(reason);
        keeper.map(Claim::Keeper)
    }
}

async fn probe_pong(link: &Arc<dyn Link>) -> io::Result<()> {
    let (mut tx, mut rx) = link.open_bi().await?;
    tx.write_all(&[STREAM_PING, 0x00]).await?;
    let mut pong = [0u8; 1];
    rx.read_exact(&mut pong).await?;
    Ok(())
}
