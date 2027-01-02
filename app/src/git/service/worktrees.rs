use super::announce::has_git_entry;
use super::command::{GitEnv, GitError, WorkTree};
use super::fetch::SyncError;
use super::marks::{Mark, wanted};
use super::state::note_key;
use super::{GitService, RepoKey};
use crate::folder::commit::check_ancestors;
use crate::folder::{FolderCtx, GitNote, is_permanently_excluded};
use crate::git::{RepoKind, repo_kind};
use crate::model::DeviceId;
use crate::net::messages::{Head, RepoState};
use crate::util::paths::{RelativePath, real_path};
use crate::util::sync::MutexExt as _;
use getrandom::fill as random_bytes;
use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const TMP_PREFIX: &str = "wt-";

fn random_suffix() -> Result<String, getrandom::Error> {
    let mut bytes = [0u8; 8];
    random_bytes(&mut bytes)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

pub(super) fn target_of(head: &Head) -> Option<(String, bool)> {
    match head {
        Head::Branch(name, _) => Some((name.clone(), false)),
        Head::Detached(oid) => Some((oid.clone(), true)),
        Head::Unborn(_) => None,
    }
}

fn refused(ctx: &FolderCtx, repo: &str, path: &RelativePath, why: &str) {
    ctx.set_git_note(
        GitNote::Worktree,
        &note_key(repo, path.as_str()),
        Some(format!("worktree not linked: {}: {why}", path.as_str())),
    );
}

fn in_another_repo(ctx: &FolderCtx, repo: &str, rel: &RelativePath) -> bool {
    let holds = |outer: &str, inner: &str| {
        outer.is_empty()
            || inner == outer
            || inner
                .strip_prefix(outer)
                .is_some_and(|rest| rest.starts_with('/'))
    };
    let repos = ctx.repos();
    let paths = repos
        .iter()
        .filter(|known| known.kind == RepoKind::Repository)
        .map(|known| known.path.as_ref().map_or("", |path| path.as_str()));
    let mut owner = None;
    for path in paths.chain([repo]) {
        if !path.is_empty() && holds(rel.as_str(), path) {
            return true;
        }
        if holds(path, rel.as_str()) && owner.is_none_or(|known: &str| known.len() < path.len()) {
            owner = Some(path);
        }
    }
    owner.is_some_and(|owner| owner != repo)
}

pub(super) fn target_allowed(
    ctx: &FolderCtx,
    repo: &str,
    rel: &RelativePath,
) -> Result<(), String> {
    if crate::git::is_never_synced(rel) {
        return Err("the path contains .git".to_string());
    }
    if is_permanently_excluded(rel) {
        return Err("the path is permanently excluded".to_string());
    }
    if in_another_repo(ctx, repo, rel) {
        return Err("the path is in another repository".to_string());
    }
    check_ancestors(&ctx.root, rel)?;
    if std::fs::symlink_metadata(ctx.abs(rel)).is_ok_and(|meta| !meta.is_dir()) {
        return Err(format!("{} is a symlink or not a directory", rel.as_str()));
    }
    Ok(())
}

fn registered(tree: &WorkTree, at: &Path) -> Option<PathBuf> {
    let at = real_path(at).ok()?;
    std::fs::read_dir(tree.git_dir().join("worktrees"))
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .find(|admin| {
            std::fs::read_to_string(admin.join("gitdir"))
                .ok()
                .and_then(|target| {
                    let pointer = admin.join(target.trim_end());
                    real_path(pointer.parent()?).ok()
                })
                .is_some_and(|directory| directory == at)
        })
}

async fn relink(tree: &WorkTree, at: &Path, admin: &Path) -> Result<(), GitError> {
    let pointer = at.join(".git");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&pointer)?;
    let written = writeln!(file, "gitdir: {}", admin.display());
    drop(file);
    let path = at.to_string_lossy();
    let repaired = match written {
        Ok(()) => tree
            .write(&["worktree", "repair", "--relative-paths", &path])
            .await
            .map(|_| ()),
        Err(error) => Err(error.into()),
    };
    if repaired.is_err() {
        let _ = std::fs::remove_file(&pointer);
    }
    repaired
}

enum Linked {
    New,
    Again,
}

