use super::command::WorkTree;
use super::refs::{head_fields, head_from_fields};
use super::watch::RepoWatcher;
use super::{GitService, RepoKey, state, until_stopped};
use crate::folder::{FolderCtx, FolderStateKind, GitNote};
use crate::git::RepoKind;
use crate::model::DeviceId;
use crate::net::messages::{Head, RepoState};
use crate::util::sync::MutexExt;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::MissedTickBehavior;

const RECHECK_INTERVAL: Duration = Duration::from_secs(60);
const SWEEP_INTERVAL: Duration = Duration::from_secs(5);

pub(super) struct Local {
    pub tree: WorkTree,
    pub state: Option<RepoState>,
    branches: BTreeSet<String>,
    dirty: bool,
    refreshing: bool,
}

fn place(repo: &str) -> &str {
    if repo.is_empty() { "." } else { repo }
}

fn directory(ctx: &FolderCtx, repo: &str) -> PathBuf {
    if repo.is_empty() {
        ctx.root.clone()
    } else {
        ctx.root.join(repo)
    }
}

fn has_git_entry(directory: &Path) -> Option<bool> {
    match std::fs::symlink_metadata(directory.join(".git")) {
        Ok(_) => Some(true),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Some(false)
        }
        Err(_) => None,
    }
}

