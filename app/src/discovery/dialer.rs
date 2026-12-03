use super::SharedBook;
use super::book::{Candidate, Source};
use crate::identity::now_unix_ms;
use crate::model::DeviceId;
use crate::net::endpoint::{NetEndpoint, probe_connect};
use crate::net::link::IrohLink;
use crate::net::registry::SessionSet;
use crate::store::Store;
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::task::AbortHandle;
use tokio::time::{Instant, sleep_until, timeout, timeout_at};

pub const BACKOFF_START: Duration = Duration::from_secs(1);
pub const BACKOFF_MAX: Duration = Duration::from_secs(60);
pub const JITTER: f64 = 0.2;
pub const DIAL_TIMEOUT: Duration = Duration::from_secs(20);
pub const HEALTHY_SESSION: Duration = Duration::from_secs(60);
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(30);
pub const CONNECTED_GRACE: Duration = SWEEP_INTERVAL;
pub const PROBE_CONCURRENCY: usize = 4;
pub const PROBE_SWEEP_TIMEOUT: Duration = Duration::from_secs(20);
pub const WRONG_KEY_COOLDOWN: Duration = Duration::from_secs(60);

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
    Inbound {
        device: DeviceId,
        addr: Option<SocketAddr>,
    },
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

    pub fn inbound(&self, device: DeviceId, addr: Option<SocketAddr>) {
        let _ = self.tx.send(DialCommand::Inbound { device, addr });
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

enum SeenNote {
    Note {
        device: DeviceId,
        at_ms: i64,
        addr: String,
        stable: Option<String>,
    },
    ClearAddr {
        device: DeviceId,
    },
    ClearMapping {
        device: DeviceId,
    },
}

struct Ctx {
    deps: DialerDeps,
    seen_tx: mpsc::Sender<SeenNote>,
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

type DialResult = (DeviceId, Result<IrohLink, DialFailure>);

struct DialFailure {
    reason: String,
    min_wait: Option<Duration>,
}

pub async fn run(deps: DialerDeps, mut commands: mpsc::UnboundedReceiver<DialCommand>) {
    let (seen_tx, mut seen_rx) = mpsc::channel::<SeenNote>(128);
    let store = deps.store.clone();
    let writer = tokio::spawn(async move {
        while let Some(note) = seen_rx.recv().await {
            let result = match note {
                SeenNote::Note {
                    device,
                    at_ms,
                    addr,
                    stable,
                } => {
                    store
                        .note_device_seen(&device, at_ms, &addr, stable.as_deref())
                        .await
                }
                SeenNote::ClearAddr { device } => store.clear_device_addr(&device).await,
                SeenNote::ClearMapping { device } => store.clear_device_tailscale(&device).await,
            };
            if let Err(e) = result {
                tracing::warn!("could not record device_seen: {e}");
            }
        }
    });
    let mut ctx = Ctx { deps, seen_tx };
    let (result_tx, mut results) = mpsc::unbounded_channel::<DialResult>();
    let mut slots: HashMap<DeviceId, Slot> = HashMap::new();
    sync_wanted(&mut slots, &ctx.deps.wanted.borrow());
    let mut sweep = tokio::time::interval(SWEEP_INTERVAL);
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
                let Some(command) = command else { break };
                handle_command(&mut slots, &ctx, command);
            }
            changed = ctx.deps.wanted.changed() => {
                if changed.is_err() {
                    break;
                }
                sync_wanted(&mut slots, &ctx.deps.wanted.borrow_and_update());
            }
            result = results.recv() => {
                let Some((device, result)) = result else { break };
                if !handle_result(&mut slots, &ctx, device, result) {
                    break;
                }
            }
            () = async {
                match deadline {
                    Some(at) => sleep_until(at).await,
                    None => std::future::pending().await,
                }
            } => {
                dial_due(&mut slots, &ctx, &result_tx);
            }
            _ = sweep.tick() => {
                recover_stale(&mut slots, &ctx);
            }
        }
    }
    for slot in slots.values() {
        if let Phase::Dialing { abort, .. } = &slot.phase {
            abort.abort();
        }
    }
    drop(ctx);
    let _ = writer.await;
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

