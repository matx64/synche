use crate::config::{self, ConfigError};
use crate::discovery::dialer::{self, DialedLink, DialerDeps, DialerHandle};
use crate::discovery::tailscale::{LocalApi, LocalWhois, TailscaleStatus};
use crate::discovery::{Source, feed_static, load_seen, shared_book, tailscale};
use crate::folder::pull_worker::PullWorker;
use crate::folder::serve::{FolderFileServer, LocalFolderExchange, Offers};
use crate::folder::{
    FolderHandle, FolderOptions, FolderRegistry, FolderSpec, SpawnArgs, SystemClock, WallClock,
};
use crate::http::{self, HttpState, SseEvent};
use crate::identity::{
    ConnPath, DeviceKey, KeyError, TrustStore, classify_addr, fresh_instance,
    load_or_create_api_token, now_unix_ms,
};
use crate::model::DeviceId;
use crate::net::endpoint::{DEFAULT_SYNC_PORT, EndpointOptions, NetEndpoint};
use crate::net::link::Link as _;
use crate::net::messages::Close;
use crate::net::registry::SessionSet;
use crate::net::session::{SessionConfig, SessionDeps};
use crate::net::session_types::CloseSignal;
use crate::store::{Store, StoreError, StoreLimits};
use crate::util::paths::{RelativePath, device_id_text, short_id};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use thiserror::Error;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

pub const HEALTHY_RUN_MS: u64 = 10 * 60_000;
pub const RESTART_BACKOFF_START: Duration = Duration::from_secs(1);
pub const RESTART_BACKOFF_MAX: Duration = Duration::from_secs(60);
pub const SHUTDOWN_SESSION_TIMEOUT: Duration = Duration::from_secs(15);
pub const OBSERVER_TICK_MS: u64 = 1_000;
pub const CONFLICT_TICKS: u32 = 5;
pub const RESTART_TICK_MS: u64 = 500;

