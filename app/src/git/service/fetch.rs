use super::command::{GitEnv, GitError, WorkTree, git, run};
use super::helper::SOCKET_ENV;
use super::serve::{real_directories, repo_path};
use crate::folder::ignore::{ChainCache, IgnoreRules};
use crate::folder::{FolderCtx, FolderMsg, FolderRegistry, is_permanently_excluded, marker};
use crate::git::{
    BoundaryCache, GitCapability, RepoKind, is_bare_repository, repo_kind, within_boundary,
};
use crate::net::messages::{ObjectFormat, RepoState};
use crate::store::{Store, StoreError};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;

#[derive(Debug, Error)]
pub(super) enum SyncError {
    #[error("{0}")]
    Skipped(&'static str),
    #[error("git remote {0} is already configured, so Synche does not fetch into it")]
    RemoteTaken(String),
    #[error("a worktree of {0} could not be linked")]
    Worktree(String),
    #[error(transparent)]
    Git(#[from] GitError),
    #[error(transparent)]
    Store(#[from] StoreError),
}

#[derive(Debug, Clone)]
pub(super) struct HelperPaths {
    pub bin_dir: PathBuf,
    pub address: OsString,
}

fn work_tree(
    ctx: &FolderCtx,
    repo: &str,
    env: &GitEnv,
    retries: &Arc<[Duration]>,
) -> Result<WorkTree, SyncError> {
    let path = repo_path(repo).ok_or(SyncError::Skipped("not a repository path"))?;
    let directory = match &path {
        None => ctx.root.clone(),
        Some(path) => {
            if is_permanently_excluded(path) {
                return Err(SyncError::Skipped("the path is reserved"));
            }
            if !real_directories(&ctx.root, path) {
                return Err(SyncError::Skipped("the path runs through a non-directory"));
            }
            if within_boundary(&ctx.root, path, true, &mut BoundaryCache::default()) {
                return Err(SyncError::Skipped(
                    "the path is behind a repository boundary",
                ));
            }
            let rules = IgnoreRules::new(ctx.spec.ignore_patterns.clone());
            if rules
                .decide(&ctx.root, path, true, &mut ChainCache::new())
                .is_ignored()
            {
                return Err(SyncError::Skipped("the path is ignored"));
            }
            ctx.abs(path)
        }
    };
    if std::fs::symlink_metadata(&directory).is_ok() && !spelled_as_on_disk(&ctx.root, &directory) {
        return Err(SyncError::Skipped(
            "the path is not spelled as it is on disk",
        ));
    }
    if is_bare_repository(&directory) {
        return Err(SyncError::Skipped("the path is a bare repository"));
    }
    if std::fs::symlink_metadata(directory.join(".git")).is_ok()
        && repo_kind(&directory) != Some(RepoKind::Repository)
    {
        return Err(SyncError::Skipped("the path is not an ordinary repository"));
    }
    Ok(WorkTree::with_retries(
        directory,
        env.clone(),
        retries.clone(),
    ))
}

fn spelled_as_on_disk(root: &Path, directory: &Path) -> bool {
    let Ok(relative) = directory.strip_prefix(root) else {
        return false;
    };
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let Ok(entries) = std::fs::read_dir(&current) else {
            return false;
        };
        if !entries
            .flatten()
            .any(|entry| entry.file_name() == component.as_os_str())
        {
            return false;
        }
        current.push(component);
    }
    true
}

pub(super) async fn prepare(
    ctx: &FolderCtx,
    registry: &FolderRegistry,
    store: &Store,
    state: &RepoState,
    capability: GitCapability,
    env: &GitEnv,
    retries: &Arc<[Duration]>,
) -> Result<WorkTree, SyncError> {
    let tree = work_tree(ctx, &state.repo, env, retries)?;
    if std::fs::symlink_metadata(tree.0.join(".git")).is_err() {
        let folder_id = ctx.spec.folder_id;
        if store.knows_git_repo(folder_id, &state.repo).await? {
            return Err(SyncError::Skipped("the repository was removed here"));
        }
        if !std::fs::symlink_metadata(&tree.0).is_ok_and(|meta| meta.is_dir()) {
            return Err(SyncError::Skipped("the directory has not arrived yet"));
        }
        init(&tree, state.object_format).await?;
        store.save_git_repo(folder_id, &state.repo, false).await?;
        match repo_path(&state.repo).flatten() {
            None => {
                marker::write_exclude_line(&ctx.root, capability);
                ctx.push_hints(true, []);
            }
            Some(path) => ctx.push_hints(false, [path]),
        }
        if let Some(folder) = registry.sender(ctx.spec.folder_id) {
            let _ = folder.try_send(FolderMsg::Wake);
        }
    }
    Ok(tree)
}

async fn init(tree: &WorkTree, format: ObjectFormat) -> Result<(), GitError> {
    let mut command = git(&tree.1);
    command
        .current_dir(&tree.0)
        .args(["init", "--quiet", "--template="])
        .arg(format!("--object-format={}", format.name()))
        .arg("--")
        .arg(".");
    run(command).await?.success()?;
    tree.write(&["config", "core.autocrlf", "input"]).await?;
    Ok(())
}

pub(super) async fn fetch(
    tree: &WorkTree,
    url: &str,
    remote: &str,
    helper: &HelperPaths,
) -> Result<(), SyncError> {
    let configured = tree.read(&["remote"]).await?.success()?;
    if String::from_utf8_lossy(&configured.stdout)
        .lines()
        .any(|name| name.to_lowercase() == remote.to_lowercase())
    {
        return Err(SyncError::RemoteTaken(remote.to_string()));
    }
    pull(
        tree,
        url,
        &format!("+refs/heads/*:refs/remotes/{remote}/*"),
        helper,
    )
    .await
}

pub(super) async fn pull(
    tree: &WorkTree,
    url: &str,
    refspec: &str,
    helper: &HelperPaths,
) -> Result<(), SyncError> {
    let inherited = std::env::var_os("PATH").filter(|path| !path.is_empty());
    let search = std::env::join_paths(
        std::iter::once(helper.bin_dir.clone())
            .chain(inherited.iter().flat_map(std::env::split_paths)),
    )
    .map_err(|error| GitError::Failed(error.to_string()))?;
    tree.write_unbounded(|| {
        let mut command = tree.command();
        command
            .args(["-c", "protocol.synche.allow=always"])
            .args(["-c", "fetch.fsckObjects=true"])
            .args(["-c", "protocol.version=0"])
            .args(["-c", "fetch.pruneTags=false"])
            .args([
                "fetch",
                "--quiet",
                "--no-tags",
                "--prune",
                "--no-write-fetch-head",
                "--no-recurse-submodules",
                "--no-auto-maintenance",
                "--",
            ])
            .args([url, refspec])
            .env("PATH", &search)
            .env(SOCKET_ENV, &helper.address);
        command
    })
    .await?;
    Ok(())
}
