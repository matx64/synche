use super::command::{GitError, WorkTree};
use super::marks::{admin_of, leftover, remove_directory};
use super::refs::checked_out_elsewhere;
use super::state::{RawWorktree, note_key};
use super::worktrees::{refresh_index, target_of};
use super::{GitService, RepoKey};
use crate::folder::ignore::{ChainCache, IgnoreRules};
use crate::folder::links::{Link, LinkState, Links};
use crate::folder::marker::{MARKER_DIR, MARKER_FILE, MarkerState, random_u128, read_via_path};
use crate::folder::{FolderCtx, FolderStateKind, GitNote};
use crate::model::{DeviceId, FolderId};
use crate::net::messages::{Head, MAX_WORKTREES, RepoState};
use crate::store::StoreError;
use crate::util::paths::{RelativePath, real_path};
use crate::util::sync::MutexExt as _;
use async_trait::async_trait;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[async_trait]
pub trait WorktreeHost: Send + Sync {
    fn offered(&self, folder: FolderId) -> bool;
    async fn spot(&self, repo: &str, name: &str) -> Result<PathBuf, String>;
    async fn adopt(&self, link: Link) -> Result<(), String>;
    async fn relocate(&self, folder: FolderId, path: PathBuf) -> Result<(), String>;
    async fn retire(&self, folder: FolderId) -> Result<(), String>;
    async fn forget(&self, folder: FolderId) -> Result<(), String>;
}

pub(super) type Held = BTreeMap<(RepoKey, Option<DeviceId>), BTreeMap<String, String>>;

pub(super) enum Spot {
    Inside(RelativePath),
    Apart(Option<Link>),
}

pub(super) struct Locator<'a> {
    ctx: &'a FolderCtx,
    root: PathBuf,
    links: Vec<Link>,
    rules: IgnoreRules,
    cache: ChainCache,
}

impl<'a> Locator<'a> {
    pub(super) fn new(service: &GitService, ctx: &'a FolderCtx) -> Self {
        Self {
            ctx,
            root: real_path(&ctx.root).unwrap_or_else(|_| ctx.root.clone()),
            links: service
                .registry
                .links()
                .all()
                .into_iter()
                .filter(|link| {
                    link.parent == ctx.spec.folder_id && link.state != LinkState::Removed
                })
                .collect(),
            rules: IgnoreRules::new(ctx.spec.ignore_patterns.clone()),
            cache: ChainCache::new(),
        }
    }

    pub(super) fn is_main(&self, raw: &RawWorktree, repo: &str) -> bool {
        raw.abs == self.root.join(repo)
    }

    pub(super) fn inside(&self, abs: &Path) -> Option<RelativePath> {
        let rest = abs.strip_prefix(&self.root).ok()?;
        RelativePath::try_new(rest.to_str()?).ok()
    }

    pub(super) fn spot(&mut self, abs: &Path) -> Spot {
        if let Some(link) = self.links.iter().find(|link| link.path == abs) {
            return Spot::Apart(Some(link.clone()));
        }
        match self.inside(abs) {
            Some(rel)
                if !self
                    .rules
                    .only_git_ignores(&self.ctx.root, &rel, true, &mut self.cache) =>
            {
                Spot::Inside(rel)
            }
            _ => Spot::Apart(None),
        }
    }

    pub(super) fn ignores(&mut self, rel: &RelativePath) -> bool {
        self.rules
            .decide(&self.ctx.root, rel, true, &mut self.cache)
            .is_ignored()
    }
}

pub(super) fn label(tree: &WorkTree, abs: &Path) -> String {
    let leaf = |path: &Path| {
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
    };
    let own = leaf(abs).unwrap_or_default();
    if leaf(&tree.0).is_some_and(|repo| repo == own) {
        return abs.parent().and_then(leaf).unwrap_or(own);
    }
    own
}

fn branch_of(head: &Head) -> Option<&str> {
    match head {
        Head::Branch(name, _) | Head::Unborn(name) => Some(name),
        Head::Detached(_) => None,
    }
}