#[derive(Debug, Error)]
pub enum Fatal {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Key(#[from] KeyError),
    #[error("iroh endpoint bind failed: {0}")]
    Endpoint(String),
    #[error(transparent)]
    Io(#[from] io::Error),
}

#[derive(Debug, Clone, Default)]
pub struct CliPorts {
    pub http_port: Option<u16>,
    pub sync_port: Option<u16>,
    pub http_bind: Option<IpAddr>,
}

pub enum SupCommand {
    ReloadHome {
        path: PathBuf,
        done: oneshot::Sender<Result<(), String>>,
    },
    CreateFolder {
        name: String,
        done: oneshot::Sender<Result<u128, String>>,
    },
    AcceptOffer {
        folder: u128,
        name: String,
        merge_existing: bool,
        from: Option<DeviceId>,
        done: oneshot::Sender<Result<(), String>>,
    },
    DeleteFolder {
        folder: u128,
        done: oneshot::Sender<Result<(), String>>,
    },
}

#[derive(Clone)]
pub struct SupDeps {
    pub device: DeviceId,
    pub device_name: String,
    pub store: Arc<Store>,
    pub trust: Arc<TrustStore>,
    pub registry: Arc<FolderRegistry>,
    pub sessions: Arc<SessionSet>,
    pub puller: Arc<PullWorker>,
    pub holdoff: Arc<AtomicBool>,
    pub clock: Arc<dyn WallClock>,
    pub start_watcher: bool,
    pub mailbox: usize,
    pub crashed: Arc<StdMutex<HashMap<u128, String>>>,
}

impl SupDeps {
    pub async fn home(&self) -> PathBuf {
        self.trust.settings().await.home_path
    }
}

pub struct Fleet {
    handles: BTreeMap<u128, FolderHandle>,
    names: BTreeMap<u128, String>,
    backoff: HashMap<u128, Duration>,
    restart_at: HashMap<u128, Instant>,
}

impl Default for Fleet {
    fn default() -> Self {
        Self::new()
    }
}

impl Fleet {
    pub fn new() -> Self {
        Self {
            handles: BTreeMap::new(),
            names: BTreeMap::new(),
            backoff: HashMap::new(),
            restart_at: HashMap::new(),
        }
    }

    async fn sync(&mut self, deps: &SupDeps) {
        let rows = match deps.store.all_folders().await {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!("could not list folders: {e}");
                return;
            }
        };
        let mut live = HashSet::new();
        for row in rows {
            live.insert(row.folder_id);
            self.names.insert(row.folder_id, row.name.clone());
            if self.handles.contains_key(&row.folder_id)
                || self.restart_at.contains_key(&row.folder_id)
            {
                continue;
            }
            match spawn_folder_actor(deps, &row.name, row.folder_id).await {
                Ok(handle) => {
                    tracing::info!("folder {} ({}) started", row.name, row.folder_id);
                    self.handles.insert(row.folder_id, handle);
                    self.backoff.remove(&row.folder_id);
                    if let Ok(mut crashed) = deps.crashed.lock() {
                        crashed.remove(&row.folder_id);
                    }
                }
                Err(e) => {
                    self.schedule_restart(deps, row.folder_id, format!("start failed: {e}"))
                        .await;
                }
            }
        }
        for id in self.handles.keys().copied().collect::<Vec<_>>() {
            if live.contains(&id) {
                continue;
            }
            if let Some(handle) = self.handles.remove(&id) {
                handle.shutdown().await;
            }
            self.names.remove(&id);
            self.backoff.remove(&id);
            self.restart_at.remove(&id);
            deps.registry.remove(id);
        }
        self.restart_at.retain(|id, _| live.contains(id));
    }

    async fn schedule_restart(&mut self, deps: &SupDeps, id: u128, reason: String) {
        let name = self
            .names
            .get(&id)
            .cloned()
            .unwrap_or_else(|| id.to_string());
        tracing::warn!("folder {name} ({id}): {reason}");
        if let Ok(mut crashed) = deps.crashed.lock() {
            crashed.insert(id, "folder error".to_string());
        }
        let delay = self
            .backoff
            .get(&id)
            .copied()
            .unwrap_or(RESTART_BACKOFF_START)
            .saturating_mul(2)
            .min(RESTART_BACKOFF_MAX);
        self.backoff.insert(id, delay);
        self.restart_at.insert(id, Instant::now() + delay);
    }

    async fn reap_and_restart(&mut self, deps: &SupDeps) {
        let crashed_now: Vec<u128> = self
            .handles
            .iter()
            .filter(|(_, handle)| handle.join.is_finished())
            .map(|(id, _)| *id)
            .collect();
        for id in crashed_now {
            let Some(handle) = self.handles.remove(&id) else {
                continue;
            };
            let outcome = handle.join.await;
            match outcome {
                Ok(()) => {
                    tracing::info!("folder {} ({}) stopped", self.name(&id), id);
                    deps.registry.remove(id);
                    self.restart_at.remove(&id);
                }
                Err(error) => {
                    deps.registry.remove(id);
                    self.schedule_restart(deps, id, format!("actor crashed: {error}"))
                        .await;
                }
            }
        }
        let now = Instant::now();
        let due: Vec<u128> = self
            .restart_at
            .iter()
            .filter(|(_, at)| **at <= now)
            .map(|(id, _)| *id)
            .collect();
        for id in due {
            self.restart_at.remove(&id);
            let Some(name) = self.names.get(&id).cloned() else {
                self.backoff.remove(&id);
                continue;
            };
            match spawn_folder_actor(deps, &name, id).await {
                Ok(handle) => {
                    tracing::info!("folder {name} ({id}) restarted");
                    self.handles.insert(id, handle);
                    self.backoff.remove(&id);
                    if let Ok(mut crashed) = deps.crashed.lock() {
                        crashed.remove(&id);
                    }
                }
                Err(e) => {
                    self.schedule_restart(deps, id, format!("restart failed: {e}"))
                        .await;
                }
            }
        }
    }

    fn name(&self, id: &u128) -> String {
        self.names
            .get(id)
            .cloned()
            .unwrap_or_else(|| id.to_string())
    }

    async fn shutdown(&mut self, registry: &Arc<FolderRegistry>) {
        let handles = std::mem::take(&mut self.handles);
        for (id, handle) in handles {
            handle.shutdown().await;
            registry.remove(id);
        }
        self.names.clear();
        self.backoff.clear();
        self.restart_at.clear();
    }
}

async fn spawn_folder_actor(
    deps: &SupDeps,
    name: &str,
    folder_id: u128,
) -> Result<FolderHandle, String> {
    let home = deps.home().await;
    let root = home.join(name);
    let handle = crate::folder::spawn(SpawnArgs {
        spec: FolderSpec {
            folder_id,
            name: name.to_string(),
            ignore_patterns: Vec::new(),
        },
        root,
        store: deps.store.clone(),
        device: deps.device,
        trust: deps.trust.clone(),
        registry: deps.registry.clone(),
        options: FolderOptions {
            start_watcher: deps.start_watcher,
            puller: Some(deps.puller.clone()),
            clock: deps.clock.clone(),
            holdoff: deps.holdoff.clone(),
            ..FolderOptions::default()
        },
        mailbox: deps.mailbox,
    });
    let shares = deps
        .store
        .shares_for(folder_id)
        .await
        .map_err(|e| e.to_string())?;
    for peer in shares {
        handle.ctx.set_shared(peer, true);
    }
    Ok(handle)
}

pub async fn handle_command(deps: &SupDeps, fleet: &mut Fleet, command: SupCommand) {
    match command {
        SupCommand::ReloadHome { path, done } => {
            let outcome = reload_home(deps, fleet, path).await;
            let _ = done.send(outcome);
        }
        SupCommand::CreateFolder { name, done } => {
            let outcome = create_folder(deps, fleet, &name).await;
            let _ = done.send(outcome);
        }
        SupCommand::AcceptOffer {
            folder,
            name,
            merge_existing,
            from,
            done,
        } => {
            let outcome = accept_offer(deps, fleet, folder, &name, merge_existing, from).await;
            let _ = done.send(outcome);
        }
        SupCommand::DeleteFolder { folder, done } => {
            let outcome = delete_folder(deps, fleet, folder).await;
            let _ = done.send(outcome);
        }
    }
}

async fn reload_home(deps: &SupDeps, fleet: &mut Fleet, path: PathBuf) -> Result<(), String> {
    if !path.is_dir() {
        return Err(format!("{} is not a directory", path.display()));
    }
    fleet.shutdown(&deps.registry).await;
    fleet.sync(deps).await;
    Ok(())
}

async fn create_folder(deps: &SupDeps, fleet: &mut Fleet, name: &str) -> Result<u128, String> {
    let name = validate_folder_name(name)?;
    let home = deps.home().await;
    let root = home.join(&name);
    if root.exists() {
        return Err(format!(
            "{} already exists; adopt it through a folder offer",
            root.display()
        ));
    }
    std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    let spec = FolderSpec {
        folder_id: fresh_folder_id(deps).await?,
        name: name.clone(),
        ignore_patterns: Vec::new(),
    };
    match crate::folder::marker::check_offer_target(&deps.store, &root, &spec).await {
        Ok(crate::folder::marker::OfferCheck::AdoptReady) => {}
        Ok(_) => {
            return Err(format!(
                "{} cannot be adopted as a new folder",
                root.display()
            ));
        }
        Err(e) => return Err(e.to_string()),
    }
    crate::folder::marker::adopt_after_confirmation(&deps.store, &root, &spec)
        .await
        .map_err(|e| e.to_string())?;
    fleet.sync(deps).await;
    Ok(spec.folder_id)
}

async fn accept_offer(
    deps: &SupDeps,
    fleet: &mut Fleet,
    folder: u128,
    name: &str,
    merge_existing: bool,
    from: Option<DeviceId>,
) -> Result<(), String> {
    let name = validate_folder_name(name)?;
    let home = deps.home().await;
    let root = home.join(&name);
    let spec = FolderSpec {
        folder_id: folder,
        name: name.clone(),
        ignore_patterns: Vec::new(),
    };
    match crate::folder::marker::check_offer_target(&deps.store, &root, &spec).await {
        Ok(crate::folder::marker::OfferCheck::AdoptReady) => {}
        Ok(crate::folder::marker::OfferCheck::NeedsConfirmation) => {
            if !merge_existing {
                return Err("confirm_merge".to_string());
            }
        }
        Ok(crate::folder::marker::OfferCheck::Refused) => {
            return Err(format!("{} cannot adopt this folder", root.display()));
        }
        Err(e) => return Err(e.to_string()),
    }
    std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    crate::folder::marker::adopt_after_confirmation(&deps.store, &root, &spec)
        .await
        .map_err(|e| e.to_string())?;
    if let Some(peer) = from {
        deps.store
            .set_share(folder, peer, true)
            .await
            .map_err(|e| e.to_string())?;
        if let Some(ctx) = deps.registry.get(folder) {
            ctx.set_shared(peer, true);
        }
    }
    fleet.sync(deps).await;
    Ok(())
}

async fn delete_folder(deps: &SupDeps, fleet: &mut Fleet, folder: u128) -> Result<(), String> {
    let exists = deps
        .store
        .folder_row(folder)
        .await
        .map_err(|e| e.to_string())?
        .is_some();
    if !exists {
        return Err("folder not found".to_string());
    }
    if let Some(handle) = fleet.handles.remove(&folder) {
        handle.shutdown().await;
    }
    deps.registry.remove(folder);
    fleet.names.remove(&folder);
    fleet.backoff.remove(&folder);
    fleet.restart_at.remove(&folder);
    deps.store
        .purge_folder(folder)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

fn validate_folder_name(name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() || name.len() > 255 {
        return Err("folder name must be 1..255 bytes".to_string());
    }
    if name == "." || name == ".." || name.contains('/') || name.contains('\\') {
        return Err("folder name must be a single path component".to_string());
    }
    if name.starts_with('.') {
        return Err("folder name must not start with a dot".to_string());
    }
    RelativePath::try_from(name.to_string())
        .map(|_| name.to_string())
        .map_err(|_| "folder name is not a valid path component".to_string())
}

async fn fresh_folder_id(deps: &SupDeps) -> Result<u128, String> {
    for _ in 0..8 {
        let mut bytes = [0u8; 16];
        if getrandom::fill(&mut bytes).is_err() {
            return Err("entropy unavailable".to_string());
        }
        let id = u128::from_le_bytes(bytes);
        if id == 0 {
            continue;
        }
        if deps
            .store
            .folder_row(id)
            .await
            .map_err(|e| e.to_string())?
            .is_none()
        {
            return Ok(id);
        }
    }
    Err("could not pick a fresh folder id".to_string())
}

fn session_deps(
    deps: &SupDeps,
    sessions: &Arc<SessionSet>,
    exchange: &Arc<LocalFolderExchange>,
    files: &Arc<FolderFileServer>,
    close_signal: &CloseSignal,
    instance: [u8; 16],
    path: ConnPath,
) -> SessionDeps {
    SessionDeps {
        trust: deps.trust.clone(),
        store: deps.store.clone(),
        folders: exchange.clone(),
        files: files.clone(),
        sessions: sessions.clone(),
        close_signal: close_signal.clone(),
        config: SessionConfig {
            device_name: deps.device_name.clone(),
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            capabilities: 0,
            instance,
            path,
        },
    }
}

async fn run_session(
    link: Arc<dyn crate::net::link::Link>,
    remote: DeviceId,
    outbound: bool,
    session: SessionDeps,
    dialer: DialerHandle,
    sessions: Arc<SessionSet>,
    park: Option<(Option<SocketAddr>, DialerHandle)>,
) {
    if let Some((addr, dialer)) = park {
        let park_sessions = sessions.clone();
        tokio::spawn(async move {
            for _ in 0..40 {
                if park_sessions.is_live(&remote) {
                    dialer.inbound(remote, addr);
                    return;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        });
    }
    let end = crate::net::session::run(link, remote, outbound, session).await;
    if let Some(problem) = &end.problem {
        if problem.contains("control stream failed") {
            tracing::debug!("session with {remote} never opened a control stream: {problem}");
        } else {
            tracing::warn!("session with {remote} ended: {problem}");
        }
    }
    if let Some(close) = end.sent {
        tracing::debug!("closed the session with {remote} sending {close:?}");
    }
    if let Some(close) = end.received {
        tracing::debug!("peer {remote} closed the session with {close:?}");
    }
    dialer.session_ended(remote);
}

fn path_kind(candidates: &[crate::discovery::book::Candidate]) -> String {
    for candidate in candidates {
        match candidate.source {
            Source::Tailscale => return "tailscale".to_string(),
            Source::LanMdns => return "lan".to_string(),
            Source::Static => return "static".to_string(),
            Source::LastSuccess => {}
        }
    }
    "last-success".to_string()
}

async fn observe(
    deps: SupDeps,
    offers: Arc<Offers>,
    events: tokio::sync::broadcast::Sender<SseEvent>,
    book: crate::discovery::SharedBook,
    shutdown: CloseSignal,
) {
    let mut live: HashSet<DeviceId> = HashSet::new();
    let mut errors: HashMap<DeviceId, String> = HashMap::new();
    let mut pending: HashSet<DeviceId> = HashSet::new();
    let mut offered: HashSet<u128> = HashSet::new();
    let mut folder_state: HashMap<u128, (String, u64)> = HashMap::new();
    let mut folder_errors: HashMap<u128, Vec<String>> = HashMap::new();
    let mut conflicts: HashMap<u128, Vec<String>> = HashMap::new();
    let mut tick: u32 = 0;
    loop {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(OBSERVER_TICK_MS)) => {}
            _ = shutdown.wait() => return,
        }
        tick = tick.wrapping_add(1);
        let now = now_unix_ms();
        let connected: HashSet<DeviceId> = deps.sessions.live_keys().into_iter().collect();
        for device in connected.difference(&live) {
            let candidates = book
                .lock()
                .expect("address book lock")
                .candidates(device, now);
            let _ = events
                .send(SseEvent::DeviceConnected {
                    device: device_id_text(*device),
                    path: path_kind(&candidates),
                })
                .ok();
        }
        for device in live.difference(&connected) {
            let _ = events
                .send(SseEvent::DeviceDisconnected {
                    device: device_id_text(*device),
                })
                .ok();
        }
        live = connected;
        let mut watched: HashSet<DeviceId> =
            deps.trust.devices().into_iter().map(|(id, _)| id).collect();
        watched.extend(live.iter().copied());
        for device in watched {
            let Some(error) = deps.sessions.error(&device) else {
                continue;
            };
            if errors.get(&device).is_some_and(|seen| *seen == error) {
                continue;
            }
            errors.insert(device, error.clone());
            let _ = events
                .send(SseEvent::DeviceError {
                    device: device_id_text(device),
                    error,
                })
                .ok();
        }
        let requests: HashSet<DeviceId> = deps
            .trust
            .pending_requests()
            .await
            .into_iter()
            .map(|request| request.key)
            .collect();
        for device in requests.difference(&pending) {
            let name = deps
                .trust
                .device_name(device)
                .unwrap_or_else(|| "unknown".to_string());
            let _ = events
                .send(SseEvent::PairingRequested {
                    device: device_id_text(*device),
                    name,
                    short: short_id(device.as_bytes()),
                })
                .ok();
        }
        for device in pending.difference(&requests) {
            let _ = events
                .send(SseEvent::PairingResolved {
                    device: device_id_text(*device),
                })
                .ok();
        }
        pending = requests;
        for offer in offers.list() {
            if offered.insert(offer.folder_id) {
                let _ = events
                    .send(SseEvent::FolderOffered {
                        folder: format!("{:x}", offer.folder_id),
                        name: offer.name_hint,
                        from: device_id_text(offer.from),
                    })
                    .ok();
            }
        }
        for ctx in deps.registry.all() {
            let id = ctx.spec.folder_id;
            let status = ctx.status();
            let key = (status.state.kind_text().to_string(), status.epoch);
            if folder_state.get(&id) != Some(&key) {
                let counts = deps.store.folder_counts(id).await.unwrap_or_default();
                let reason = status.state.paused_reason().map(str::to_string);
                let _ = events
                    .send(SseEvent::FolderStateChanged {
                        folder: format!("{id:x}"),
                        state: key.0.clone(),
                        items: counts.items,
                        needs: counts.needs,
                        errors: counts.errors,
                        reason,
                        warning: status.warning.clone(),
                    })
                    .ok();
                folder_state.insert(id, key);
            }
            let errors_now: Vec<String> = deps
                .store
                .item_errors_for_folder(id)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|row| format!("{}: {}", row.path.as_str(), row.error))
                .collect();
            let previous = folder_errors.entry(id).or_default();
            for error in errors_now.iter() {
                if previous.contains(error) {
                    continue;
                }
                let (path, detail) = error.split_once(": ").unwrap_or((error.as_str(), ""));
                let _ = events
                    .send(SseEvent::ItemFailed {
                        folder: format!("{id:x}"),
                        path: path.to_string(),
                        error: detail.to_string(),
                    })
                    .ok();
            }
            *previous = errors_now;
            if tick.is_multiple_of(CONFLICT_TICKS) {
                update_conflict_events(&deps, id, &mut conflicts, &events).await;
            }
        }
    }
}

async fn update_conflict_events(
    deps: &SupDeps,
    folder: u128,
    conflicts: &mut HashMap<u128, Vec<String>>,
    events: &tokio::sync::broadcast::Sender<SseEvent>,
) {
    let copies: Vec<String> = deps
        .store
        .conflict_rows(folder)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|row| row.file.path.is_conflict_file())
        .map(|row| {
            let origin = row
                .file
                .path
                .conflict_origin()
                .map(|origin| origin.as_str().to_string())
                .unwrap_or_else(|| row.file.path.as_str().to_string());
            format!("{}\u{1}{}", row.file.path.as_str(), origin)
        })
        .collect();
    let known = conflicts.entry(folder).or_default();
    for copy in copies.iter() {
        if known.contains(copy) {
            continue;
        }
        let (copy_path, origin) = copy.split_once('\u{1}').unwrap_or((copy.as_str(), ""));
        let _ = events
            .send(SseEvent::ConflictDetected {
                folder: format!("{folder:x}"),
                copy_path: copy_path.to_string(),
                origin_path: origin.to_string(),
            })
            .ok();
    }
    for copy in known.iter() {
        if copies.contains(copy) {
            continue;
        }
        let (copy_path, origin) = copy.split_once('\u{1}').unwrap_or((copy.as_str(), ""));
        let _ = events
            .send(SseEvent::ConflictResolved {
                folder: format!("{folder:x}"),
                copy_path: copy_path.to_string(),
                origin_path: origin.to_string(),
            })
            .ok();
    }
    *known = copies;
}