async fn add_worktree(
    tree: &WorkTree,
    ctx: &FolderCtx,
    repo: &str,
    rel: &RelativePath,
    target: &(String, bool),
    at: &Path,
) -> Result<Linked, GitError> {
    let (reference, detach) = target;
    let mut args: Vec<&str> = vec!["worktree", "add", "--relative-paths", "--no-checkout"];
    if *detach {
        args.push("--detach");
    }
    let text = at.to_string_lossy().into_owned();
    args.push(&text);
    args.push(reference);
    if has_git_entry(at) == Some(false)
        && let Some(admin) = registered(tree, at)
        && std::fs::remove_dir(at).is_err()
        && at.is_dir()
    {
        relink(tree, at, &admin).await?;
        return Ok(Linked::Again);
    }
    let mut added = tree.write(&args).await;
    if added
        .as_ref()
        .is_err_and(|error| error.to_string().contains("already registered"))
        && has_git_entry(at) == Some(false)
    {
        tree.write(&["worktree", "remove", "--force", &text])
            .await?;
        added = tree.write(&args).await;
    }
    match added {
        Ok(_) => {
            if let Err(why) = target_allowed(ctx, repo, rel) {
                return Err(GitError::Failed(why));
            }
            return Ok(Linked::New);
        }
        Err(error) => {
            let occupied = std::fs::symlink_metadata(at).is_ok()
                || error.to_string().contains("already exists");
            if !occupied {
                return Err(error);
            }
        }
    }
    if std::fs::symlink_metadata(at.join(".git")).is_ok() {
        return Err(GitError::Failed(format!(
            "{} already holds a .git entry",
            text
        )));
    }
    if let Err(why) = target_allowed(ctx, repo, rel) {
        return Err(GitError::Failed(why));
    }
    let suffix = random_suffix().map_err(|error| GitError::Failed(error.to_string()))?;
    let temp = ctx.tmp_dir().join(format!("{TMP_PREFIX}{suffix}"));
    let _ = std::fs::create_dir_all(ctx.tmp_dir());
    let mut recovery: Vec<&str> = vec!["worktree", "add", "--relative-paths", "--no-checkout"];
    if *detach {
        recovery.push("--detach");
    }
    let temp_text = temp.to_string_lossy().into_owned();
    recovery.push(&temp_text);
    recovery.push(reference);
    if let Err(error) = tree.write(&recovery).await {
        let _ = tree
            .write(&["worktree", "remove", "--force", &temp_text])
            .await;
        let _ = tree.write(&["worktree", "prune"]).await;
        return Err(error);
    }
    if let Err(why) = target_allowed(ctx, repo, rel) {
        let _ = tree
            .write(&["worktree", "remove", "--force", &temp_text])
            .await;
        let _ = tree.write(&["worktree", "prune"]).await;
        return Err(GitError::Failed(why));
    }
    let placed = at.join(".git");
    let moved = crate::folder::sys::rename_noreplace(&temp.join(".git"), &placed);
    if moved.is_err() {
        let _ = tree
            .write(&["worktree", "remove", "--force", &temp_text])
            .await;
        let _ = tree.write(&["worktree", "prune"]).await;
        return Err(GitError::Failed(format!(
            "could not move the worktree pointer into {text}"
        )));
    }
    let _ = std::fs::remove_dir(&temp);
    if let Err(why) = target_allowed(ctx, repo, rel) {
        let _ = std::fs::remove_file(&placed);
        let _ = tree.write(&["worktree", "prune"]).await;
        return Err(GitError::Failed(why));
    }
    if let Err(error) = tree
        .write(&["worktree", "repair", "--relative-paths", &text])
        .await
    {
        let _ = std::fs::remove_file(&placed);
        let _ = tree.write(&["worktree", "prune"]).await;
        return Err(error);
    }
    if repo_kind(at) != Some(RepoKind::LinkedWorktree) {
        return Err(GitError::Failed("the worktree did not link".to_string()));
    }
    Ok(Linked::New)
}

pub(super) async fn refresh_index(at: &Path, env: &GitEnv, retries: &Arc<[Duration]>) {
    let worktree = WorkTree::with_retries(at.to_path_buf(), env.clone(), retries.clone());
    if let Err(error) = worktree
        .write(&["reset", "--mixed", "--quiet", "HEAD", "--"])
        .await
    {
        tracing::debug!("worktree index refresh failed: {error}");
    }
}

impl GitService {
    pub(crate) fn announced_worktrees(&self, key: &RepoKey) -> Vec<String> {
        self.peers
            .locked()
            .values()
            .flat_map(|peer| peer.heard.get(key))
            .flat_map(|heard| heard.state.worktrees.iter().map(|w| w.path.clone()))
            .collect()
    }