fn recover_stale(slots: &mut HashMap<DeviceId, Slot>, ctx: &Ctx) {
    for (device, slot) in slots.iter_mut() {
        if let Phase::Connected(since) = slot.phase
            && since.elapsed() >= CONNECTED_GRACE
            && !ctx.deps.sessions.is_live(device)
        {
            let delay = slot.backoff.take(random_unit());
            slot.phase = Phase::Waiting(Instant::now() + delay);
        }
    }
}

fn handle_command(slots: &mut HashMap<DeviceId, Slot>, ctx: &Ctx, command: DialCommand) {
    match command {
        DialCommand::Wake(device) => wake(slots, ctx, &device),
        DialCommand::WakeAll => {
            let devices: Vec<DeviceId> = slots.keys().copied().collect();
            for device in devices {
                poke(slots, &device);
            }
        }
        DialCommand::TailnetOnline(stable) => {
            let devices = ctx
                .deps
                .book
                .lock()
                .expect("address book lock")
                .devices_for_node(&stable);
            if !devices.is_empty() {
                for device in devices {
                    wake(slots, ctx, &device);
                }
                return;
            }
            let probe_worthy = ctx
                .deps
                .book
                .lock()
                .expect("address book lock")
                .is_probe_candidate(&stable);
            if !probe_worthy {
                return;
            }
            let probe_eligible: Vec<DeviceId> = {
                let book = ctx.deps.book.lock().expect("address book lock");
                slots
                    .keys()
                    .filter(|d| !book.mapped_node_online(d))
                    .copied()
                    .collect()
            };
            for device in probe_eligible {
                poke(slots, &device);
            }
        }
        DialCommand::Inbound { device, addr } => {
            if let Some(slot) = slots.get_mut(&device) {
                if let Some(addr) = addr {
                    record_seen(ctx, device, addr);
                }
                if let Phase::Dialing { abort, .. } = &slot.phase {
                    abort.abort();
                }
                slot.phase = Phase::Connected(Instant::now());
            }
        }
        DialCommand::SessionEnded(device) => {
            if let Some(slot) = slots.get_mut(&device)
                && let Phase::Connected(since) = slot.phase
            {
                if since.elapsed() >= HEALTHY_SESSION {
                    slot.backoff.reset();
                }
                let delay = slot.backoff.take(random_unit());
                slot.phase = Phase::Waiting(Instant::now() + delay);
            }
        }
    }
}

fn wake(slots: &mut HashMap<DeviceId, Slot>, ctx: &Ctx, device: &DeviceId) {
    let Some(slot) = slots.get_mut(device) else {
        return;
    };
    match &mut slot.phase {
        Phase::Waiting(at) => {
            slot.backoff.reset();
            *at = Instant::now();
        }
        Phase::Dialing { rewake, .. } => *rewake = true,
        Phase::Connected(since) => {
            if since.elapsed() >= CONNECTED_GRACE && !ctx.deps.sessions.is_live(device) {
                slot.backoff.reset();
                slot.phase = Phase::Waiting(Instant::now());
            }
        }
    }
}

fn poke(slots: &mut HashMap<DeviceId, Slot>, device: &DeviceId) {
    if let Some(slot) = slots.get_mut(device)
        && let Phase::Waiting(at) = &mut slot.phase
    {
        *at = Instant::now();
    }
}

fn record_seen(ctx: &Ctx, device: DeviceId, addr: SocketAddr) {
    let now = now_unix_ms();
    let stable = ctx
        .deps
        .book
        .lock()
        .expect("address book lock")
        .record_success(device, addr, now);
    if let Err(e) = ctx.seen_tx.try_send(SeenNote::Note {
        device,
        at_ms: now,
        addr: addr.to_string(),
        stable,
    }) {
        tracing::warn!("device_seen queue dropped a note: {e}");
    }
}

fn dial_due(
    slots: &mut HashMap<DeviceId, Slot>,
    ctx: &Ctx,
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
        if ctx.deps.sessions.is_live(device) {
            slot.phase = Phase::Connected(now);
            continue;
        }
        let candidates: Vec<Candidate> = ctx
            .deps
            .book
            .lock()
            .expect("address book lock")
            .candidates(device, now_unix_ms());
        let endpoint = ctx.deps.endpoint.clone();
        let book = ctx.deps.book.clone();
        let seen_tx = ctx.seen_tx.clone();
        let tx = results.clone();
        let device = *device;
        let task = tokio::spawn(async move {
            let result = dial_device(&endpoint, &book, &seen_tx, device, candidates).await;
            let _ = tx.send((device, result));
        });
        slot.phase = Phase::Dialing {
            abort: task.abort_handle(),
            rewake: false,
        };
    }
}