pub fn folder_state_text(state: &crate::folder::FolderStateKind) -> String {
    let kind = state.kind_text();
    match state {
        crate::folder::FolderStateKind::Paused(reason) => format!("{kind}: {reason}"),
        _ => kind.to_string(),
    }
}

fn wanted_task(deps: SupDeps, wanted: watch::Sender<HashSet<DeviceId>>, shutdown: CloseSignal) {
    tokio::spawn(async move {
        let mut registry_changes = deps.registry.changes();
        let mut trust_changes = deps.trust.changes();
        loop {
            let mut set: HashSet<DeviceId> = HashSet::new();
            for ctx in deps.registry.all() {
                for peer in ctx.peers() {
                    if deps.trust.is_trusted(&peer) {
                        set.insert(peer);
                    }
                }
            }
            wanted.send_if_modified(|current| {
                if *current == set {
                    false
                } else {
                    *current = set;
                    true
                }
            });
            tokio::select! {
                changed = registry_changes.changed() => if changed.is_err() { return },
                changed = trust_changes.changed() => if changed.is_err() { return },
                _ = shutdown.wait() => return,
            }
        }
    });
}

fn revoked_task(deps: SupDeps, shutdown: CloseSignal) {
    tokio::spawn(async move {
        let mut known = deps.trust.revoked_keys();
        for key in &known {
            deps.sessions.note_revoked(key);
        }
        let mut trust_changes = deps.trust.changes();
        loop {
            tokio::select! {
                changed = trust_changes.changed() => if changed.is_err() { return },
                _ = shutdown.wait() => return,
            }
            let revoked = deps.trust.revoked_keys();
            for key in revoked.difference(&known) {
                tracing::info!("revoked {key}; closing its sessions and shares");
                deps.sessions.note_revoked(key);
                for ctx in deps.registry.all() {
                    if ctx.shared(key) {
                        let _ = deps.store.set_share(ctx.spec.folder_id, *key, false).await;
                        ctx.set_shared(*key, false);
                    }
                }
            }
            for key in known.difference(&revoked) {
                deps.sessions.clear_revoked(key);
            }
            known = revoked;
        }
    });
}