    pub(crate) fn refresh_pending(&self, folder_id: crate::model::FolderId) {
        let Some(ctx) = self.registry.get(folder_id) else {
            return;
        };
        let mut paths = BTreeSet::new();
        let mut keys = BTreeSet::new();
        {
            let peers = self.peers.locked();
            for peer in peers.values() {
                for (key, heard) in &peer.heard {
                    if key.0 != folder_id {
                        continue;
                    }
                    if !heard.state.worktrees.is_empty() {
                        keys.insert(key.clone());
                    }
                }
            }
        }
        for key in keys {
            let marks = self.known_marks(&key).unwrap_or_default();
            for (path, said) in self.said(&key) {
                let Ok(rel) = RelativePath::try_new(&path) else {
                    continue;
                };
                let at = ctx.abs(&rel);
                if !ctx.is_local_worktree(&rel)
                    && std::fs::symlink_metadata(at.join(".git")).is_err()
                    && wanted(marks.get(&path).copied(), said, at.exists())
                {
                    paths.insert(rel);
                }
            }
        }
        ctx.set_pending_worktrees(paths);
    }

    pub(super) async fn apply(
        &self,
        tree: &WorkTree,
        ctx: &FolderCtx,
        key: &RepoKey,
        device: DeviceId,
        state: &RepoState,
    ) -> Result<(), SyncError> {
        self.settle_worktrees(tree, ctx, key).await?;
        let marks = self.marks(key).await?;
        let said = self.said(key);
        let mut failed = false;
        for worktree in &state.worktrees {
            let Ok(rel) = RelativePath::try_new(&worktree.path) else {
                continue;
            };
            if ctx.is_local_worktree(&rel) {
                continue;
            }
            let abs = ctx.abs(&rel);
            let own = marks.get(&worktree.path).copied();
            let said = said.get(&worktree.path).copied().unwrap_or_default();
            if !wanted(own, said, abs.exists()) {
                continue;
            }
            let Some((reference, detach)) = target_of(&worktree.head) else {
                continue;
            };
            if let Err(why) = target_allowed(ctx, &key.1, &rel) {
                refused(ctx, &key.1, &rel, &why);
                self.track_refused(key, &rel);
                continue;
            }
            self.forget_refused(ctx, key, &rel);
            if repo_kind(&abs).is_some() {
                self.clear_note(ctx, &key.1, rel.as_str());
                continue;
            }
            match add_worktree(tree, ctx, &key.1, &rel, &(reference, detach), &abs).await {
                Ok(linked) => {
                    if matches!(linked, Linked::New) {
                        refresh_index(&abs, &self.env, &self.lock_retries).await;
                    }
                    self.forget_refused(ctx, key, &rel);
                    let counter = own.map_or(1, |own| own.counter).max(said.highest());
                    let removed = false;
                    self.set_mark(key, &worktree.path, Mark { counter, removed })
                        .await?;
                }
                Err(error) => {
                    failed = true;
                    refused(ctx, &key.1, &rel, &error.to_string());
                }
            }
        }
        failed |= !self.place_linked(tree, ctx, key, device, state).await?;
        let announced = self.announced_worktrees(key);
        self.sweep_refused(ctx, key, &announced);
        self.refresh_pending(ctx.spec.folder_id);
        if failed {
            return Err(SyncError::Worktree(key.1.clone()));
        }
        Ok(())
    }

    fn clear_note(&self, ctx: &FolderCtx, repo: &str, path: &str) {
        ctx.set_git_note(GitNote::Worktree, &note_key(repo, path), None);
    }

    fn track_refused(&self, key: &RepoKey, rel: &RelativePath) {
        self.refused
            .locked()
            .entry(key.clone())
            .or_default()
            .insert(rel.clone());
    }

    fn forget_refused(&self, ctx: &FolderCtx, key: &RepoKey, rel: &RelativePath) {
        {
            let mut map = self.refused.locked();
            if let Some(paths) = map.get_mut(key) {
                paths.remove(rel);
                if paths.is_empty() {
                    map.remove(key);
                }
            }
        }
        self.clear_note(ctx, &key.1, rel.as_str());
    }

    fn sweep_refused(&self, ctx: &FolderCtx, key: &RepoKey, announced: &[String]) {
        let mut map = self.refused.locked();
        let Some(paths) = map.get_mut(key) else {
            return;
        };
        paths.retain(|rel| {
            let still = announced.iter().any(|path| path == rel.as_str());
            if !still {
                ctx.set_git_note(GitNote::Worktree, &note_key(&key.1, rel.as_str()), None);
            }
            still
        });
        if paths.is_empty() {
            map.remove(key);
        }
    }
}