pub(crate) fn is_wrong_key(reason: &str) -> bool {
    reason.contains("invalid peer certificate") || reason.contains("UnknownIssuer")
}

struct AbortAll(Vec<tokio::task::JoinHandle<()>>);

impl Drop for AbortAll {
    fn drop(&mut self) {
        for handle in &self.0 {
            handle.abort();
        }
    }
}

async fn dial_device(
    endpoint: &Arc<NetEndpoint>,
    book: &SharedBook,
    seen_tx: &mpsc::Sender<SeenNote>,
    device: DeviceId,
    candidates: Vec<Candidate>,
) -> Result<IrohLink, DialFailure> {
    let mut clean: Option<Vec<SocketAddr>> = None;
    let failure = if candidates.is_empty() {
        DialFailure {
            reason: "no addresses and no probe candidates".to_string(),
            min_wait: None,
        }
    } else {
        let addrs: Vec<SocketAddr> = candidates.iter().map(|c| c.addr).collect();
        match main_dial(endpoint, device, &addrs).await {
            Ok(link) => return Ok(link),
            Err(reason) => {
                tracing::debug!("dial failed: {reason}");
                if is_wrong_key(&reason) {
                    book.lock()
                        .expect("address book lock")
                        .clear_success(&device);
                    let _ = seen_tx.send(SeenNote::ClearAddr { device }).await;
                    let (set, emptied) =
                        verify_candidates(book, seen_tx, device, &candidates).await;
                    clean = Some(set);
                    DialFailure {
                        reason,
                        min_wait: emptied.then_some(WRONG_KEY_COOLDOWN),
                    }
                } else {
                    DialFailure {
                        reason,
                        min_wait: None,
                    }
                }
            }
        }
    };
    if let Some(winner) = probe_sweep(book, device).await {
        return adopt_probe(endpoint, book, seen_tx, device, winner).await;
    }
    match clean {
        Some(set) if !set.is_empty() => {
            main_dial(endpoint, device, &set)
                .await
                .map_err(|reason| DialFailure {
                    reason,
                    min_wait: None,
                })
        }
        _ => Err(failure),
    }
}

async fn verify_candidates(
    book: &SharedBook,
    seen_tx: &mpsc::Sender<SeenNote>,
    device: DeviceId,
    candidates: &[Candidate],
) -> (Vec<SocketAddr>, bool) {
    let permits = Arc::new(Semaphore::new(PROBE_CONCURRENCY));
    let (tx, mut rx) = mpsc::channel::<(Candidate, bool)>(candidates.len());
    let mut tasks = Vec::new();
    for candidate in candidates.iter().cloned() {
        let permits = permits.clone();
        let tx = tx.clone();
        let addr = candidate.addr;
        tasks.push(tokio::spawn(async move {
            let _permit = permits.acquire_owned().await;
            let wrong = match probe_connect(device, addr).await {
                Ok(()) => false,
                Err(e) => is_wrong_key(&e.to_string()),
            };
            let _ = tx.send((candidate, wrong)).await;
        }));
    }
    drop(tx);
    let _abort = AbortAll(tasks);
    let deadline = Instant::now() + PROBE_SWEEP_TIMEOUT;
    let mut clean = Vec::new();
    let mut stale_mapping = false;
    loop {
        let item = timeout_at(deadline, rx.recv()).await.unwrap_or_default();
        let Some((candidate, wrong)) = item else {
            break;
        };
        if !wrong {
            clean.push(candidate.addr);
            continue;
        }
        tracing::debug!("candidate {} answered with the wrong key", candidate.addr);
        match candidate.source {
            Source::LastSuccess => {}
            Source::Static => {
                book.lock()
                    .expect("address book lock")
                    .flag_static_bad(device, candidate.addr);
            }
            Source::LanMdns => {
                book.lock()
                    .expect("address book lock")
                    .drop_lan_addr(&device, candidate.addr);
            }
            Source::Tailscale => stale_mapping = true,
        }
    }
    if stale_mapping {
        book.lock()
            .expect("address book lock")
            .unmap_device(&device);
        let _ = seen_tx.send(SeenNote::ClearMapping { device }).await;
    }
    let emptied = clean.is_empty();
    (clean, emptied)
}