fn holdoff_task(store: Arc<Store>, holdoff: Arc<AtomicBool>, shutdown: CloseSignal) {
    let wait = store.authoring_hold_off();
    if wait <= 0 {
        return;
    }
    holdoff.store(true, Ordering::SeqCst);
    tracing::warn!("the last shutdown was unclean; authoring is held off for another {wait}ms");
    tokio::spawn(async move {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(wait as u64)) => {}
            _ = shutdown.wait() => return,
        }
        holdoff.store(false, Ordering::SeqCst);
    });
}

fn healthy_task(store: Arc<Store>, shutdown: CloseSignal) {
    tokio::spawn(async move {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(HEALTHY_RUN_MS)) => {}
            _ = shutdown.wait() => return,
        }
        if let Err(e) = store.mark_healthy().await {
            tracing::warn!("could not mark the run healthy: {e}");
        }
    });
}

struct SessionHandleBundle {
    dialer: DialerHandle,
    sessions: Arc<SessionSet>,
}

async fn accept_loop(
    endpoint: Arc<NetEndpoint>,
    deps: SupDeps,
    exchange: Arc<LocalFolderExchange>,
    files: Arc<FolderFileServer>,
    close_signal: CloseSignal,
    handles: SessionHandleBundle,
    instance: [u8; 16],
) {
    loop {
        let handshake = tokio::select! {
            incoming = endpoint.next_connection() => incoming,
            _ = close_signal.wait() => return,
        };
        let Some(handshake) = handshake else {
            return;
        };
        let link = match handshake {
            Ok(link) => Arc::new(link),
            Err(e) => {
                tracing::debug!("incoming handshake failed: {e}");
                continue;
            }
        };
        let remote = match link.remote_id() {
            Ok(remote) => remote,
            Err(e) => {
                tracing::debug!("incoming connection without a usable peer id: {e}");
                link.close();
                continue;
            }
        };
        let addr = link.selected_addr();
        let session = session_deps(
            &deps,
            &handles.sessions,
            &exchange,
            &files,
            &close_signal,
            instance,
            addr.map(classify_addr).unwrap_or(ConnPath::Unknown),
        );
        spawn_session(
            &handles,
            link,
            remote,
            false,
            session,
            Some((addr, handles.dialer.clone())),
        );
    }
}

