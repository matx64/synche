use super::command::WorkTree;
use super::fingerprint::Fingerprint;
use super::watch::RepoWatcher;
use super::{GitService, RepoKey, STATUS_INTERVAL, STATUS_REST, state, until_stopped};
use crate::folder::{
    FolderCtx, FolderStateKind, GitNote, RepoPeerStatus, RepoStatus, WorktreeState, WorktreeView,
};
use crate::git::RepoKind;
use crate::model::DeviceId;
use crate::net::messages::{Head, RepoState};
use crate::util::paths::RelativePath;
use crate::util::sync::MutexExt;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio::time::MissedTickBehavior;

const RECHECK_INTERVAL: Duration = Duration::from_secs(60);
const SWEEP_INTERVAL: Duration = Duration::from_secs(5);

fn ctx_pending_under(ctx: &FolderCtx, repo: &str) -> Vec<RelativePath> {
    let prefix = (!repo.is_empty())
        .then(|| RelativePath::try_new(repo).ok())
        .flatten();
    ctx.pending_worktrees()
        .into_iter()
        .filter(|path| match &prefix {
            Some(prefix) => path.starts_with_dir(prefix),
            None => true,
        })
        .collect()
}

pub(super) struct Local {
    pub tree: WorkTree,
    pub state: Option<RepoState>,
    branches: BTreeSet<String>,
    status: Option<StatusCache>,
    seen: Option<Fingerprint>,
    forced: bool,
    edited: bool,
}

struct Due {
    full: bool,
    dirty: bool,
}

impl Local {
    fn take_due(&mut self, now: Option<Fingerprint>) -> Due {
        let full = self.forced
            || self.state.is_none()
            || self.status.is_none()
            || now.is_none()
            || self.seen.map(|seen| seen.refs) != now.map(|now| now.refs);
        self.edited |= full || self.seen != now;
        self.forced = false;
        self.seen = now;
        let age = self.status.as_ref().map(|status| status.dirty_at.elapsed());
        let rest = self
            .status
            .as_ref()
            .map(|status| status.dirty_cost * STATUS_REST);
        let dirty = age >= rest && (self.edited || age >= Some(STATUS_INTERVAL));
        if dirty {
            self.edited = false;
        }
        Due { full, dirty }
    }
}

#[derive(Clone)]
struct PeerCount {
    device: DeviceId,
    tip: String,
    ahead: u32,
    behind: u32,
}

#[derive(Clone)]
struct StatusCache {
    head: Head,
    refs: [u8; 32],
    dirty: Option<bool>,
    dirty_at: Instant,
    dirty_cost: Duration,
    peers: Vec<PeerCount>,
}

struct Reading(Arc<GitService>, RepoKey);

