use super::SharedBook;
use crate::identity::now_unix_ms;
use crate::model::DeviceId;
use crate::net::endpoint::NetEndpoint;
use crate::net::link::IrohLink;
use crate::net::registry::SessionSet;
use crate::store::Store;
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio::task::AbortHandle;
use tokio::time::{Instant, sleep_until, timeout};

pub const BACKOFF_START: Duration = Duration::from_secs(1);
pub const BACKOFF_MAX: Duration = Duration::from_secs(60);
pub const JITTER: f64 = 0.2;
pub const DIAL_TIMEOUT: Duration = Duration::from_secs(20);
pub const HEALTHY_SESSION: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy)]
pub struct Backoff {
    next: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            next: BACKOFF_START,
        }
    }
}

impl Backoff {
    pub fn reset(&mut self) {
        self.next = BACKOFF_START;
    }

    pub fn take(&mut self, unit: f64) -> Duration {
        let base = self.next;
        self.next = (base * 2).min(BACKOFF_MAX);
        base.mul_f64(1.0 - JITTER + 2.0 * JITTER * unit.clamp(0.0, 1.0))
    }
}

fn random_unit() -> f64 {
    let mut bytes = [0u8; 4];
    match getrandom::fill(&mut bytes) {
        Ok(()) => f64::from(u32::from_le_bytes(bytes)) / (f64::from(u32::MAX) + 1.0),
        Err(_) => 0.5,
    }
}

#[derive(Debug)]
pub enum DialCommand {
    Wake(DeviceId),
    WakeAll,
    TailnetOnline(String),
    Inbound(DeviceId),
    SessionEnded(DeviceId),
}

#[derive(Debug, Clone)]
pub struct DialerHandle {
    tx: mpsc::UnboundedSender<DialCommand>,
}

impl DialerHandle {
    pub fn wake(&self, device: DeviceId) {
        let _ = self.tx.send(DialCommand::Wake(device));
    }

    pub fn wake_all(&self) {
        let _ = self.tx.send(DialCommand::WakeAll);
    }

    pub fn tailnet_online(&self, stable_id: String) {
        let _ = self.tx.send(DialCommand::TailnetOnline(stable_id));
    }

    pub fn inbound(&self, device: DeviceId) {
        let _ = self.tx.send(DialCommand::Inbound(device));
    }

    pub fn session_ended(&self, device: DeviceId) {
        let _ = self.tx.send(DialCommand::SessionEnded(device));
    }
}

pub fn channel() -> (DialerHandle, mpsc::UnboundedReceiver<DialCommand>) {
    let (tx, rx) = mpsc::unbounded_channel();
    (DialerHandle { tx }, rx)
}

pub struct DialedLink {
    pub device: DeviceId,
    pub link: IrohLink,
    pub addr: Option<SocketAddr>,
}

pub struct DialerDeps {
    pub endpoint: Arc<NetEndpoint>,
    pub book: SharedBook,
    pub sessions: Arc<SessionSet>,
    pub store: Arc<Store>,
    pub wanted: watch::Receiver<HashSet<DeviceId>>,
    pub out: mpsc::Sender<DialedLink>,
}

enum Phase {
    Waiting(Instant),
    Dialing { abort: AbortHandle, rewake: bool },
    Connected(Instant),
}

struct Slot {
    backoff: Backoff,
    phase: Phase,
}

impl Slot {
    fn due_now() -> Self {
        Self {
            backoff: Backoff::default(),
            phase: Phase::Waiting(Instant::now()),
        }
    }
}

type DialResult = (DeviceId, Result<IrohLink, String>);

pub async fn run(mut deps: DialerDeps, mut commands: mpsc::UnboundedReceiver<DialCommand>) {
    let (result_tx, mut results) = mpsc::unbounded_channel::<DialResult>();
    let mut slots: HashMap<DeviceId, Slot> = HashMap::new();
    sync_wanted(&mut slots, &deps.wanted.borrow());
    loop {
        let deadline = slots
            .values()
            .filter_map(|s| match s.phase {
                Phase::Waiting(at) => Some(at),
                _ => None,
            })
            .min();
        tokio::select! {
            command = commands.recv() => {
                let Some(command) = command else { return };
                handle_command(&mut slots, &deps, command);
            }
            changed = deps.wanted.changed() => {
                if changed.is_err() {
                    return;
                }
                sync_wanted(&mut slots, &deps.wanted.borrow_and_update());
            }
            result = results.recv() => {
                let Some((device, result)) = result else { return };
                if !handle_result(&mut slots, &deps, device, result).await {
                    return;
                }
            }
            () = async {
                match deadline {
                    Some(at) => sleep_until(at).await,
                    None => std::future::pending().await,
                }
            } => {
                dial_due(&mut slots, &deps, &result_tx);
            }
        }
    }
}

