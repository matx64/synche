use super::place::{self, Location};
use super::worktrees::{self, WorktreeChange};
use crate::folder::pull_worker::PullWorker;
use crate::folder::{
    FolderHandle, FolderMsg, FolderOptions, FolderRegistry, FolderSpec, SpawnArgs, WallClock,
};
use crate::git::GitCapability;
use crate::identity::TrustStore;
use crate::model::DeviceId;
use crate::net::git_port::GitPeer;
use crate::net::registry::SessionSet;
use crate::store::{FolderRow, Store};
use crate::util::sync::MutexExt;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::Instant;

pub const RESTART_BACKOFF_START: Duration = Duration::from_secs(1);
pub const RESTART_BACKOFF_MAX: Duration = Duration::from_secs(60);

pub enum SupCommand {
    ReloadHome {
        path: PathBuf,
        done: oneshot::Sender<Result<(), String>>,
    },
    CreateFolder {
        location: Location,
        done: oneshot::Sender<Result<u128, String>>,
    },
    AcceptOffer {
        folder: u128,
        location: Location,
        merge_existing: bool,
        from: Option<DeviceId>,
        done: oneshot::Sender<Result<(), String>>,
    },
    DeleteFolder {
        folder: u128,
        done: oneshot::Sender<Result<(), String>>,
    },
    SetLocalWorktree {
        folder: u128,
        path: String,
        local: bool,
        done: oneshot::Sender<Result<(), String>>,
    },
    Worktree {
        change: WorktreeChange,
        done: oneshot::Sender<Result<PathBuf, String>>,
    },
}

#[derive(Clone)]
pub struct SupDeps {
    pub device: DeviceId,
    pub device_name: String,
    pub instance: [u8; 16],
    pub store: Arc<Store>,
    pub trust: Arc<TrustStore>,
    pub registry: Arc<FolderRegistry>,
    pub sessions: Arc<SessionSet>,
    pub puller: Arc<PullWorker>,
    pub holdoff: Arc<AtomicBool>,
    pub git: GitCapability,
    pub git_peer: Option<Arc<dyn GitPeer>>,
    pub clock: Arc<dyn WallClock>,
    pub start_watcher: bool,
    pub mailbox: usize,
    pub crashed: Arc<StdMutex<HashMap<u128, String>>>,
    pub own_dirs: Vec<PathBuf>,
}

impl SupDeps {
    pub async fn home(&self) -> PathBuf {
        self.trust.settings().await.home_path
    }
}

pub struct Fleet {
    handles: BTreeMap<u128, FolderHandle>,
    rows: BTreeMap<u128, FolderRow>,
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
            rows: BTreeMap::new(),
            backoff: HashMap::new(),
            restart_at: HashMap::new(),
        }
    }

    pub(super) async fn sync(&mut self, deps: &SupDeps) {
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
            self.rows.insert(row.folder_id, row.clone());
            if self.handles.contains_key(&row.folder_id)
                || self.restart_at.contains_key(&row.folder_id)
            {
                continue;
            }
            match spawn_folder_actor(deps, &self.handles, &row).await {
                Ok(handle) => {
                    tracing::info!("folder {} ({}) started", row.name, row.folder_id);
                    self.handles.insert(row.folder_id, handle);
                    self.backoff.remove(&row.folder_id);
                    deps.crashed.locked().remove(&row.folder_id);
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
            self.rows.remove(&id);
            self.backoff.remove(&id);
            self.restart_at.remove(&id);
            deps.registry.remove(id);
        }
        self.restart_at.retain(|id, _| live.contains(id));
    }

    async fn schedule_restart(&mut self, deps: &SupDeps, id: u128, reason: String) {
        let name = self.name(&id);
        tracing::warn!("folder {name} ({id}): {reason}");
        deps.crashed.locked().insert(id, "folder error".to_string());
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

    pub(super) async fn reap_and_restart(&mut self, deps: &SupDeps) {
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
            let Some(row) = self.rows.get(&id).cloned() else {
                self.backoff.remove(&id);
                continue;
            };
            match spawn_folder_actor(deps, &self.handles, &row).await {
                Ok(handle) => {
                    tracing::info!("folder {} ({id}) restarted", row.name);
                    self.handles.insert(id, handle);
                    self.backoff.remove(&id);
                    deps.crashed.locked().remove(&id);
                }
                Err(e) => {
                    self.schedule_restart(deps, id, format!("restart failed: {e}"))
                        .await;
                }
            }
        }
    }

    pub(super) async fn stop(&mut self, deps: &SupDeps, folder: u128) {
        if let Some(handle) = self.handles.remove(&folder) {
            handle.shutdown().await;
        }
        deps.registry.remove(folder);
        self.rows.remove(&folder);
        self.backoff.remove(&folder);
        self.restart_at.remove(&folder);
        deps.crashed.locked().remove(&folder);
    }

    fn name(&self, id: &u128) -> String {
        self.rows
            .get(id)
            .map(|row| row.name.clone())
            .unwrap_or_else(|| id.to_string())
    }

    pub(super) async fn shutdown(&mut self, registry: &Arc<FolderRegistry>) {
        let mut stops = tokio::task::JoinSet::new();
        for (id, handle) in std::mem::take(&mut self.handles) {
            let registry = registry.clone();
            stops.spawn(async move {
                handle.shutdown().await;
                registry.remove(id);
            });
        }
        stops.join_all().await;
        self.rows.clear();
        self.backoff.clear();
        self.restart_at.clear();
    }
}