impl Drop for Reading {
    fn drop(&mut self) {
        if self.0.reads.locked().remove(&self.1).unwrap_or(false) {
            self.0.refresh(self.1.clone());
        }
    }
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

pub(super) fn has_git_entry(directory: &Path) -> Option<bool> {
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

fn is_index(path: &Path) -> bool {
    path == Path::new("index") || path == Path::new("index.lock")
}

impl GitService {
    pub(super) async fn follow_repos(
        self: Arc<Self>,
        mut watcher: RepoWatcher,
        mut changed: mpsc::UnboundedReceiver<Vec<PathBuf>>,
    ) {
        let mut stop = self.stop.subscribe();
        let mut folders = self.registry.changes();
        let edits = self.registry.edits();
        let mut recheck = tokio::time::interval(RECHECK_INTERVAL);
        recheck.set_missed_tick_behavior(MissedTickBehavior::Delay);
        recheck.reset();
        let mut sweep = tokio::time::interval(SWEEP_INTERVAL);
        sweep.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = until_stopped(&mut stop) => return,
                result = folders.changed() => {
                    if result.is_err() || self.stopped() {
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
                () = edits.notified() => self.refresh_edited(),
                Some(paths) = changed.recv() => {
                    let mut touched: Vec<RepoKey> = Vec::new();
                    for (key, local) in self.repos.locked().iter_mut() {
                        let git_dir = local.tree.git_dir();
                        let mut inside = paths
                            .iter()
                            .filter_map(|path| path.strip_prefix(&git_dir).ok())
                            .peekable();
                        if inside.peek().is_some() {
                            local.forced |= inside.any(|path| !is_index(path));
                            touched.push(key.clone());
                        }
                    }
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
                        self.watch_repo(&mut watcher, &key, &git_dir);
                        self.force(&key);
                        self.refresh(key);
                    }
                    self.retry_waiting();
                }
            }
        }
    }

    fn refresh_edited(&self) {
        for ctx in self.registry.all() {
            for repo in ctx.take_edited_repos() {
                let key = (ctx.spec.folder_id, repo);
                self.mark_edited(&key);
                self.refresh(key);
            }
        }
    }

    fn mark_edited(&self, key: &RepoKey) {
        if let Some(local) = self.repos.locked().get_mut(key) {
            local.edited = true;
        }
    }

    pub(super) fn force(&self, key: &RepoKey) {
        if let Some(local) = self.repos.locked().get_mut(key) {
            local.forced = true;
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
                        status: None,
                        seen: None,
                        forced: false,
                        edited: false,
                    }
                });
            }
            self.locks
                .locked()
                .retain(|key, lock| repos.contains_key(key) || Arc::strong_count(lock) > 1);
        }
        for (key, git_dir) in &gone {
            watcher.unwatch(git_dir);
            self.checkouts.locked().retain(|(repo, _), _| repo != key);
            self.stale_worktrees.locked().remove(key);
            self.marks.locked().remove(key);
            self.unlinked_worktrees.locked().remove(key);
            let kept = self.kept_worktrees.locked().remove(key).unwrap_or_default();
            let mut unplaced = BTreeSet::new();
            self.unplaced.locked().retain(|(repo, _), held| {
                let other = repo != key;
                if !other {
                    unplaced.extend(held.keys().cloned());
                }
                other
            });
            if let Some(ctx) = self.registry.get(key.0) {
                ctx.clear_git_divergences(&key.1);
                ctx.clear_git_worktrees(&key.1);
                ctx.clear_git_status(&key.1);
                ctx.clear_repo_notes(&key.1);
                for path in kept.keys().chain(&unplaced) {
                    let id = state::note_key(&key.1, path);
                    ctx.set_git_note(GitNote::Worktree, &id, None);
                }
            }
        }
        if !gone.is_empty() {
            self.version.send_modify(|version| *version += 1);
        }
        for (key, git_dir) in added {
            self.watch_repo(watcher, &key, &git_dir);
            self.refresh(key);
        }
    }

    fn watch_repo(&self, watcher: &mut RepoWatcher, key: &RepoKey, git_dir: &Path) {
        if let Some(ctx) = self.registry.get(key.0) {
            watcher.watch(&ctx.root, git_dir);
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

    pub(super) fn remembered_branches(&self, key: &RepoKey) -> BTreeSet<String> {
        self.repos
            .locked()
            .get(key)
            .map(|local| local.branches.clone())
            .unwrap_or_default()
    }

    pub(super) fn refresh(&self, key: RepoKey) {
        let Some(tree) = self
            .repos
            .locked()
            .get(&key)
            .map(|local| local.tree.clone())
        else {
            return;
        };
        if self.stopped() {
            return;
        }
        let Some(service) = self.me.upgrade() else {
            return;
        };
        {
            let mut reads = self.reads.locked();
            match reads.get_mut(&key) {
                Some(again) => {
                    *again = true;
                    return;
                }
                None => {
                    reads.insert(key.clone(), false);
                }
            }
        }
        let claim = Reading(service.clone(), key.clone());
        self.spawn(async move {
            let _claim = claim;
            service.read_repo(key, tree).await;
        });
    }

    pub(super) fn heard_counter(&self, key: &RepoKey) -> u64 {
        self.peers
            .locked()
            .values()
            .filter_map(|peer| peer.heard.get(key))
            .map(|heard| heard.state.head_stamp.0)
            .max()
            .unwrap_or(0)
    }

    pub(super) async fn observe_head(
        &self,
        key: &RepoKey,
        head: &Head,
        fresh: bool,
    ) -> Option<((u64, DeviceId), bool)> {
        let zero = DeviceId::from_bytes([0; 32]);
        if fresh {
            return Some(((0, zero), false));
        }
        let (kind, name) = super::refs::head_position(head);
        let stamped = self.store.git_stamp(key.0, &key.1).await.ok().flatten();
        let moved = stamped
            .as_ref()
            .is_none_or(|(_, _, known_kind, known_name)| {
                (known_kind.as_str(), known_name.as_str()) != (kind, name)
            });
        if !moved {
            return Some(
                stamped.map_or(((0, self.device), false), |(counter, device, ..)| {
                    (
                        (
                            counter.max(0) as u64,
                            DeviceId::from_bytes(device.as_slice().try_into().unwrap_or([0; 32])),
                        ),
                        false,
                    )
                }),
            );
        }
        let counter = stamped
            .as_ref()
            .map_or(0, |(counter, ..)| (*counter).max(0) as u64)
            .max(self.heard_counter(key))
            .saturating_add(1)
            .min(i64::MAX as u64 - 1);
        if let Err(error) = self
            .store
            .set_git_stamp(
                key.0,
                &key.1,
                counter as i64,
                self.device.as_bytes(),
                kind,
                name,
            )
            .await
        {
            tracing::warn!("could not store the head stamp: {error}");
            return None;
        }
        Some(((counter, self.device), true))
    }

    async fn track_deleted_branches(
        &self,
        key: &RepoKey,
        tree: &WorkTree,
        before: &BTreeSet<String>,
        now: &[String],
    ) {
        let current: BTreeSet<String> = now.iter().cloned().collect();
        let remotes = match self.store.git_remote_names().await {
            Ok(remotes) => remotes,
            Err(error) => {
                tracing::warn!("could not list the synche remotes: {error}");
                return;
            }
        };
        let announced = match super::refs::announced_branches(tree, &remotes).await {
            Ok(announced) => announced,
            Err(error) => {
                tracing::warn!("could not list the tracked branches: {error}");
                return;
            }
        };
        let Ok(recorded) = self.store.git_deleted(key.0, &key.1).await else {
            return;
        };
        for branch in &recorded {
            let gone = current.contains(branch) || !announced.contains(branch);
            if gone && let Err(error) = self.store.forget_git_deleted(key.0, &key.1, branch).await {
                tracing::warn!("could not forget a deleted branch: {error}");
            }
        }
        for branch in before.difference(&current) {
            if let Err(error) = self.store.record_git_deleted(key.0, &key.1, branch).await {
                tracing::warn!("could not record a deleted branch: {error}");
            }
        }
    }

    async fn read_dirty(&self, tree: &WorkTree) -> Option<bool> {
        let finished = tree
            .read(&["status", "--porcelain=v1", "--untracked-files=normal", "-z"])
            .await
            .inspect_err(|error| {
                tracing::debug!("could not read the dirty state: {error}");
            })
            .ok()?;
        let finished = finished
            .success()
            .inspect_err(|error| {
                tracing::debug!("could not read the dirty state: {error}");
            })
            .ok()?;
        Some(!finished.stdout.is_empty())
    }

    async fn repo_status(
        &self,
        key: &RepoKey,
        ctx: &FolderCtx,
        tree: &WorkTree,
        read: &RepoState,
        due: Due,
    ) -> RepoStatus {
        let cache = self
            .repos
            .locked()
            .get(key)
            .and_then(|local| local.status.clone());
        let moved = cache
            .as_ref()
            .is_none_or(|cache| cache.head != read.head || cache.refs != read.refs);
        let (mut dirty, mut dirty_at, mut dirty_cost) = cache
            .as_ref()
            .map_or((None, Instant::now(), Duration::ZERO), |cache| {
                (cache.dirty, cache.dirty_at, cache.dirty_cost)
            });
        if moved || due.dirty {
            let started = Instant::now();
            let answer = self.read_dirty(tree).await;
            dirty_at = Instant::now();
            dirty_cost = started.elapsed();
            match answer {
                Some(answer) => dirty = Some(answer),
                None => self.mark_edited(key),
            }
        }
        let peers = match &cache {
            Some(cache) if !due.full => cache.peers.clone(),
            _ => {
                self.peer_counts(ctx, tree, read, cache.as_ref(), moved)
                    .await
            }
        };
        let status = RepoStatus {
            head: state::head_text(&read.head),
            dirty,
            peers: peers
                .iter()
                .map(|peer| RepoPeerStatus {
                    device: peer.device,
                    ahead: peer.ahead,
                    behind: peer.behind,
                })
                .collect(),
        };
        if let Some(local) = self.repos.locked().get_mut(key) {
            local.status = Some(StatusCache {
                head: read.head.clone(),
                refs: read.refs,
                dirty,
                dirty_at,
                dirty_cost,
                peers,
            });
        }
        status
    }

    async fn peer_counts(
        &self,
        ctx: &FolderCtx,
        tree: &WorkTree,
        read: &RepoState,
        cache: Option<&StatusCache>,
        moved: bool,
    ) -> Vec<PeerCount> {
        let mut peers: Vec<PeerCount> = Vec::new();
        if let Head::Branch(branch, tip) = &read.head
            && let Ok(remotes) = self.store.git_remote_devices().await
        {
            let shared: Vec<_> = remotes
                .into_iter()
                .filter(|(device, _)| ctx.shared(device))
                .collect();
            if !shared.is_empty()
                && let Ok(tracked) = super::refs::list_refs(tree, "refs/remotes/").await
            {
                for (device, name) in shared {
                    let reference = format!("{name}/{branch}");
                    let Some(remote_tip) = tracked.get(&reference) else {
                        continue;
                    };
                    let reused = (!moved).then(|| {
                        cache.and_then(|cache| {
                            cache
                                .peers
                                .iter()
                                .find(|peer| peer.device == device && peer.tip == *remote_tip)
                        })
                    });
                    let Some((ahead, behind)) = (match reused.flatten() {
                        Some(peer) => Some((peer.ahead, peer.behind)),
                        None if remote_tip == tip => Some((0, 0)),
                        None => self.branch_counts(tree, tip, remote_tip).await,
                    }) else {
                        continue;
                    };
                    peers.push(PeerCount {
                        device,
                        tip: remote_tip.clone(),
                        ahead,
                        behind,
                    });
                }
            }
        }
        peers.sort_by_key(|peer| peer.device);
        peers
    }

    async fn branch_counts(
        &self,
        tree: &WorkTree,
        local_tip: &str,
        remote_tip: &str,
    ) -> Option<(u32, u32)> {
        let range = format!("{local_tip}...{remote_tip}");
        let counted = tree
            .read(&["rev-list", "--left-right", "--count", &range])
            .await;
        let finished = counted
            .inspect_err(|error| {
                tracing::debug!("could not count {range}: {error}");
            })
            .ok()?
            .success()
            .inspect_err(|error| {
                tracing::debug!("could not count {range}: {error}");
            })
            .ok()?;
        let line = finished.line();
        line.split_once('\t')
            .or_else(|| line.split_once(' '))
            .and_then(|(left, right)| Some((left.trim().parse().ok()?, right.trim().parse().ok()?)))
    }

    async fn read_repo(&self, key: RepoKey, tree: WorkTree) {
        if self.stopped() {
            return;
        }
        let Some(ctx) = self.registry.get(key.0) else {
            return;
        };
        let lock = self.repo_lock(&key);
        let (read, due) = {
            let _guard = lock.lock().await;
            if let Err(error) = self.settle_worktrees(&tree, &ctx, &key).await {
                tracing::warn!("could not settle the removed worktrees: {error}");
            }
            let now = self.fingerprint(&key, &ctx, &tree.git_dir()).await;
            let (due, known) = {
                let mut repos = self.repos.locked();
                let Some(local) = repos.get_mut(&key) else {
                    return;
                };
                (local.take_due(now), local.state.clone())
            };
            if !due.full && !due.dirty {
                return;
            }
            let read = match known {
                Some(known) if !due.full => Some(known),
                _ => self.announce(&key, &ctx, &tree).await,
            };
            let Some(read) = read else {
                self.force(&key);
                return;
            };
            (read, due)
        };
        if !self.repos.locked().contains_key(&key) {
            return;
        }
        let _guard = lock.lock().await;
        let status = self.repo_status(&key, &ctx, &tree, &read, due).await;
        if self.repos.locked().contains_key(&key) {
            ctx.set_git_status(&key.1, status);
        }
    }

    async fn announce(&self, key: &RepoKey, ctx: &FolderCtx, tree: &WorkTree) -> Option<RepoState> {
        let raws = state::worktree_list(tree)
            .await
            .inspect_err(|error| tracing::debug!("could not list the worktrees: {error}"))
            .ok()?;
        self.track_linked(tree, ctx, key, &raws)
            .await
            .inspect_err(|error| tracing::warn!("could not track the worktrees: {error}"))
            .ok()?;
        self.release_held(ctx, key, &raws);
        let Ok((mut read, branches, mut views)) =
            state::read_state(self, tree, ctx, &key.1, raws).await
        else {
            tracing::debug!("could not read the repository state of {:?}", key.1);
            return None;
        };
        #[cfg(all(test, unix))]
        super::refs::holds::at(&format!("announce:{}", key.1)).await;
        let fresh = matches!(read.head, Head::Unborn(_)) && branches.is_empty();
        let stamp = self.observe_head(key, &read.head, fresh).await?;
        read.head_stamp = stamp.0;
        debug_assert!(
            fresh || read.head_stamp != (0, DeviceId::from_bytes([0; 32])),
            "a non-fresh frame carries the zero stamp"
        );
        read.marks = self
            .mark_listed(key, &read.worktrees)
            .await
            .inspect_err(|error| tracing::warn!("could not store the worktree marks: {error}"))
            .ok()?;
        for pending in ctx_pending_under(ctx, &key.1) {
            if views.iter().any(|view| view.path == pending.as_str()) {
                continue;
            }
            views.push(WorktreeView {
                path: pending.as_str().to_string(),
                head: None,
                state: WorktreeState::Pending,
                note: None,
            });
        }
        let announced = self.announced_worktrees(key);
        for view in &mut views {
            let note_key = state::note_key(&key.1, &view.path);
            let own = view.note.take();
            view.note = ctx
                .git_note(GitNote::Worktree, &note_key)
                .or(own)
                .or_else(|| {
                    (view.state == WorktreeState::Synced
                        && Path::new(&view.path).is_relative()
                        && !announced.iter().any(|path| path == &view.path))
                    .then(|| "not announced by peers".to_string())
                });
        }
        views.sort_by(|a, b| a.path.cmp(&b.path));
        let before = self.remembered_branches(key);
        self.track_deleted_branches(key, tree, &before, &branches)
            .await;
        {
            let mut repos = self.repos.locked();
            let local = repos.get_mut(key)?;
            local.branches = branches.iter().cloned().collect();
            if local.state.as_ref() != Some(&read) {
                local.state = Some(read.clone());
                self.version.send_modify(|version| *version += 1);
            }
        }
        ctx.set_git_worktrees(&key.1, views);
        Some(read)
    }
}