fn spawn_session(
    handles: &SessionHandleBundle,
    link: Arc<dyn crate::net::link::Link>,
    remote: DeviceId,
    outbound: bool,
    session: SessionDeps,
    park: Option<(Option<SocketAddr>, DialerHandle)>,
) {
    tokio::spawn(run_session(
        link,
        remote,
        outbound,
        session,
        handles.dialer.clone(),
        handles.sessions.clone(),
        park,
    ));
}

async fn dial_links_task(
    mut link_rx: mpsc::Receiver<DialedLink>,
    deps: SupDeps,
    exchange: Arc<LocalFolderExchange>,
    files: Arc<FolderFileServer>,
    close_signal: CloseSignal,
    handles: SessionHandleBundle,
    instance: [u8; 16],
) {
    while let Some(dialed) = link_rx.recv().await {
        let session = session_deps(
            &deps,
            &handles.sessions,
            &exchange,
            &files,
            &close_signal,
            instance,
            dialed.addr.map(classify_addr).unwrap_or(ConnPath::Unknown),
        );
        spawn_session(
            &handles,
            Arc::new(dialed.link),
            dialed.device,
            true,
            session,
            None,
        );
    }
}

async fn signal_watcher(close_signal: CloseSignal) {
    use tokio::signal;
    #[cfg(unix)]
    {
        let mut term = signal::unix::signal(signal::unix::SignalKind::terminate())
            .expect("SIGTERM handler installs");
        tokio::select! {
            _ = signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = signal::ctrl_c().await;
    }
    tracing::info!("shutting down");
    close_signal.signal(Close::Shutdown);
}

fn hostname() -> String {
    hostname::get()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "synche".to_string())
}

