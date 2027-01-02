use super::announce::has_git_entry;
use super::command::WorkTree;
use super::state::note_key;
use super::worktrees::target_allowed;
use super::{GitService, RepoKey, STATUS_INTERVAL, until_stopped};
use crate::folder::{FolderCtx, FolderStateKind, GitNote};
use crate::git::{gitdir_target, tracked_worktree};
use crate::net::messages::{MAX_WORKTREES, WorktreeInfo, WorktreeMark};
use crate::store::StoreError;
use crate::util::paths::{RelativePath, real_path};
use crate::util::sync::MutexExt as _;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const MAX_COUNTER: u64 = i64::MAX as u64 - 1;
const MARK_BYTES: usize = 64 * 1024;
const NOTE_GRACES: u32 = 5;
const RECHECK_DELAY: Duration = Duration::from_millis(500);
const OPERATIONS: [&str; 6] = [
    "rebase-merge",
    "rebase-apply",
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "BISECT_LOG",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Mark {
    pub counter: u64,
    pub removed: bool,
}

pub(super) type Marks = BTreeMap<String, Mark>;

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Said {
    present: Option<u64>,
    removed: Option<u64>,
}

impl Said {
    fn removal(self) -> Option<u64> {
        self.removed.filter(|_| self.removed > self.present)
    }

    pub(super) fn highest(self) -> u64 {
        self.present.max(self.removed).unwrap_or(0)
    }
}

pub(super) fn wanted(own: Option<Mark>, said: Said, on_disk: bool) -> bool {
    let Some(present) = said.present.filter(|_| said.removal().is_none()) else {
        return false;
    };
    match own {
        None => true,
        Some(own) if own.removed => present >= own.counter,
        Some(own) => on_disk || present > own.counter,
    }
}

pub(super) struct Kept {
    since: Instant,
    refused: Option<(Instant, String)>,
}

pub(super) struct Unlinked {
    since: Instant,
    followed: bool,
}

fn next(counter: u64) -> u64 {
    counter.saturating_add(1).min(MAX_COUNTER)
}

pub(super) fn leftover(directory: &Path, own: &[&str]) -> io::Result<Option<PathBuf>> {
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        if own.iter().any(|name| entry.file_name() == *name) {
            continue;
        }
        if !entry.file_type()?.is_dir() {
            return Ok(Some(entry.path()));
        }
        if let Some(found) = leftover(&entry.path(), &[])? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

fn remove_empty_directories(directory: &Path) -> io::Result<()> {
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            remove_empty_directories(&entry.path())?;
            std::fs::remove_dir(entry.path())?;
        }
    }
    Ok(())
}

pub(super) fn remove_directory(at: &Path) -> io::Result<()> {
    remove_empty_directories(at)?;
    let pointer = at.join(".git");
    let content = std::fs::read(&pointer)?;
    std::fs::remove_file(&pointer)?;
    std::fs::remove_dir(at).inspect_err(|_| {
        let restored = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&pointer)
            .and_then(|mut file| file.write_all(&content));
        if let Err(error) = restored {
            tracing::warn!("could not restore the pointer of a worktree: {error}");
        }
    })
}

pub(super) fn admin_of(tree: &WorkTree, at: &Path) -> Option<PathBuf> {
    let admin = real_path(&gitdir_target(at)?).ok()?;
    let own = real_path(&tree.git_dir().join("worktrees")).ok()?;
    (admin.parent() == Some(own.as_path())).then_some(admin)
}

async fn unfinished(tree: &WorkTree, worktree: &WorkTree) -> Result<(), String> {
    let text = |error: super::command::GitError| error.to_string();
    let staged = worktree
        .read(&["diff", "--cached", "--quiet"])
        .await
        .map_err(text)?;
    match staged.code {
        Some(0) => {}
        Some(1) => return Err("it has staged changes".to_string()),
        _ => return Err(staged.failure().to_string()),
    }
    let branch = worktree
        .read(&["symbolic-ref", "--quiet", "HEAD"])
        .await
        .map_err(text)?;
    if branch.code == Some(0) {
        return Ok(());
    }
    let commit = worktree
        .read(&["rev-parse", "--verify", "HEAD^{commit}"])
        .await
        .and_then(|commit| commit.success())
        .map_err(text)?
        .line();
    let kept = tree
        .read(&["for-each-ref", "--count=1", "--contains", &commit])
        .await
        .and_then(|kept| kept.success())
        .map_err(text)?;
    if kept.line().is_empty() {
        return Err("its commit is on no branch".to_string());
    }
    Ok(())
}

impl GitService {
    pub(super) async fn marks(&self, key: &RepoKey) -> Result<Marks, StoreError> {
        if let Some(marks) = self.known_marks(key) {
            return Ok(marks);
        }
        let marks: Marks = self
            .store
            .git_worktree_marks(key.0, &key.1)
            .await?
            .into_iter()
            .map(|(path, counter, removed)| {
                let counter = counter.max(0) as u64;
                (path, Mark { counter, removed })
            })
            .collect();
        self.marks.locked().insert(key.clone(), marks.clone());
        Ok(marks)
    }

