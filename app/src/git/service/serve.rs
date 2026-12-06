use super::command::{GitEnv, git};
use super::pipe::proxy;
use crate::folder::{FolderCtx, FolderRegistry, FolderStateKind};
use crate::git::{BoundaryCache, RepoKind, repo_kind, within_boundary};
use crate::net::git_port::GitPipe;
use crate::net::link::{BoxRecv, BoxSend};
use crate::net::messages::{GitOpen, GitReply, GitService};
use crate::net::session_types::CloseSignal;
use crate::util::paths::RelativePath;
use async_trait::async_trait;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Child;
use tokio::time::timeout;

const EXIT_GRACE: Duration = Duration::from_secs(5);
const UPLOAD_PACK_CONFIG: [&str; 14] = [
    "-c",
    "uploadpack.keepAlive=5",
    "-c",
    "uploadpack.allowAnySHA1InWant=false",
    "-c",
    "uploadpack.allowReachableSHA1InWant=false",
    "-c",
    "uploadpack.allowTipSHA1InWant=false",
    "-c",
    "uploadpack.hideRefs=refs",
    "-c",
    "uploadpack.hideRefs=!refs/heads",
    "upload-pack",
    "--strict",
];

pub(super) fn repo_path(repo: &str) -> Option<Option<RelativePath>> {
    if repo.is_empty() {
        return Some(None);
    }
    RelativePath::try_new(repo)
        .ok()
        .filter(|path| path.as_str() == repo)
        .map(Some)
}

pub(super) fn real_directories(root: &Path, path: &RelativePath) -> bool {
    let mut current = root.to_path_buf();
    for component in path.as_str().split('/') {
        current.push(component);
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return false,
            Err(error) => return error.kind() == std::io::ErrorKind::NotFound,
        }
    }
    true
}

fn known_repo(ctx: &FolderCtx, repo: &str) -> Option<PathBuf> {
    let path = repo_path(repo)?;
    if !ctx
        .repos()
        .iter()
        .any(|known| known.path == path && known.kind == RepoKind::Repository)
    {
        return None;
    }
    let directory = match &path {
        None => ctx.root.clone(),
        Some(path) => {
            if !real_directories(&ctx.root, path)
                || within_boundary(&ctx.root, path, true, &mut BoundaryCache::default())
            {
                return None;
            }
            ctx.abs(path)
        }
    };
    (repo_kind(&directory) == Some(RepoKind::Repository)).then_some(directory)
}

pub(super) fn serve(
    registry: &FolderRegistry,
    env: &GitEnv,
    request: &GitOpen,
) -> Result<Box<dyn GitPipe>, GitReply> {
    let ctx = registry.get(request.folder_id).ok_or(GitReply::NotARepo)?;
    if matches!(ctx.status().state, FolderStateKind::Paused(_)) {
        return Err(GitReply::Busy);
    }
    let repo = known_repo(&ctx, &request.repo).ok_or(GitReply::NotARepo)?;
    let mut command = git(env);
    match request.service {
        GitService::UploadPack => command.args(UPLOAD_PACK_CONFIG).arg("--"),
    };
    command
        .arg(repo.join(".git"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    match command.spawn() {
        Ok(child) => Ok(Box::new(UploadPack(child))),
        Err(error) => {
            tracing::warn!("could not start git upload-pack: {error}");
            Err(GitReply::Busy)
        }
    }
}

struct UploadPack(Child);

#[async_trait]
impl GitPipe for UploadPack {
    async fn run(self: Box<Self>, mut tx: BoxSend, rx: BoxRecv, close: CloseSignal) {
        let mut child = self.0;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            tx.reset_stream();
            return;
        };
        let piped = tokio::select! {
            result = proxy(rx, stdin, stdout, &mut tx) => result.is_ok(),
            _ = close.wait() => false,
        };
        if !piped {
            tx.reset_stream();
            let _ = child.kill().await;
        } else if timeout(EXIT_GRACE, child.wait()).await.is_err() {
            let _ = child.kill().await;
        }
    }
}