fn sync_wanted(slots: &mut HashMap<DeviceId, Slot>, wanted: &HashSet<DeviceId>) {
    slots.retain(|device, slot| {
        let keep = wanted.contains(device);
        if !keep && let Phase::Dialing { abort, .. } = &slot.phase {
            abort.abort();
        }
        keep
    });
    for device in wanted {
        slots.entry(*device).or_insert_with(Slot::due_now);
    }
}

fn handle_command(slots: &mut HashMap<DeviceId, Slot>, deps: &DialerDeps, command: DialCommand) {
    match command {
        DialCommand::Wake(device) => wake(slots, &device),
        DialCommand::WakeAll => {
            let devices: Vec<DeviceId> = slots.keys().copied().collect();
            for device in devices {
                wake(slots, &device);
            }
        }
        DialCommand::TailnetOnline(stable) => {
            let mapped = deps
                .book
                .lock()
                .expect("address book lock")
                .device_for_node(&stable);
            match mapped {
                Some(device) => wake(slots, &device),
                None => {
                    let unmapped: Vec<DeviceId> = {
                        let book = deps.book.lock().expect("address book lock");
                        slots
                            .keys()
                            .filter(|d| !book.is_mapped(d))
                            .copied()
                            .collect()
                    };
                    for device in unmapped {
                        wake(slots, &device);
                    }
                }
            }
        }
        DialCommand::Inbound(device) => {
            if let Some(slot) = slots.get_mut(&device) {
                if let Phase::Dialing { abort, .. } = &slot.phase {
                    abort.abort();
                }
                slot.phase = Phase::Connected(Instant::now());
            }
        }
        DialCommand::SessionEnded(device) => {
            if let Some(slot) = slots.get_mut(&device) {
                if let Phase::Connected(since) = slot.phase
                    && since.elapsed() >= HEALTHY_SESSION
                {
                    slot.backoff.reset();
                }
                let delay = slot.backoff.take(random_unit());
                slot.phase = Phase::Waiting(Instant::now() + delay);
            }
        }
    }
}

fn wake(slots: &mut HashMap<DeviceId, Slot>, device: &DeviceId) {
    let Some(slot) = slots.get_mut(device) else {
        return;
    };
    match &mut slot.phase {
        Phase::Waiting(at) => {
            slot.backoff.reset();
            *at = Instant::now();
        }
        Phase::Dialing { rewake, .. } => *rewake = true,
        Phase::Connected(_) => {}
    }
}

fn dial_due(
    slots: &mut HashMap<DeviceId, Slot>,
    deps: &DialerDeps,
    results: &mpsc::UnboundedSender<DialResult>,
) {
    let now = Instant::now();
    for (device, slot) in slots.iter_mut() {
        let Phase::Waiting(at) = slot.phase else {
            continue;
        };
        if at > now {
            continue;
        }
        if deps.sessions.is_live(device) {
            slot.phase = Phase::Connected(now);
            continue;
        }
        let addrs: Vec<SocketAddr> = deps
            .book
            .lock()
            .expect("address book lock")
            .candidates(device, now_unix_ms())
            .into_iter()
            .map(|c| c.addr)
            .collect();
        let endpoint = deps.endpoint.clone();
        let tx = results.clone();
        let device = *device;
        let task = tokio::spawn(async move {
            let result = match timeout(DIAL_TIMEOUT, endpoint.connect(device, &addrs)).await {
                Ok(Ok(link)) => Ok(link),
                Ok(Err(e)) => Err(e.to_string()),
                Err(_) => Err("dial timed out".to_string()),
            };
            let _ = tx.send((device, result));
        });
        slot.phase = Phase::Dialing {
            abort: task.abort_handle(),
            rewake: false,
        };
    }
}

async fn handle_result(
    slots: &mut HashMap<DeviceId, Slot>,
    deps: &DialerDeps,
    device: DeviceId,
    result: Result<IrohLink, String>,
) -> bool {
    let Some(slot) = slots.get_mut(&device) else {
        return true;
    };
    let rewake = match &slot.phase {
        Phase::Dialing { rewake, .. } => *rewake,
        _ => return true,
    };
    match result {
        Ok(link) => {
            let addr = link.selected_addr();
            if let Some(addr) = addr {
                let now = now_unix_ms();
                let stable = deps
                    .book
                    .lock()
                    .expect("address book lock")
                    .record_success(device, addr, now);
                if let Err(e) = deps
                    .store
                    .note_device_seen(&device, now, &addr.to_string(), stable.as_deref())
                    .await
                {
                    tracing::warn!("could not record device_seen: {e}");
                }
            }
            slot.phase = Phase::Connected(Instant::now());
            deps.out
                .send(DialedLink { device, link, addr })
                .await
                .is_ok()
        }
        Err(reason) => {
            tracing::debug!("dial failed: {reason}");
            if rewake {
                slot.backoff.reset();
                slot.phase = Phase::Waiting(Instant::now());
            } else {
                let delay = slot.backoff.take(random_unit());
                slot.phase = Phase::Waiting(Instant::now() + delay);
            }
            true
        }
    }
}