    pub(super) fn known_marks(&self, key: &RepoKey) -> Option<Marks> {
        self.marks.locked().get(key).cloned()
    }

    pub(super) async fn set_mark(
        &self,
        key: &RepoKey,
        path: &str,
        mark: Mark,
    ) -> Result<(), StoreError> {
        self.store
            .set_git_worktree_mark(
                key.0,
                &key.1,
                path,
                mark.counter as i64,
                mark.removed,
                MAX_WORKTREES,
            )
            .await?;
        self.marks.locked().remove(key);
        self.marks(key).await?;
        self.force(key);
        Ok(())
    }

    pub(super) fn said(&self, key: &RepoKey) -> BTreeMap<String, Said> {
        let mut all: BTreeMap<String, Said> = BTreeMap::new();
        for heard in self
            .peers
            .locked()
            .values()
            .filter_map(|peer| peer.heard.get(key))
        {
            for worktree in &heard.state.worktrees {
                let said = all.entry(worktree.path.clone()).or_default();
                said.present = said.present.max(Some(0));
            }
            for mark in &heard.state.marks {
                let said = all.entry(mark.path.clone()).or_default();
                let side = if mark.removed {
                    &mut said.removed
                } else {
                    &mut said.present
                };
                *side = (*side).max(Some(mark.counter));
            }
        }
        all
    }

    pub(super) async fn mark_listed(
        &self,
        key: &RepoKey,
        listed: &[WorktreeInfo],
    ) -> Result<Vec<WorktreeMark>, StoreError> {
        let marks = self.marks(key).await?;
        let said = self.said(key);
        for worktree in listed {
            let said = said.get(&worktree.path).copied().unwrap_or_default();
            let present = said.present.filter(|_| said.removal().is_none());
            let own = marks.get(&worktree.path).copied();
            let counter = match own {
                None => present.unwrap_or(0).max(1),
                Some(own) if own.removed => present
                    .filter(|present| *present >= own.counter)
                    .unwrap_or_else(|| next(own.counter.max(said.highest()))),
                Some(own) => present.unwrap_or(0).max(own.counter),
            };
            let mark = Mark {
                counter,
                removed: false,
            };
            if own != Some(mark) {
                self.set_mark(key, &worktree.path, mark).await?;
            }
        }
        let mut room = MARK_BYTES;
        Ok(self
            .marks(key)
            .await?
            .into_iter()
            .filter(|(path, mark)| {
                mark.removed || listed.iter().any(|worktree| worktree.path == *path)
            })
            .map_while(|(path, mark)| {
                room = room.checked_sub(path.len())?;
                Some(WorktreeMark {
                    path,
                    counter: mark.counter,
                    removed: mark.removed,
                })
            })
            .collect())
    }

    pub(super) async fn settle_worktrees(
        &self,
        tree: &WorkTree,
        ctx: &FolderCtx,
        key: &RepoKey,
    ) -> Result<(), StoreError> {
        if !matches!(ctx.status().state, FolderStateKind::Active)
            || has_git_entry(&tree.0) != Some(true)
        {
            return Ok(());
        }
        let marks = self.marks(key).await?;
        let said = self.said(key);
        let mut kept = BTreeMap::new();
        let mut reaped = false;
        let mut room =
            MAX_WORKTREES.saturating_sub(marks.values().filter(|mark| mark.removed).count());
        for (path, said) in &said {
            let Some(counter) = said.removal() else {
                continue;
            };
            let own = marks.get(path).copied();
            if own.is_some_and(|own| own.counter >= counter) {
                continue;
            }
            let Ok(rel) = RelativePath::try_new(path) else {
                continue;
            };
            if ctx.is_local_worktree(&rel) || target_allowed(ctx, &key.1, &rel).is_err() {
                continue;
            }
            let gone = match has_git_entry(&ctx.abs(&rel)) {
                Some(false) => true,
                Some(true) if own.is_some() => match self.reap(tree, ctx, key, &rel).await {
                    Ok(()) => {
                        tracing::info!("removed the worktree {path:?}, as another device did");
                        reaped = true;
                        true
                    }
                    Err(why) => {
                        kept.insert(path.clone(), why);
                        false
                    }
                },
                _ => false,
            };
            if gone && own.is_none() {
                if room == 0 {
                    continue;
                }
                room -= 1;
            }
            if gone {
                let removed = true;
                self.set_mark(key, path, Mark { counter, removed }).await?;
            }
        }
        self.settle_linked(tree, ctx, key, &mut kept).await;
        let mut unsettled = self.note_kept(ctx, key, kept);
        let mut unlinked = BTreeSet::new();
        let mut follow = false;
        for (path, own) in self.marks(key).await? {
            let Ok(rel) = RelativePath::try_new(&path) else {
                continue;
            };
            let said = said.get(&path).copied().unwrap_or_default();
            if ctx.is_local_worktree(&rel)
                || has_git_entry(&ctx.abs(&rel)) != Some(false)
                || (own.removed && said.present.is_none())
            {
                continue;
            }
            let rows = self
                .store
                .directory_rows(key.0, &path, &self.device)
                .await?;
            let turned = if own.removed {
                rows.live_files_from_peers
            } else {
                rows.deleted && !rows.live_files
            };
            if turned {
                let mark = Mark {
                    counter: next(own.counter.max(said.highest())),
                    removed: !own.removed,
                };
                self.set_mark(key, &path, mark).await?;
                follow |= own.removed;
            } else if rows.live_files && !own.removed {
                let mut all = self.unlinked_worktrees.locked();
                let state = all
                    .entry(key.clone())
                    .or_default()
                    .entry(path.clone())
                    .or_insert_with(|| Unlinked {
                        since: Instant::now(),
                        followed: false,
                    });
                if state.since.elapsed() < self.grace * NOTE_GRACES {
                    unsettled = true;
                } else if !state.followed {
                    state.followed = true;
                    follow = true;
                }
                unlinked.insert(path);
            }
        }
        if let Some(all) = self.unlinked_worktrees.locked().get_mut(key) {
            all.retain(|path, _| unlinked.contains(path));
        }
        if follow {
            self.follow_again(key);
        }
        if reaped {
            self.poke(key);
        }
        if unsettled {
            self.recheck_soon(key);
        }
        Ok(())
    }