async fn spawn_folder_actor(
    deps: &SupDeps,
    running: &BTreeMap<u128, FolderHandle>,
    row: &FolderRow,
) -> Result<FolderHandle, String> {
    let folder_id = row.folder_id;
    let root = place::root_of(&deps.store, &deps.home().await, row)
        .await
        .map_err(|e| e.to_string())?;
    let links = deps.registry.links().all();
    if let Some(message) = running
        .iter()
        .filter(|(id, _)| !place::related(&links, folder_id, **id))
        .find_map(|(_, other)| place::overlap(&root, &other.ctx.root))
    {
        return Err(message);
    }
    let shares = deps
        .store
        .shares_for(folder_id)
        .await
        .map_err(|e| e.to_string())?;
    let local = unsynced_worktrees(deps, folder_id, &root).await;
    let handle = crate::folder::spawn(SpawnArgs {
        spec: FolderSpec {
            folder_id,
            name: row.name.clone(),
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
            git: deps.git,
            ..FolderOptions::default()
        },
        mailbox: deps.mailbox,
    });
    handle.ctx.set_local_worktrees(local);
    for peer in shares {
        handle.ctx.set_shared(peer, true);
    }
    Ok(handle)
}

pub(super) async fn unsynced_worktrees(
    deps: &SupDeps,
    folder: u128,
    root: &Path,
) -> Vec<crate::util::paths::RelativePath> {
    deps.trust
        .local_worktrees()
        .await
        .into_iter()
        .filter(|(id, _)| *id == folder)
        .filter_map(|(_, path)| crate::util::paths::RelativePath::try_new(&path).ok())
        .chain(worktrees::paths_inside(&deps.registry, folder, root))
        .collect()
}

pub async fn handle_command(deps: &SupDeps, fleet: &mut Fleet, command: SupCommand) {
    match command {
        SupCommand::ReloadHome { path, done } => {
            let outcome = reload_home(deps, fleet, path).await;
            let _ = done.send(outcome);
        }
        SupCommand::CreateFolder { location, done } => {
            let outcome = create_folder(deps, fleet, &location).await;
            let _ = done.send(outcome);
        }
        SupCommand::AcceptOffer {
            folder,
            location,
            merge_existing,
            from,
            done,
        } => {
            let outcome = accept_offer(deps, fleet, folder, &location, merge_existing, from).await;
            let _ = done.send(outcome);
        }
        SupCommand::DeleteFolder { folder, done } => {
            let outcome = delete_folder(deps, fleet, folder).await;
            let _ = done.send(outcome);
        }
        SupCommand::SetLocalWorktree {
            folder,
            path,
            local,
            done,
        } => {
            let outcome = if Path::new(&path).is_absolute() {
                worktrees::set_local(deps, fleet, folder, path.into(), local).await
            } else {
                set_local_worktree(deps, fleet, folder, &path, local).await
            };
            let _ = done.send(outcome);
        }
        SupCommand::Worktree { change, done } => {
            let _ = done.send(worktrees::change(deps, fleet, change).await);
        }
    }
}

