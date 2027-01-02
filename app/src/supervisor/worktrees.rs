use super::fleet::{Fleet, SupCommand, SupDeps};
use super::place;
use crate::folder::links::{Link, LinkState};
use crate::folder::marker::{self, MARKER_DIR, Marker, OfferCheck, random_u128};
use crate::folder::{FolderRegistry, FolderSpec, Offers};
use crate::git::service::WorktreeHost;
use crate::model::FolderId;
use crate::store::FolderRow;
use crate::util::paths::RelativePath;
use async_trait::async_trait;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

pub enum WorktreeChange {
    Spot { repo: String, name: String },
    Adopt(Link),
    Relocate(FolderId, PathBuf),
    Retire(FolderId),
    Forget(FolderId),
}

pub(super) struct FleetHost {
    pub commands: mpsc::Sender<SupCommand>,
    pub offers: Arc<Offers>,
}

impl FleetHost {
    async fn ask(&self, change: WorktreeChange) -> Result<PathBuf, String> {
        let stopped = || "Synche is shutting down".to_string();
        let (done, answer) = oneshot::channel();
        self.commands
            .send(SupCommand::Worktree { change, done })
            .await
            .map_err(|_| stopped())?;
        answer.await.map_err(|_| stopped())?
    }
}

#[async_trait]
impl WorktreeHost for FleetHost {
    fn offered(&self, folder: FolderId) -> bool {
        self.offers
            .list()
            .iter()
            .any(|offer| offer.folder_id == folder)
    }

    async fn spot(&self, repo: &str, name: &str) -> Result<PathBuf, String> {
        let (repo, name) = (repo.to_string(), name.to_string());
        self.ask(WorktreeChange::Spot { repo, name }).await
    }

    async fn adopt(&self, link: Link) -> Result<(), String> {
        self.ask(WorktreeChange::Adopt(link)).await.map(|_| ())
    }

    async fn relocate(&self, folder: FolderId, path: PathBuf) -> Result<(), String> {
        self.ask(WorktreeChange::Relocate(folder, path))
            .await
            .map(|_| ())
    }

    async fn retire(&self, folder: FolderId) -> Result<(), String> {
        self.ask(WorktreeChange::Retire(folder)).await.map(|_| ())
    }

    async fn forget(&self, folder: FolderId) -> Result<(), String> {
        self.ask(WorktreeChange::Forget(folder)).await.map(|_| ())
    }
}

pub(super) async fn change(
    deps: &SupDeps,
    fleet: &mut Fleet,
    change: WorktreeChange,
) -> Result<PathBuf, String> {
    match change {
        WorktreeChange::Spot { repo, name } => place::worktree_spot(deps, &repo, &name).await,
        WorktreeChange::Adopt(link) => {
            let path = link.path.clone();
            adopt(deps, fleet, link).await.map(|()| path)
        }
        WorktreeChange::Relocate(folder, path) => {
            let link = linked(deps, folder)?;
            let text = path.to_str().ok_or("the path is not valid Unicode")?;
            fleet.stop(deps, folder).await;
            let moved = Link {
                path: path.clone(),
                ..link
            };
            repin(deps, &moved, text, false).await?;
            save(deps, moved).await?;
            fleet.sync(deps).await;
            Ok(path)
        }
        WorktreeChange::Retire(folder) => retire(deps, fleet, linked(deps, folder)?).await,
        WorktreeChange::Forget(folder) => {
            let ghost = ghost(deps, folder)?;
            if holds_files(&ghost) {
                return Err("another device still has files in it".to_string());
            }
            fleet.stop(deps, folder).await;
            deps.store
                .purge_folder(folder)
                .await
                .map_err(|e| e.to_string())?;
            fleet.sync(deps).await;
            let _ = std::fs::remove_dir_all(&ghost);
            Ok(ghost)
        }
    }
}

fn linked(deps: &SupDeps, folder: FolderId) -> Result<Link, String> {
    deps.registry
        .links()
        .get(folder)
        .ok_or_else(|| "not a worktree".to_string())
}