pub async fn run(dirs: crate::util::dirs::SyncheDirs, ports: CliPorts) -> Result<(), Fatal> {
    let load = config::load(dirs.config_dir()).await?;
    for warning in &load.warnings {
        tracing::warn!("{warning}");
    }
    for name in &load.legacy_folders {
        tracing::warn!("0.0.x directory {name:?} is no longer synced; add folders through the API");
    }
    let config = load.doc.config().clone();
    let key = DeviceKey::load_or_create(dirs.data_dir()).await?;
    let token = load_or_create_api_token(dirs.data_dir()).await?;
    let store = Arc::new(
        Store::open(
            dirs.data_dir(),
            key.id(),
            Arc::new(key.clone()),
            now_unix_ms(),
            StoreLimits::default(),
        )
        .await?,
    );
    let device_name = hostname();
    let sync_port = ports
        .sync_port
        .or(config.sync_port)
        .unwrap_or(DEFAULT_SYNC_PORT);
    let book = shared_book(sync_port);
    let whois = Arc::new(LocalWhois {
        book: book.clone(),
        api: LocalApi::default(),
    });
    let trust = TrustStore::new(
        load.doc,
        dirs.config_dir().to_path_buf(),
        key.id(),
        store.clone(),
        whois,
    );
    let sessions = SessionSet::new(key.id());
    let registry = FolderRegistry::new();
    let offers = Arc::new(Offers::default());
    let puller = PullWorker::new(store.clone(), registry.clone(), sessions.clone());
    let clock: Arc<dyn WallClock> = Arc::new(SystemClock);
    let exchange = Arc::new(LocalFolderExchange {
        registry: registry.clone(),
        store: store.clone(),
        trust: trust.clone(),
        offers: offers.clone(),
        clock: clock.clone(),
    });
    let files = Arc::new(FolderFileServer {
        store: store.clone(),
        registry: registry.clone(),
    });
    let close_signal = CloseSignal::default();
    let lan_name = config.lan_discovery.then_some(device_name.clone());
    let endpoint = Arc::new(
        NetEndpoint::bind_with(
            &key,
            &EndpointOptions {
                port: sync_port,
                relays: config.relays.clone(),
                lan_device_name: lan_name,
            },
        )
        .await
        .map_err(|e| Fatal::Endpoint(e.to_string()))?,
    );
    let sync_ports = endpoint.local_ports();
    let (dialer_handle, dial_commands) = dialer::channel();
    if let Some(lan_events) = endpoint.take_lan_events().await {
        tokio::spawn(crate::discovery::lan::run(
            lan_events,
            key.id(),
            book.clone(),
            dialer_handle.clone(),
        ));
    }
    let static_feed = feed_static(&book, &config.devices);
    for rejected in &static_feed.rejected {
        tracing::warn!("static peer address rejected: {rejected}");
    }
    for over in &static_feed.over_cap {
        tracing::warn!("static peer addresses over the cap: {over}");
    }
    if let Err(e) = load_seen(&book, &store).await {
        tracing::warn!("could not load the seen devices: {e}");
    }
    let (tailscale_tx, tailscale_rx) = watch::channel(TailscaleStatus::Starting);
    tokio::spawn(tailscale::run(
        LocalApi::default(),
        book.clone(),
        dialer_handle.clone(),
        tailscale_tx,
    ));
    let (wanted_tx, wanted_rx) = watch::channel(HashSet::new());
    let (link_tx, link_rx) = mpsc::channel::<DialedLink>(4);
    let dialer_task = tokio::spawn(dialer::run(
        DialerDeps {
            endpoint: endpoint.clone(),
            book: book.clone(),
            sessions: sessions.clone(),
            store: store.clone(),
            wanted: wanted_rx,
            out: link_tx,
        },
        dial_commands,
    ));
    let crashed = Arc::new(StdMutex::new(HashMap::new()));
    let deps = SupDeps {
        device: key.id(),
        device_name: device_name.clone(),
        store: store.clone(),
        trust: trust.clone(),
        registry: registry.clone(),
        sessions: sessions.clone(),
        puller: puller.clone(),
        holdoff: Arc::new(AtomicBool::new(false)),
        clock: clock.clone(),
        start_watcher: true,
        mailbox: 128,
        crashed: crashed.clone(),
    };
    holdoff_task(store.clone(), deps.holdoff.clone(), close_signal.clone());
    healthy_task(store.clone(), close_signal.clone());
    wanted_task(deps.clone(), wanted_tx, close_signal.clone());
    revoked_task(deps.clone(), close_signal.clone());
    let (events_tx, _events_rx) = http::sse::channel();
    let (command_tx, mut command_rx) = mpsc::channel::<SupCommand>(32);
    let http_port = ports
        .http_port
        .or(config.http_port)
        .unwrap_or(http::DEFAULT_HTTP_PORT);
    let http_bind = ports
        .http_bind
        .or(config.http_bind)
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let state = Arc::new(HttpState {
        device: key.id(),
        device_name: device_name.clone(),
        store: store.clone(),
        trust: trust.clone(),
        registry: registry.clone(),
        sessions: sessions.clone(),
        offers: offers.clone(),
        events: events_tx.clone(),
        control: command_tx,
        auth: http::auth::Auth::new(token),
        tailscale: tailscale_rx,
        book: book.clone(),
        sync_ports,
        http_port,
        clock: clock.clone(),
        crashed: crashed.clone(),
    });
    let listener = http::server::bind(http_bind, http_port).await?;
    let bound = listener.local_addr()?;
    let mut http_task = tokio::spawn(http::server::serve(listener, state));
    if !bound.ip().is_loopback() {
        tracing::warn!("HTTP server bound to non-loopback {bound}: the API has no authentication");
    }
    let url_host = if bound.ip().is_unspecified() {
        "localhost".to_string()
    } else {
        bound.ip().to_string()
    };
    tracing::info!("Web GUI: http://{url_host}:{}", bound.port());
    tracing::info!("device {} ({})", device_name, short_id(key.id().as_bytes()));

    let mut fleet = Fleet::new();
    fleet.sync(&deps).await;
    let handles = SessionHandleBundle {
        dialer: dialer_handle.clone(),
        sessions: sessions.clone(),
    };
    tokio::spawn(accept_loop(
        endpoint.clone(),
        deps.clone(),
        exchange.clone(),
        files.clone(),
        close_signal.clone(),
        handles,
        fresh_instance(),
    ));
    let handles = SessionHandleBundle {
        dialer: dialer_handle.clone(),
        sessions: sessions.clone(),
    };
    tokio::spawn(dial_links_task(
        link_rx,
        deps.clone(),
        exchange.clone(),
        files.clone(),
        close_signal.clone(),
        handles,
        fresh_instance(),
    ));
    tokio::spawn(observe(
        deps.clone(),
        offers.clone(),
        events_tx,
        book.clone(),
        close_signal.clone(),
    ));
    tokio::spawn(signal_watcher(close_signal.clone()));

    let mut restart_tick = tokio::time::interval(Duration::from_millis(RESTART_TICK_MS));
    let outcome: Result<(), Fatal> = loop {
        tokio::select! {
            command = command_rx.recv() => {
                match command {
                    Some(command) => handle_command(&deps, &mut fleet, command).await,
                    None => break Err(Fatal::Io(io::Error::other("the HTTP server stopped"))),
                }
            }
            _ = close_signal.wait() => break Ok(()),
            http_done = &mut http_task => {
                match http_done {
                    Ok(Ok(())) => break Err(Fatal::Io(io::Error::other("the HTTP server stopped"))),
                    Ok(Err(e)) => break Err(Fatal::Io(e)),
                    Err(e) => break Err(Fatal::Io(io::Error::other(e.to_string()))),
                }
            }
            _ = restart_tick.tick() => fleet.reap_and_restart(&deps).await,
        }
    };
    close_signal.signal(Close::Shutdown);
    endpoint.close().await;
    dialer_task.abort();
    let _ = tokio::time::timeout(SHUTDOWN_SESSION_TIMEOUT, async {
        while !sessions.live_keys().is_empty() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    fleet.shutdown(&registry).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        while puller.pending() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    if let Err(e) = store.shutdown_clean().await {
        tracing::warn!("clean shutdown mark failed: {e}");
    }
    store.close().await;
    outcome
}
