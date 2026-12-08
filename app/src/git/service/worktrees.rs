use super::command::{GitEnv, GitError, WorkTree};
use super::fetch::SyncError;
use super::state::{RawWorktree, note_key, relative_to, worktree_list};
use super::{GitService, RepoKey};
use crate::folder::FolderCtx;
use crate::folder::GitNote;
use crate::git::{RepoKind, repo_kind};
use crate::net::messages::{Head, RepoState};
use crate::util::paths::RelativePath;
use crate::util::sync::MutexExt as _;
use getrandom::fill as random_bytes;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const TMP_PREFIX: &str = "wt-";

fn kept_note(path: &str, why: &str) -> String {
    format!("worktree not linked: {path}: {why}")
}

fn random_suffix() -> String {
    let mut bytes = [0u8; 8];
    random_bytes(&mut bytes).ok();
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn target_of(head: &Head) -> Option<(String, bool)> {
    match head {
        Head::Branch(name, _) => Some((name.clone(), false)),
        Head::Detached(oid) => Some((oid.clone(), true)),
        Head::Unborn(_) => None,
    }
}

async fn add_worktree(
    tree: &WorkTree,
    ctx: &FolderCtx,
    target: &(String, bool),
    at: &Path,
) -> Result<(), GitError> {
    let (reference, detach) = target;
    let mut args: Vec<&str> = vec!["worktree", "add", "--relative-paths", "--no-checkout"];
    if *detach {
        args.push("--detach");
    }
    let text = at.to_string_lossy().into_owned();
    args.push(&text);
    args.push(reference);
    match tree.write(&args).await {
        Ok(_) => return Ok(()),
        Err(error) => {
            let occupied = std::fs::symlink_metadata(at).is_ok()
                || error.to_string().contains("already exists");
            if !occupied {
                return Err(error);
            }
        }
    }
    let temp = ctx
        .tmp_dir()
        .join(format!("{TMP_PREFIX}{}", random_suffix()));
    let _ = std::fs::create_dir_all(ctx.tmp_dir());
    let mut recovery: Vec<&str> = vec!["worktree", "add", "--relative-paths", "--no-checkout"];
    if *detach {
        recovery.push("--detach");
    }
    let temp_text = temp.to_string_lossy().into_owned();
    recovery.push(&temp_text);
    recovery.push(reference);
    tree.write(&recovery).await?;
    let pointer = temp.join(".git");
    let placed = at.join(".git");
    if std::fs::rename(&pointer, &placed).is_err() {
        let _ = std::fs::remove_file(&placed);
        std::fs::rename(&pointer, &placed).map_err(GitError::Io)?;
    }
    let _ = std::fs::remove_dir(&temp);
    tree.write(&["worktree", "repair", "--relative-paths", &text])
        .await?;
    if repo_kind(at) != Some(RepoKind::LinkedWorktree) {
        return Err(GitError::Failed("the worktree did not link".to_string()));
    }
    Ok(())
}

async fn refresh_index(at: &Path, env: &GitEnv, retries: &Arc<[Duration]>) {
    let worktree = WorkTree::with_retries(at.to_path_buf(), env.clone(), retries.clone());
    if let Err(error) = worktree
        .write(&["reset", "--mixed", "--quiet", "HEAD"])
        .await
    {
        tracing::debug!("worktree index refresh failed: {error}");
    }
}

async fn is_clean(at: &Path, env: &GitEnv, retries: &Arc<[Duration]>) -> bool {
    let worktree = WorkTree::with_retries(at.to_path_buf(), env.clone(), retries.clone());
    worktree
        .read(&["status", "--porcelain"])
        .await
        .and_then(|status| status.success())
        .is_ok_and(|status| status.stdout.iter().all(|byte| byte.is_ascii_whitespace()))
}

fn only_git_pointer(at: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(at) else {
        return false;
    };
    entries
        .filter_map(|entry| entry.ok())
        .all(|entry| entry.file_name() == *".git")
}

impl GitService {
    pub(super) fn announced_worktrees(&self, key: &RepoKey) -> Vec<String> {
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
        {
            let peers = self.peers.locked();
            for peer in peers.values() {
                for (key, heard) in &peer.heard {
                    if key.0 != folder_id {
                        continue;
                    }
                    for worktree in &heard.state.worktrees {
                        if let Ok(rel) = RelativePath::try_new(&worktree.path) {
                            paths.insert(rel);
                        }
                    }
                }
            }
        }
        paths.retain(|rel| {
            !ctx.is_local_worktree(rel)
                && std::fs::symlink_metadata(ctx.abs(rel).join(".git")).is_err()
        });
        ctx.set_pending_worktrees(paths);
    }

    pub(super) async fn apply(
        &self,
        tree: &WorkTree,
        ctx: &FolderCtx,
        key: &RepoKey,
        state: &RepoState,
        env: &GitEnv,
        retries: &Arc<[Duration]>,
    ) -> Result<(), SyncError> {
        let mut failed = false;
        for worktree in &state.worktrees {
            let Ok(rel) = RelativePath::try_new(&worktree.path) else {
                continue;
            };
            if ctx.is_local_worktree(&rel) {
                continue;
            }
            let Some((reference, detach)) = target_of(&worktree.head) else {
                continue;
            };
            let abs = ctx.abs(&rel);
            if repo_kind(&abs).is_some() {
                ctx.set_git_note(GitNote::Worktree, &note_key(&key.1, rel.as_str()), None);
                continue;
            }
            match add_worktree(tree, ctx, &(reference, detach), &abs).await {
                Ok(()) => {
                    refresh_index(&abs, env, retries).await;
                    self.clear_note(ctx, &key.1, rel.as_str());
                }
                Err(error) => {
                    failed = true;
                    ctx.set_git_note(
                        GitNote::Worktree,
                        &note_key(&key.1, rel.as_str()),
                        Some(kept_note(rel.as_str(), &error.to_string())),
                    );
                }
            }
        }
        self.refresh_pending(ctx.spec.folder_id);
        if self.announced(key) {
            self.remove_unannounced(tree, ctx, key, env, retries).await;
        }
        if failed {
            return Err(SyncError::Worktree(key.1.clone()));
        }
        Ok(())
    }

    fn clear_note(&self, ctx: &FolderCtx, repo: &str, path: &str) {
        ctx.set_git_note(GitNote::Worktree, &note_key(repo, path), None);
        ctx.set_git_note(GitNote::WorktreeKeep, &note_key(repo, path), None);
    }

    async fn remove_unannounced(
        &self,
        tree: &WorkTree,
        ctx: &FolderCtx,
        key: &RepoKey,
        env: &GitEnv,
        retries: &Arc<[Duration]>,
    ) {
        let listed = match worktree_list(tree).await {
            Ok(listed) => listed,
            Err(_) => return,
        };
        let announced = self.announced_worktrees(key);
        eprintln!(
            "REMOVAL listed={:?} announced={announced:?}",
            listed
                .iter()
                .map(|raw| (raw.abs.to_string_lossy().into_owned(), raw.prunable))
                .collect::<Vec<_>>()
        );
        for RawWorktree { abs, bare, .. } in listed {
            let Some(rel) = relative_to(ctx, &abs) else {
                continue;
            };
            if bare
                || abs == tree.0
                || !abs.starts_with(&ctx.root)
                || ctx.is_local_worktree(&rel)
                || announced.iter().any(|path| *path == rel.as_str())
            {
                continue;
            }
            let gone = std::fs::symlink_metadata(&abs).is_err();
            let pointer_only = !gone && only_git_pointer(&abs);
            let clean = !gone && !pointer_only && is_clean(&abs, env, retries).await;
            if !gone && !pointer_only && !clean {
                ctx.set_git_note(
                    GitNote::WorktreeKeep,
                    &note_key(&key.1, rel.as_str()),
                    Some(format!("worktree kept, not clean: {}", rel.as_str())),
                );
                continue;
            }
            let text = abs.to_string_lossy().into_owned();
            let mut args: Vec<&str> = vec!["worktree", "remove"];
            if pointer_only {
                args.push("--force");
            }
            args.push(&text);
            match tree.write(&args).await {
                Ok(_) => {
                    self.clear_note(ctx, &key.1, rel.as_str());
                    tracing::info!("removed the unannounced worktree {}", rel.as_str());
                }
                Err(error) => {
                    ctx.set_git_note(
                        GitNote::WorktreeKeep,
                        &note_key(&key.1, rel.as_str()),
                        Some(format!("worktree kept: {}: {error}", rel.as_str())),
                    );
                }
            }
        }
        self.refresh_pending(ctx.spec.folder_id);
    }
}