fn holder_of<'a>(raws: &'a [RawWorktree], branch: &str) -> Option<&'a RawWorktree> {
    raws.iter()
        .find(|raw| raw.head.as_ref().and_then(branch_of) == Some(branch))
}

fn count(links: &Links, key: &RepoKey, state: LinkState) -> usize {
    links
        .of(key.0, &key.1)
        .iter()
        .filter(|link| link.state == state)
        .count()
}

async fn has_commit(tree: &WorkTree, oid: &str) -> bool {
    tree.read(&["cat-file", "-e", &format!("{oid}^{{commit}}")])
        .await
        .is_ok_and(|found| found.code == Some(0))
}

fn nearest(path: &Path) -> Option<&Path> {
    path.ancestors()
        .skip(1)
        .find(|dir| dir.symlink_metadata().is_ok())
}

fn is_gone(path: &Path) -> bool {
    match std::fs::read_dir(path) {
        Ok(mut entries) => entries.next().is_none(),
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

impl GitService {
    pub(super) fn follows(&self, link: &Link, branch: &str, state: &RepoState) -> bool {
        link.state == LinkState::Synced
            && self
                .registry
                .get(link.folder)
                .is_some_and(|folder| !matches!(folder.status().state, FolderStateKind::Paused(_)))
            && state.linked.iter().any(|linked| {
                linked.folder_id == link.folder && branch_of(&linked.head) == Some(branch)
            })
    }

    async fn shared_id(
        &self,
        key: &RepoKey,
        rel: &RelativePath,
        raw: &RawWorktree,
    ) -> Result<FolderId, StoreError> {
        let checkout = match &raw.head {
            Some(Head::Branch(name, _) | Head::Unborn(name)) => name.as_str(),
            Some(Head::Detached(oid)) => oid.as_str(),
            None => "",
        };
        let mut round = 0u64;
        loop {
            let mut bytes = [0u8; 16];
            let digest = crate::util::hash::hash_parts(&[
                b"synche worktree",
                &key.0.to_le_bytes(),
                rel.as_str().as_bytes(),
                checkout.as_bytes(),
                &round.to_le_bytes(),
            ]);
            bytes.copy_from_slice(&digest[..16]);
            let id = u128::from_le_bytes(bytes);
            if self.registry.links().get(id).is_none() && self.store.folder_row(id).await?.is_none()
            {
                return Ok(id);
            }
            round += 1;
        }
    }

    pub(super) fn linked_to(&self, key: &RepoKey) -> Vec<(Link, bool)> {
        self.registry
            .links()
            .of(key.0, &key.1)
            .into_iter()
            .map(|link| {
                let running = self.registry.get(link.folder).is_some();
                (link, running)
            })
            .collect()
    }

    fn heard_states(&self, key: &RepoKey) -> Vec<(DeviceId, RepoState)> {
        self.peers
            .locked()
            .iter()
            .filter_map(|(device, peer)| Some((*device, peer.heard.get(key)?.state.clone())))
            .collect()
    }

    pub(super) fn hold(
        &self,
        ctx: &FolderCtx,
        key: &RepoKey,
        note: GitNote,
        from: Option<DeviceId>,
        next: BTreeMap<String, String>,
    ) {
        let table = match note {
            GitNote::Checkout => &self.checkouts,
            _ => &self.unplaced,
        };
        let mut all = table.locked();
        let source = (key.clone(), from);
        let known = all.remove(&source).unwrap_or_default();
        for (name, why) in &next {
            let text = match note {
                GitNote::Checkout => {
                    format!("branch {name} checked out in an unsynced worktree: {why}")
                }
                _ => format!("worktree not synced: {name}: {why}"),
            };
            ctx.set_git_note(note, &note_key(&key.1, name), Some(text));
        }
        if !next.is_empty() {
            all.insert(source, next);
        }
        for name in known.keys() {
            let held = all
                .iter()
                .any(|((repo, _), names)| repo == key && names.contains_key(name));
            if !held {
                ctx.set_git_note(note, &note_key(&key.1, name), None);
            }
        }
    }

    fn held(&self, key: &RepoKey, note: GitNote) -> Vec<(DeviceId, BTreeMap<String, String>)> {
        let table = match note {
            GitNote::Checkout => &self.checkouts,
            _ => &self.unplaced,
        };
        table
            .locked()
            .iter()
            .filter(|((repo, _), _)| repo == key)
            .filter_map(|((_, from), names)| Some(((*from)?, names.clone())))
            .collect()
    }

    pub(super) fn release_held(&self, ctx: &FolderCtx, key: &RepoKey, raws: &[RawWorktree]) {
        let heard: BTreeMap<_, _> = self.heard_states(key).into_iter().collect();
        let mut free = false;
        for note in [GitNote::Checkout, GitNote::Worktree] {
            for (device, names) in self.held(key, note) {
                if !ctx.shared(&device) {
                    self.hold(ctx, key, note, Some(device), BTreeMap::new());
                    continue;
                }
                let Some(state) = heard.get(&device) else {
                    continue;
                };
                free |= if matches!(note, GitNote::Checkout) {
                    let elsewhere = checked_out_elsewhere(self, ctx, state, raws);
                    names.keys().any(|branch| !elsewhere.contains_key(branch))
                } else {
                    state.linked.iter().any(|linked| {
                        names.contains_key(&linked.name)
                            && (self.registry.links().get(linked.folder_id).is_some()
                                || branch_of(&linked.head)
                                    .is_some_and(|branch| holder_of(raws, branch).is_none()))
                    })
                };
            }
        }
        if free {
            self.follow_again(key);
        }
    }

    pub(super) async fn track_linked(
        &self,
        tree: &WorkTree,
        ctx: &FolderCtx,
        key: &RepoKey,
        raws: &[RawWorktree],
    ) -> Result<(), StoreError> {
        let Some(host) = &self.host else {
            return Ok(());
        };
        if !matches!(ctx.status().state, FolderStateKind::Active) {
            return Ok(());
        }
        let links = self.registry.links();
        let marks = self.marks(key).await?;
        let mut locator = Locator::new(self, ctx);
        let mut failures = BTreeMap::new();
        for raw in raws {
            if raw.bare || raw.prunable || raw.head.is_none() || locator.is_main(raw, &key.1) {
                continue;
            }
            let Spot::Apart(link) = locator.spot(&raw.abs) else {
                continue;
            };
            let moved = match read_via_path(&raw.abs) {
                Ok(MarkerState::Present(marker)) if link.is_none() => marker
                    .folder_id()
                    .and_then(|id| links.get(id))
                    .filter(|known| {
                        known.parent == key.0
                            && known.state == LinkState::Synced
                            && is_gone(&known.path)
                    }),
                _ => None,
            };
            if let Some(known) = moved {
                if let Err(why) = host.relocate(known.folder, raw.abs.clone()).await {
                    failures.insert(raw.abs.to_string_lossy().into_owned(), why);
                }
                continue;
            }
            let link = match link {
                Some(link) if link.repo != key.1 => {
                    let link = Link {
                        repo: key.1.clone(),
                        ..link
                    };
                    links.save(&self.store, link.clone()).await?;
                    Some(link)
                }
                link => link,
            };
            let wanted = match link {
                Some(link) if link.state == LinkState::Local => continue,
                Some(link) if self.registry.get(link.folder).is_some() => continue,
                Some(link) => link,
                None => {
                    if ctx.peers().is_empty() || admin_of(tree, &raw.abs).is_none() {
                        continue;
                    }
                    if count(links, key, LinkState::Synced) >= MAX_WORKTREES {
                        continue;
                    }
                    Link {
                        folder: match locator
                            .inside(&raw.abs)
                            .filter(|rel| marks.contains_key(rel.as_str()))
                        {
                            Some(rel) => self.shared_id(key, &rel, raw).await?,
                            None => random_u128().ok_or(StoreError::Entropy)?,
                        },
                        parent: key.0,
                        repo: key.1.clone(),
                        path: raw.abs.clone(),
                        state: LinkState::Synced,
                        changed_at: 0,
                    }
                }
            };
            if let Err(why) = host.adopt(wanted).await {
                failures.insert(raw.abs.to_string_lossy().into_owned(), why);
            }
        }
        self.hold(ctx, key, GitNote::Worktree, None, failures);
        for link in links.of(key.0, &key.1) {
            if link.state != LinkState::Synced || raws.iter().any(|raw| raw.abs == link.path) {
                continue;
            }
            match self.store.folder_row(link.folder).await? {
                None => links.forget(&self.store, link.folder).await?,
                Some(row) => {
                    let same_drive = nearest(&link.path)
                        .and_then(|dir| crate::folder::sys::lstat(dir).ok())
                        .is_some_and(|dir| dir.dev == row.root_dev);
                    if is_gone(&link.path)
                        && same_drive
                        && let Err(why) = host.retire(link.folder).await
                    {
                        tracing::warn!("could not record a removed worktree: {why}");
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) async fn place_linked(
        &self,
        tree: &WorkTree,
        ctx: &FolderCtx,
        key: &RepoKey,
        device: DeviceId,
        state: &RepoState,
    ) -> Result<bool, StoreError> {
        let Some(host) = &self.host else {
            return Ok(true);
        };
        let links = self.registry.links();
        for folder in &state.unlinked {
            let room = count(links, key, LinkState::Removed) < MAX_WORKTREES;
            if room
                && !host.offered(*folder)
                && links.get(*folder).is_none()
                && self.store.folder_row(*folder).await?.is_none()
            {
                links
                    .save(
                        &self.store,
                        Link {
                            folder: *folder,
                            parent: key.0,
                            repo: key.1.clone(),
                            path: PathBuf::new(),
                            state: LinkState::Removed,
                            changed_at: 0,
                        },
                    )
                    .await?;
                self.force(key);
            }
        }
        let mut failures = BTreeMap::new();
        let mut retry = false;
        for linked in &state.linked {
            if host.offered(linked.folder_id)
                || links.get(linked.folder_id).is_some()
                || self.store.folder_row(linked.folder_id).await?.is_some()
            {
                continue;
            }
            let Some(target) = target_of(&linked.head) else {
                continue;
            };
            let raws = match super::state::worktree_list(tree).await {
                Ok(raws) => raws,
                Err(error) => {
                    failures.insert(linked.name.clone(), error.to_string());
                    retry = true;
                    continue;
                }
            };
            let holder = branch_of(&linked.head).and_then(|branch| holder_of(&raws, branch));
            if let Some(holder) = holder {
                failures.insert(
                    linked.name.clone(),
                    format!("its branch is checked out in {}", holder.abs.display()),
                );
                continue;
            }
            if count(links, key, LinkState::Synced) >= MAX_WORKTREES {
                failures.insert(
                    linked.name.clone(),
                    format!("{MAX_WORKTREES} worktrees already sync"),
                );
                continue;
            }
            if target.1 && !has_commit(tree, &target.0).await {
                failures.insert(
                    linked.name.clone(),
                    "its commit is on no branch".to_string(),
                );
                continue;
            }
            let repo = match Path::new(&key.1).file_name() {
                Some(leaf) => leaf.to_string_lossy().into_owned(),
                None => ctx.spec.name.clone(),
            };
            let placed = match host.spot(&repo, &linked.name).await {
                Ok(at) => {
                    self.add_linked(tree, key, linked.folder_id, &target, at)
                        .await
                }
                Err(why) => Err(why),
            };
            if let Err(why) = placed {
                failures.insert(linked.name.clone(), why);
                retry = true;
            }
        }
        self.hold(ctx, key, GitNote::Worktree, Some(device), failures);
        Ok(!retry)
    }

    async fn add_linked(
        &self,
        tree: &WorkTree,
        key: &RepoKey,
        folder: FolderId,
        target: &(String, bool),
        at: PathBuf,
    ) -> Result<(), String> {
        let host = self.host.as_ref().ok_or("worktrees do not sync here")?;
        let links = self.registry.links();
        let link = Link {
            folder,
            parent: key.0,
            repo: key.1.clone(),
            path: at.clone(),
            state: LinkState::Synced,
            changed_at: 0,
        };
        links
            .save(&self.store, link.clone())
            .await
            .map_err(|error| error.to_string())?;
        let path = at.to_str().ok_or("the path is not valid Unicode")?;
        let mut args = vec!["worktree", "add", "--no-relative-paths", "--no-checkout"];
        if target.1 {
            args.push("--detach");
        }
        args.extend([path, target.0.as_str()]);
        let added: Result<(), GitError> = tree.write(&args).await.map(|_| ());
        let outcome = match added {
            Ok(()) => {
                refresh_index(&at, &self.env, &self.lock_retries).await;
                host.adopt(link).await
            }
            Err(error) => Err(error.to_string()),
        };
        if outcome.is_err() {
            let empty = matches!(leftover(&at, &[".git"]), Ok(None));
            if empty && admin_of(tree, &at).is_some() && remove_directory(&at).is_ok() {
                let _ = tree.write(&["worktree", "remove", "--force", path]).await;
            }
            links
                .forget(&self.store, folder)
                .await
                .map_err(|error| error.to_string())?;
        }
        self.force(key);
        outcome
    }

    pub(super) async fn settle_linked(
        &self,
        tree: &WorkTree,
        ctx: &FolderCtx,
        key: &RepoKey,
        kept: &mut BTreeMap<String, String>,
    ) {
        let Some(host) = &self.host else {
            return;
        };
        let links = self.linked_to(key);
        if links.is_empty() {
            return;
        }
        let heard = self.heard_states(key);
        for (link, running) in &links {
            if !running {
                continue;
            }
            let confirmed = |state: &RepoState| state.unlinked.contains(&link.folder);
            let never_known = |state: &RepoState| {
                state.unlinked.len() >= MAX_WORKTREES
                    && !state.linked.iter().any(|at| at.folder_id == link.folder)
            };
            if link.state == LinkState::Synced && heard.iter().any(|(_, state)| confirmed(state)) {
                if admin_of(tree, &link.path).is_none() {
                    continue;
                }
                match self.reap_linked(tree, key, link).await {
                    Ok(()) => self.force(key),
                    Err(why) => {
                        kept.insert(link.path.to_string_lossy().into_owned(), why);
                    }
                }
            }
            let settled = ctx.peers().iter().all(|peer| {
                heard.iter().any(|(device, state)| {
                    device == peer && (confirmed(state) || never_known(state))
                })
            });
            if link.state == LinkState::Removed
                && settled
                && let Err(why) = host.forget(link.folder).await
            {
                tracing::debug!("a removed worktree is not forgotten yet: {why}");
            }
        }
    }

    async fn reap_linked(&self, tree: &WorkTree, key: &RepoKey, link: &Link) -> Result<(), String> {
        let host = self.host.as_ref().ok_or("worktrees do not sync here")?;
        let own = [".git", MARKER_DIR];
        self.check_reapable(tree, key, &link.path, &link.path.to_string_lossy(), &own)
            .await?;
        let marker = Path::new(MARKER_DIR).join(MARKER_FILE);
        if let Some(found) =
            leftover(&link.path.join(MARKER_DIR), &[MARKER_FILE]).map_err(|e| e.to_string())?
        {
            return Err(format!("it still has files here ({})", found.display()));
        }
        host.retire(link.folder).await?;
        std::fs::remove_file(link.path.join(marker)).map_err(|error| error.to_string())?;
        remove_directory(&link.path).map_err(|error| error.to_string())?;
        let path = link.path.to_string_lossy();
        if let Err(error) = tree.write(&["worktree", "remove", "--force", &path]).await {
            tracing::warn!("could not unregister a removed worktree: {error}");
        }
        tracing::info!("removed the worktree {path}, as another device did");
        Ok(())
    }
}