async fn save(deps: &SupDeps, link: Link) -> Result<(), String> {
    deps.registry
        .links()
        .save(&deps.store, link)
        .await
        .map_err(|e| e.to_string())
}

async fn row(deps: &SupDeps, folder: FolderId) -> Result<Option<FolderRow>, String> {
    deps.store
        .folder_row(folder)
        .await
        .map_err(|e| e.to_string())
}

fn ghost(deps: &SupDeps, folder: FolderId) -> Result<PathBuf, String> {
    let data = deps.own_dirs.first().ok_or("no data directory")?;
    Ok(data.join("removed-worktrees").join(format!("{folder:x}")))
}

fn holds_files(ghost: &Path) -> bool {
    std::fs::read_dir(ghost).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|entry| entry.file_name() != MARKER_DIR)
    })
}

async fn adopt(deps: &SupDeps, fleet: &mut Fleet, link: Link) -> Result<(), String> {
    if row(deps, link.parent).await?.is_none() {
        return Err("its repository's folder no longer syncs".to_string());
    }
    if row(deps, link.folder).await?.is_none() {
        place::check_worktree(deps, &link).await?;
        let spec = FolderSpec {
            folder_id: link.folder,
            name: link
                .path
                .file_name()
                .map(|leaf| leaf.to_string_lossy().into_owned())
                .unwrap_or_default(),
            ignore_patterns: Vec::new(),
        };
        let check = marker::check_offer_target(&deps.store, &link.path, &spec)
            .await
            .map_err(|e| e.to_string())?;
        if matches!(check, OfferCheck::Refused) {
            return Err(super::fleet::copied_marker(&link.path));
        }
        let path = link.path.to_str().ok_or("the path is not valid Unicode")?;
        save(deps, link.clone()).await?;
        exclude_from_parent(deps, link.parent).await;
        super::fleet::adopt(deps, &link.path, &spec, Some(path)).await?;
        for peer in deps
            .store
            .shares_for(link.parent)
            .await
            .map_err(|e| e.to_string())?
        {
            deps.store
                .set_share(link.folder, peer, true)
                .await
                .map_err(|e| e.to_string())?;
        }
    }
    fleet.sync(deps).await;
    Ok(())
}

async fn repin(deps: &SupDeps, link: &Link, path: &str, fresh: bool) -> Result<(), String> {
    let text = |e: crate::store::StoreError| e.to_string();
    let mut tx = deps
        .store
        .begin_folder_tx(link.folder)
        .await
        .map_err(text)?;
    tx.set_folder_root(Some(path)).await.map_err(text)?;
    tx.save_worktree_link(link).await.map_err(text)?;
    if fresh {
        tx.set_folder_flags(false, Some(0), None, None)
            .await
            .map_err(text)?;
        tx.set_folder_state("scanning").await.map_err(text)?;
    }
    tx.commit().await.map_err(text)
}

async fn retire(deps: &SupDeps, fleet: &mut Fleet, link: Link) -> Result<PathBuf, String> {
    let ghost = ghost(deps, link.folder)?;
    let link = Link {
        state: LinkState::Removed,
        ..link
    };
    fleet.stop(deps, link.folder).await;
    if let Some(row) = row(deps, link.folder).await? {
        std::fs::create_dir_all(&ghost).map_err(|e| e.to_string())?;
        marker::write(
            &ghost,
            &Marker::new(link.folder, row.adoption_id, row.generation),
        )
        .map_err(|e| e.to_string())?;
        let path = ghost.to_str().ok_or("the path is not valid Unicode")?;
        repin(deps, &link, path, true).await?;
    }
    save(deps, link).await?;
    fleet.sync(deps).await;
    Ok(ghost)
}