async fn set_local_worktree(
    deps: &SupDeps,
    fleet: &Fleet,
    folder: u128,
    path: &str,
    local: bool,
) -> Result<(), String> {
    let relative = crate::util::paths::RelativePath::try_new(path).map_err(|e| e.to_string())?;
    if deps.registry.get(folder).is_none() {
        return Err("folder not found".to_string());
    }
    deps.trust
        .modify_config(|doc| doc.set_local_worktree(folder, relative.as_str(), local))
        .await
        .map_err(|e| e.to_string())?;
    let Some(handle) = fleet.handles.get(&folder) else {
        return Ok(());
    };
    let paths = unsynced_worktrees(deps, folder, &handle.ctx.root).await;
    handle.ctx.set_local_worktrees(paths);
    handle.ctx.push_hints(true, []);
    let _ = handle.msgs.try_send(FolderMsg::Rescan);
    Ok(())
}

async fn reload_home(deps: &SupDeps, fleet: &mut Fleet, path: PathBuf) -> Result<(), String> {
    if !path.is_dir() {
        return Err(format!("{} is not a directory", path.display()));
    }
    fleet.shutdown(&deps.registry).await;
    fleet.sync(deps).await;
    Ok(())
}

async fn create_folder(
    deps: &SupDeps,
    fleet: &mut Fleet,
    location: &Location,
) -> Result<u128, String> {
    let place = place::resolve(deps, location).await?;
    let root = place.root;
    if matches!(location, Location::InHome(_)) {
        if root.exists() {
            return Err(format!(
                "{} already exists; give its full path to sync it as it is",
                root.display()
            ));
        }
        std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    } else if !root.is_dir() {
        return Err(format!("{} does not exist", root.display()));
    }
    let spec = FolderSpec {
        folder_id: fresh_folder_id(deps).await?,
        name: place.name,
        ignore_patterns: Vec::new(),
    };
    let check = crate::folder::marker::check_offer_target(&deps.store, &root, &spec)
        .await
        .map_err(|e| e.to_string())?;
    if matches!(check, crate::folder::marker::OfferCheck::Refused) {
        return Err(copied_marker(&root));
    }
    adopt(deps, &root, &spec, place.pinned.as_deref()).await?;
    fleet.sync(deps).await;
    Ok(spec.folder_id)
}

pub(super) fn copied_marker(root: &Path) -> String {
    format!(
        "{} is a copy of a folder that already syncs; delete the .synche directory in it first",
        root.display()
    )
}

pub(super) async fn adopt(
    deps: &SupDeps,
    root: &Path,
    spec: &FolderSpec,
    pinned: Option<&str>,
) -> Result<(), String> {
    crate::folder::marker::adopt_after_confirmation(&deps.store, root, spec, pinned)
        .await
        .map(|_| ())
        .map_err(|e| format!("Synche cannot write in {}: {e}", root.display()))
}

async fn accept_offer(
    deps: &SupDeps,
    fleet: &mut Fleet,
    folder: u128,
    location: &Location,
    merge_existing: bool,
    from: Option<DeviceId>,
) -> Result<(), String> {
    if deps
        .store
        .folder_row(folder)
        .await
        .map_err(|e| e.to_string())?
        .is_some()
    {
        return Err("this folder already syncs on this device".to_string());
    }
    let place = place::resolve(deps, location).await?;
    let root = place.root;
    let spec = FolderSpec {
        folder_id: folder,
        name: place.name,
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
            return Err(copied_marker(&root));
        }
        Err(e) => return Err(e.to_string()),
    }
    std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    deps.registry
        .links()
        .forget(&deps.store, folder)
        .await
        .map_err(|e| e.to_string())?;
    adopt(deps, &root, &spec, place.pinned.as_deref()).await?;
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
    if let Some(link) = deps.registry.links().get(folder) {
        return worktrees::set_local(deps, fleet, link.parent, link.path, true).await;
    }
    worktrees::drop_children(deps, fleet, folder).await?;
    fleet.stop(deps, folder).await;
    deps.store
        .purge_folder(folder)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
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
