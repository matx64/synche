use super::command::{GitError, WorkTree, git, run};
use super::helper::SOCKET_ENV;
use super::serve::{real_directories, repo_path};
use crate::folder::ignore::{ChainCache, IgnoreRules};
use crate::folder::{FolderCtx, FolderMsg, FolderRegistry, is_permanently_excluded, marker};
use crate::git::{
    BoundaryCache, GitCapability, RepoKind, is_bare_repository, repo_kind, within_boundary,
};
use crate::net::messages::{ObjectFormat, RepoState};
use crate::store::StoreError;
use std::ffi::OsString;
use std::path::PathBuf;
use thiserror::Error;

const NO_HOOKS: &str = "core.hooksPath=/dev/null";

#[derive(Debug, Error)]
pub(super) enum SyncError {
    #[error("{0}")]
    Skipped(&'static str),
    #[error("git remote {0} is already configured, so Synche does not fetch into it")]
    RemoteTaken(String),
    #[error(transparent)]
    Git(#[from] GitError),
    #[error(transparent)]
    Store(#[from] StoreError),
}

#[derive(Debug, Clone)]
pub(super) struct HelperPaths {
    pub bin_dir: PathBuf,
    pub socket: PathBuf,
}

fn work_tree(ctx: &FolderCtx, repo: &str) -> Result<WorkTree, SyncError> {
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
    if is_bare_repository(&directory) {
        return Err(SyncError::Skipped("the path is a bare repository"));
    }
    if std::fs::symlink_metadata(directory.join(".git")).is_ok()
        && repo_kind(&directory) != Some(RepoKind::Repository)
    {
        return Err(SyncError::Skipped("the path is not an ordinary repository"));
    }
    Ok(WorkTree(directory))
}

pub(super) async fn prepare(
    ctx: &FolderCtx,
    registry: &FolderRegistry,
    state: &RepoState,
    capability: GitCapability,
) -> Result<WorkTree, SyncError> {
    let tree = work_tree(ctx, &state.repo)?;
    if std::fs::symlink_metadata(tree.0.join(".git")).is_err() {
        init(&tree, state.object_format).await?;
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
    let mut command = git();
    command
        .args(["-c", NO_HOOKS, "init", "--quiet"])
        .arg(format!("--object-format={}", format.name()))
        .arg("--")
        .arg(&tree.0);
    run(command).await?.success()?;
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
    let mut search = OsString::from(&helper.bin_dir);
    if let Some(path) = std::env::var_os("PATH") {
        search.push(":");
        search.push(path);
    }
    let refspec = format!("+refs/heads/*:refs/remotes/{remote}/*");
    tree.write(|| {
        let mut command = tree.command();
        command
            .args(["-c", NO_HOOKS])
            .args(["-c", "protocol.synche.allow=always"])
            .args(["-c", "protocol.version=2"])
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
            .args([url, &refspec])
            .env("PATH", &search)
            .env(SOCKET_ENV, &helper.socket);
        command
    })
    .await?;
    Ok(())
}