async fn probe_sweep(book: &SharedBook, device: DeviceId) -> Option<(String, SocketAddr)> {
    let targets = book
        .lock()
        .expect("address book lock")
        .probe_targets(&device);
    if targets.is_empty() {
        return None;
    }
    let permits = Arc::new(Semaphore::new(PROBE_CONCURRENCY));
    let (tx, mut rx) = mpsc::channel::<(String, SocketAddr)>(targets.len());
    let mut tasks = Vec::new();
    for (stable, node_addrs) in targets {
        let permits = permits.clone();
        let tx = tx.clone();
        tasks.push(tokio::spawn(async move {
            let _permit = permits.acquire_owned().await;
            for addr in node_addrs {
                match probe_connect(device, addr).await {
                    Ok(()) => {
                        let _ = tx.send((stable.clone(), addr)).await;
                        return;
                    }
                    Err(e) => tracing::debug!("probe to {addr} failed: {e}"),
                }
            }
        }));
    }
    drop(tx);
    let _abort = AbortAll(tasks);
    timeout(PROBE_SWEEP_TIMEOUT, rx.recv()).await.ok().flatten()
}

async fn adopt_probe(
    endpoint: &Arc<NetEndpoint>,
    book: &SharedBook,
    seen_tx: &mpsc::Sender<SeenNote>,
    device: DeviceId,
    winner: (String, SocketAddr),
) -> Result<IrohLink, DialFailure> {
    let (stable, addr) = winner;
    tracing::debug!("device {device} probed to node {stable} via {addr}");
    let now = now_unix_ms();
    let _ = seen_tx
        .send(SeenNote::Note {
            device,
            at_ms: now,
            addr: addr.to_string(),
            stable: Some(stable.clone()),
        })
        .await;
    let node_addrs: Vec<SocketAddr> = {
        let mut book = book.lock().expect("address book lock");
        book.record_success(device, addr, now);
        book.node_addrs(&stable)
    };
    if node_addrs.is_empty() {
        return Err(DialFailure {
            reason: "probe succeeded but the node left the view".to_string(),
            min_wait: None,
        });
    }
    main_dial(endpoint, device, &node_addrs)
        .await
        .map_err(|reason| DialFailure {
            reason,
            min_wait: None,
        })
}

async fn main_dial(
    endpoint: &Arc<NetEndpoint>,
    device: DeviceId,
    addrs: &[SocketAddr],
) -> Result<IrohLink, String> {
    match timeout(DIAL_TIMEOUT, endpoint.connect(device, addrs)).await {
        Ok(Ok(link)) => Ok(link),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("dial timed out".to_string()),
    }
}

fn handle_result(
    slots: &mut HashMap<DeviceId, Slot>,
    ctx: &Ctx,
    device: DeviceId,
    result: Result<IrohLink, DialFailure>,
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
            match ctx.deps.out.try_send(DialedLink { device, link, addr }) {
                Ok(()) => {
                    if let Some(addr) = addr {
                        record_seen(ctx, device, addr);
                    }
                    slot.phase = Phase::Connected(Instant::now());
                    true
                }
                Err(mpsc::error::TrySendError::Full(_)) => {
                    tracing::warn!("session handoff is full; redialing later");
                    let delay = slot.backoff.take(random_unit());
                    slot.phase = Phase::Waiting(Instant::now() + delay);
                    true
                }
                Err(mpsc::error::TrySendError::Closed(_)) => false,
            }
        }
        Err(failure) => {
            tracing::debug!("dial failed: {}", failure.reason);
            let mut delay = if rewake {
                slot.backoff.reset();
                Duration::ZERO
            } else {
                slot.backoff.take(random_unit())
            };
            if let Some(min_wait) = failure.min_wait {
                delay = delay.max(min_wait);
            }
            slot.phase = Phase::Waiting(Instant::now() + delay);
            true
        }
    }
}