impl GitService {
    pub(super) async fn follow_repos(
        self: Arc<Self>,
        mut watcher: RepoWatcher,
        mut changed: mpsc::UnboundedReceiver<Vec<PathBuf>>,
    ) {
        let mut stop = self.stop.subscribe();
        let mut folders = self.registry.changes();
        let mut recheck = tokio::time::interval(RECHECK_INTERVAL);
        recheck.set_missed_tick_behavior(MissedTickBehavior::Delay);
        recheck.reset();
        let mut sweep = tokio::time::interval(SWEEP_INTERVAL);
        sweep.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = until_stopped(&mut stop) => return,
                result = folders.changed() => {
                    if result.is_err() {
                        return;
                    }
                    folders.borrow_and_update();
                    self.reconcile(&mut watcher).await;
                    self.retry_waiting();
                }
                _ = sweep.tick() => {
                    let keys: Vec<RepoKey> = self.repos.locked().keys().cloned().collect();
                    for key in keys {
                        self.refresh(key);
                    }
                }
                Some(paths) = changed.recv() => {
                    let touched: Vec<RepoKey> = self
                        .repos
                        .locked()
                        .iter()
                        .filter(|(_, local)| {
                            let git_dir = local.tree.git_dir();
                            paths.iter().any(|path| path.starts_with(&git_dir))
                        })
                        .map(|(key, _)| key.clone())
                        .collect();
                    for key in touched {
                        self.refresh(key);
                    }
                }
                _ = recheck.tick() => {
                    self.reconcile(&mut watcher).await;
                    let known: Vec<(RepoKey, PathBuf)> = self
                        .repos
                        .locked()
                        .iter()
                        .map(|(key, local)| (key.clone(), local.tree.git_dir()))
                        .collect();
                    for (key, git_dir) in known {
                        watcher.watch(&git_dir);
                        self.refresh(key);
                    }
                    self.retry_waiting();
                }
            }
        }
    }

    async fn reconcile(&self, watcher: &mut RepoWatcher) {
        let mut found: HashMap<RepoKey, WorkTree> = HashMap::new();
        for ctx in self.registry.all() {
            for repo in ctx.repos() {
                if repo.kind != RepoKind::Repository {
                    continue;
                }
                let (name, directory) = match &repo.path {
                    None => (String::new(), ctx.root.clone()),
                    Some(path) => (path.as_str().to_string(), ctx.abs(path)),
                };
                found.insert((ctx.spec.folder_id, name), self.work_tree(directory));
            }
        }
        for ctx in self.registry.all() {
            if let Err(error) = self.remember(&ctx, &found).await {
                tracing::warn!("could not record the repositories of a folder: {error}");
            }
        }
        let mut gone = Vec::new();
        let mut added = Vec::new();
        {
            let mut repos = self.repos.locked();
            repos.retain(|key, local| {
                let keep = found.get(key).is_some_and(|tree| tree.0 == local.tree.0);
                if !keep {
                    gone.push((key.clone(), local.tree.git_dir()));
                }
                keep
            });
            for (key, tree) in found {
                repos.entry(key.clone()).or_insert_with(|| {
                    added.push((key, tree.git_dir()));
                    Local {
                        tree,
                        state: None,
                        branches: BTreeSet::new(),
                        dirty: false,
                        refreshing: false,
                    }
                });
            }
            self.locks
                .locked()
                .retain(|key, lock| repos.contains_key(key) || Arc::strong_count(lock) > 1);
        }
        for (key, git_dir) in &gone {
            watcher.unwatch(git_dir);
            if let Some(ctx) = self.registry.get(key.0) {
                ctx.set_git_note(GitNote::Fetch, &key.1, None);
                ctx.clear_git_divergences(&key.1);
            }
        }
        if !gone.is_empty() {
            self.version.send_modify(|version| *version += 1);
        }
        for (key, git_dir) in added {
            watcher.watch(&git_dir);
            self.refresh(key);
        }
    }

    async fn remember(
        &self,
        ctx: &FolderCtx,
        found: &HashMap<RepoKey, WorkTree>,
    ) -> Result<(), crate::store::StoreError> {
        if !matches!(ctx.status().state, FolderStateKind::Active) {
            return Ok(());
        }
        let folder_id = ctx.spec.folder_id;
        let mut seen: BTreeMap<String, Option<bool>> = self
            .store
            .git_repos(folder_id)
            .await?
            .into_iter()
            .map(|(path, removed)| (path, Some(removed)))
            .collect();
        for (_, path) in found.keys().filter(|key| key.0 == folder_id) {
            seen.entry(path.clone()).or_default();
        }
        for (path, recorded) in seen {
            let Some(present) = has_git_entry(&directory(ctx, &path)) else {
                continue;
            };
            let removed = !present;
            if recorded.is_none() && removed {
                continue;
            }
            if recorded != Some(removed) {
                self.store.save_git_repo(folder_id, &path, removed).await?;
                if removed && let Err(error) = self.store.forget_git_repo(folder_id, &path).await {
                    tracing::warn!("could not forget the stamps of a repository: {error}");
                }
            }
            let visible = removed
                && (std::fs::symlink_metadata(directory(ctx, &path)).is_ok()
                    || self.announced(&(folder_id, path.clone())));
            let note = visible.then(|| {
                format!(
                    "git repository removed here, not recreated: {}",
                    place(&path)
                )
            });
            ctx.set_git_note(GitNote::Removed, &path, note);
        }
        Ok(())
    }

    fn refresh(&self, key: RepoKey) {
        {
            let mut repos = self.repos.locked();
            let Some(local) = repos.get_mut(&key) else {
                return;
            };
            local.dirty = true;
            if local.refreshing {
                return;
            }
            local.refreshing = true;
        }
        let Some(service) = self.me.upgrade() else {
            return;
        };
        self.spawn(async move { service.read_until_clean(key).await });
    }

    fn heard_counter(&self, key: &RepoKey) -> u64 {
        self.peers
            .locked()
            .values()
            .filter_map(|peer| peer.heard.get(key))
            .map(|heard| heard.state.head_stamp.0)
            .max()
            .unwrap_or(0)
    }

    async fn stamp_head(&self, key: &RepoKey, head: &Head) -> (u64, DeviceId) {
        let stamped = self
            .store
            .git_stamp(key.0, &key.1)
            .await
            .ok()
            .flatten()
            .and_then(|(counter, device, kind, name, oid)| {
                Some((
                    counter,
                    DeviceId::from_bytes(device.as_slice().try_into().ok()?),
                    head_from_fields(&kind, &name, &oid)?,
                ))
            });
        if matches!(head, Head::Unborn(_)) {
            return (0, DeviceId::from_bytes([0; 32]));
        }
        let moved = match &stamped {
            Some((_, _, known)) => known != head,
            None => true,
        };
        if moved {
            let counter = stamped
                .map_or(0, |(counter, _, _)| counter as u64)
                .max(self.heard_counter(key))
                + 1;
            let (kind, name, oid) = head_fields(head);
            if let Err(error) = self
                .store
                .set_git_stamp(
                    key.0,
                    &key.1,
                    counter as i64,
                    self.device.as_bytes(),
                    (kind.into(), name.into(), oid.into()),
                )
                .await
            {
                tracing::warn!("could not store the head stamp: {error}");
            }
            return (counter, self.device);
        }
        stamped.map_or((0, self.device), |(counter, device, _)| {
            (counter as u64, device)
        })
    }

    async fn track_deleted_branches(
        &self,
        key: &RepoKey,
        before: &BTreeSet<String>,
        now: &[String],
    ) {
        let current: BTreeSet<String> = now.iter().cloned().collect();
        if current.is_empty() {
            if !before.is_empty()
                && let Err(error) = self.store.forget_git_seen(key.0, &key.1).await
            {
                tracing::warn!("could not forget the seen branches: {error}");
            }
            return;
        }
        if let Err(error) = self.store.remember_git_seen(key.0, &key.1, now).await {
            tracing::warn!("could not remember the seen branches: {error}");
        }
        for branch in before.difference(&current) {
            if let Err(error) = self.store.record_git_deleted(key.0, &key.1, branch).await {
                tracing::warn!("could not remember a deleted branch: {error}");
            }
        }
        let Ok(recorded) = self.store.git_deleted(key.0, &key.1).await else {
            return;
        };
        for branch in recorded {
            if current.contains(&branch)
                && let Err(error) = self.store.forget_git_deleted(key.0, &key.1, &branch).await
            {
                tracing::warn!("could not forget a recreated branch: {error}");
            }
        }
    }

    async fn read_until_clean(&self, key: RepoKey) {
        loop {
            let tree = {
                let mut repos = self.repos.locked();
                let Some(local) = repos.get_mut(&key) else {
                    return;
                };
                if !local.dirty || self.stopped() {
                    local.refreshing = false;
                    return;
                }
                local.dirty = false;
                local.tree.clone()
            };
            let read = {
                let lock = self.repo_lock(&key);
                let _guard = lock.lock().await;
                state::read_state(&tree, key.0, &key.1).await
            };
            match read {
                Ok((mut read, branches)) => {
                    let current = super::refs::read_head(&tree).await.ok();
                    if current.as_ref() != Some(&read.head) {
                        if let Some(local) = self.repos.locked().get_mut(&key) {
                            local.dirty = true;
                        }
                        continue;
                    }
                    read.head_stamp = self.stamp_head(&key, &read.head).await;
                    let before = self
                        .repos
                        .locked()
                        .get(&key)
                        .map(|local| local.branches.clone())
                        .unwrap_or_default();
                    self.track_deleted_branches(&key, &before, &branches).await;
                    let mut repos = self.repos.locked();
                    let changed = if let Some(local) = repos.get_mut(&key) {
                        local.branches = branches.iter().cloned().collect();
                        local.state.as_ref() != Some(&read)
                    } else {
                        false
                    };
                    if changed && let Some(local) = repos.get_mut(&key) {
                        local.state = Some(read);
                        self.version.send_modify(|version| *version += 1);
                    }
                }
                Err(error) => {
                    tracing::debug!(
                        "could not read the repository state of {:?}: {error}",
                        key.1
                    );
                }
            }
        }
    }
}