pub(super) fn paths_inside(
    registry: &FolderRegistry,
    parent: FolderId,
    root: &Path,
) -> Vec<RelativePath> {
    let root = crate::util::paths::real_path(root).unwrap_or_else(|_| root.to_path_buf());
    registry
        .links()
        .all()
        .into_iter()
        .filter(|link| link.parent == parent && link.state != LinkState::Removed)
        .filter_map(|link| {
            let rest = link.path.strip_prefix(&root).ok()?;
            RelativePath::from_disk(rest).ok()
        })
        .collect()
}

async fn exclude_from_parent(deps: &SupDeps, parent: FolderId) {
    if let Some(ctx) = deps.registry.get(parent) {
        let paths = super::fleet::unsynced_worktrees(deps, parent, &ctx.root).await;
        ctx.set_local_worktrees(paths);
    }
}

pub(super) async fn set_local(
    deps: &SupDeps,
    fleet: &mut Fleet,
    parent: FolderId,
    path: PathBuf,
    local: bool,
) -> Result<(), String> {
    let known = deps.registry.links().all().into_iter().find(|link| {
        link.parent == parent && link.path == path && link.state != LinkState::Removed
    });
    let link = match known {
        Some(link) => link,
        None => {
            let ctx = deps.registry.get(parent).ok_or("folder not found")?;
            let repo = ctx
                .git_worktrees()
                .into_iter()
                .find(|(_, views)| views.iter().any(|view| Path::new(&view.path) == path))
                .map(|(repo, _)| repo)
                .ok_or("no such worktree")?;
            Link {
                folder: random_u128().ok_or("entropy unavailable")?,
                parent,
                repo,
                path,
                state: LinkState::Local,
                changed_at: 0,
            }
        }
    };
    let state = if local {
        LinkState::Local
    } else {
        LinkState::Synced
    };
    let link = Link { state, ..link };
    if local {
        fleet.stop(deps, link.folder).await;
        save(deps, link.clone()).await?;
        deps.store
            .purge_folder(link.folder)
            .await
            .map_err(|e| e.to_string())?;
        exclude_from_parent(deps, parent).await;
        fleet.sync(deps).await;
        return Ok(());
    }
    if deps
        .store
        .shares_for(parent)
        .await
        .map_err(|e| e.to_string())?
        .is_empty()
    {
        return deps
            .registry
            .links()
            .forget(&deps.store, link.folder)
            .await
            .map_err(|e| e.to_string());
    }
    adopt(deps, fleet, link).await
}

pub(super) async fn follow_parents(deps: &SupDeps) {
    let links = deps.registry.links().all();
    if links.is_empty() {
        return;
    }
    let folders: BTreeMap<FolderId, Arc<crate::folder::FolderCtx>> = deps
        .registry
        .all()
        .into_iter()
        .map(|ctx| (ctx.spec.folder_id, ctx))
        .collect();
    for link in links {
        let (Some(own), Some(parent)) = (folders.get(&link.folder), folders.get(&link.parent))
        else {
            continue;
        };
        let wanted: HashSet<_> = parent.peers().into_iter().collect();
        let current: HashSet<_> = own.peers().into_iter().collect();
        for peer in wanted.symmetric_difference(&current) {
            let on = wanted.contains(peer);
            match deps.store.set_share(link.folder, *peer, on).await {
                Ok(()) => own.set_shared(*peer, on),
                Err(e) => tracing::warn!("could not share a worktree like its repository: {e}"),
            }
        }
    }
}

pub(super) async fn drop_children(
    deps: &SupDeps,
    fleet: &mut Fleet,
    parent: FolderId,
) -> Result<(), String> {
    for link in deps.registry.links().all() {
        if link.parent != parent {
            continue;
        }
        fleet.stop(deps, link.folder).await;
        deps.store
            .purge_folder(link.folder)
            .await
            .map_err(|e| e.to_string())?;
        deps.registry
            .links()
            .forget(&deps.store, link.folder)
            .await
            .map_err(|e| e.to_string())?;
        if link.state == LinkState::Removed {
            let _ = std::fs::remove_dir_all(ghost(deps, link.folder)?);
        }
    }
    Ok(())
}