    fn recheck_soon(&self, key: &RepoKey) {
        let Some(service) = self.me.upgrade() else {
            return;
        };
        if !self.rechecks.locked().insert(key.clone()) {
            return;
        }
        let key = key.clone();
        self.spawn(async move {
            let mut stop = service.stop.subscribe();
            tokio::select! {
                () = tokio::time::sleep(RECHECK_DELAY) => {}
                () = until_stopped(&mut stop) => {}
            }
            service.rechecks.locked().remove(&key);
            service.refresh(key);
        });
    }

    async fn reap(
        &self,
        tree: &WorkTree,
        ctx: &FolderCtx,
        key: &RepoKey,
        rel: &RelativePath,
    ) -> Result<(), String> {
        let at = ctx.abs(rel);
        if !tracked_worktree(&ctx.root, &at) {
            return Err("it is not a worktree of this repository".to_string());
        }
        self.check_reapable(tree, key, &at, rel.as_str(), &[".git"])
            .await?;
        remove_directory(&at).map_err(|error| error.to_string())?;
        let path = at.to_string_lossy();
        if let Err(error) = tree.write(&["worktree", "remove", "--force", &path]).await {
            tracing::warn!("could not unregister a removed worktree: {error}");
        }
        Ok(())
    }

    pub(super) async fn check_reapable(
        &self,
        tree: &WorkTree,
        key: &RepoKey,
        at: &Path,
        name: &str,
        own: &[&str],
    ) -> Result<(), String> {
        let admin = admin_of(tree, at).ok_or("it is not a worktree of this repository")?;
        if let Some(found) = leftover(at, own).map_err(|error| error.to_string())? {
            let found = found.strip_prefix(at).unwrap_or(&found).to_path_buf();
            return Err(format!("it still has files here ({})", found.display()));
        }
        if admin.join("locked").exists() {
            return Err("it is locked".to_string());
        }
        if OPERATIONS.iter().any(|name| admin.join(name).exists()) {
            return Err("a git operation is in progress".to_string());
        }
        if let Some(why) = self.refused_lately(key, name) {
            return Err(why);
        }
        if let Err(why) = unfinished(tree, &self.work_tree(at.to_path_buf())).await {
            self.kept_worktrees
                .locked()
                .entry(key.clone())
                .or_default()
                .entry(name.to_string())
                .or_insert_with(|| Kept {
                    since: Instant::now(),
                    refused: None,
                })
                .refused = Some((Instant::now(), why.clone()));
            return Err(why);
        }
        Ok(())
    }

    fn refused_lately(&self, key: &RepoKey, name: &str) -> Option<String> {
        let all = self.kept_worktrees.locked();
        let kept = all.get(key)?.get(name)?;
        let (at, why) = kept.refused.as_ref()?;
        let settled = kept.since.elapsed() >= self.grace * NOTE_GRACES;
        (settled && at.elapsed() < STATUS_INTERVAL).then(|| why.clone())
    }

    fn note_kept(&self, ctx: &FolderCtx, key: &RepoKey, kept: BTreeMap<String, String>) -> bool {
        let mut waiting = false;
        let mut all = self.kept_worktrees.locked();
        let since = all.entry(key.clone()).or_default();
        since.retain(|path, _| {
            let still = kept.contains_key(path);
            if !still {
                ctx.set_git_note(GitNote::Worktree, &note_key(&key.1, path), None);
            }
            still
        });
        for (path, why) in kept {
            let started = since
                .entry(path.clone())
                .or_insert_with(|| Kept {
                    since: Instant::now(),
                    refused: None,
                })
                .since;
            if started.elapsed() < self.grace * NOTE_GRACES {
                waiting = true;
            } else {
                ctx.set_git_note(
                    GitNote::Worktree,
                    &note_key(&key.1, &path),
                    Some(format!(
                        "worktree removed on another device, kept here: {path}: {why}"
                    )),
                );
            }
        }
        if since.is_empty() {
            all.remove(key);
        }
        waiting
    }
}
