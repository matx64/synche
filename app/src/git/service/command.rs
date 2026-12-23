use crate::git::{NO_REPO_PROGRAMS, gitdir_target};
use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
const TERMINATE_GRACE: Duration = Duration::from_secs(5);
const INDEX_LOCK: &str = "index.lock";
const MAX_ERROR_CHARS: usize = 400;
const INHERITED: [&str; 12] = [
    "GIT_ALLOW_PROTOCOL",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_PARAMETERS",
    "GIT_DIR",
    "GIT_INDEX_FILE",
    "GIT_NAMESPACE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PROTOCOL",
    "GIT_SHALLOW_FILE",
    "GIT_WORK_TREE",
];

#[derive(Debug, Error)]
pub(super) enum GitError {
    #[error("waiting for git lock")]
    Locked { ran: bool },
    #[error("git timed out")]
    TimedOut,
    #[error("git failed: {0}")]
    Failed(String),
    #[error(transparent)]
    Io(#[from] io::Error),
}

pub(super) struct Finished {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

impl Finished {
    pub(super) fn success(self) -> Result<Finished, GitError> {
        if self.code == Some(0) {
            Ok(self)
        } else {
            Err(self.failure())
        }
    }

    pub(super) fn failure(&self) -> GitError {
        let text = self.stderr.trim();
        let skip = text.chars().count().saturating_sub(MAX_ERROR_CHARS);
        GitError::Failed(text.chars().skip(skip).collect())
    }

    pub(super) fn line(&self) -> String {
        String::from_utf8_lossy(&self.stdout).trim_end().to_string()
    }

    fn lost_a_lock(&self) -> bool {
        self.code != Some(0) && self.stderr.contains(".lock") && self.stderr.contains("File exists")
    }
}

pub(super) type GitEnv = Arc<[(OsString, OsString)]>;

pub(super) fn git(env: &GitEnv) -> Command {
    let mut command = Command::new("git");
    for name in INHERITED {
        command.env_remove(name);
    }
    command
        .args(NO_REPO_PROGRAMS)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .env("GIT_COMMITTER_NAME", "Synche")
        .env("GIT_COMMITTER_EMAIL", "synche@localhost")
        .envs(env.iter().map(|(name, value)| (name, value)))
        .stdin(Stdio::null())
        .kill_on_drop(true);
    command
}

#[derive(Debug, Clone)]
pub(crate) struct WorkTree(pub PathBuf, pub GitEnv, pub Arc<[Duration]>);

impl WorkTree {
    pub(crate) fn with_retries(root: PathBuf, env: GitEnv, retries: Arc<[Duration]>) -> Self {
        Self(root, env, retries)
    }

    pub(super) fn git_dir(&self) -> PathBuf {
        gitdir_target(&self.0).unwrap_or_else(|| self.0.join(".git"))
    }

    pub(super) fn command(&self) -> Command {
        let mut command = git(&self.1);
        let mut git_dir = OsString::from("--git-dir=");
        git_dir.push(self.git_dir());
        let mut work_tree = OsString::from("--work-tree=");
        work_tree.push(&self.0);
        command.arg(git_dir).arg(work_tree).current_dir(&self.0);
        command
    }

    pub(super) async fn read(&self, args: &[&str]) -> Result<Finished, GitError> {
        let mut command = self.command();
        command.env("GIT_OPTIONAL_LOCKS", "0").args(args);
        run(command).await
    }

    pub(super) async fn write_unbounded(
        &self,
        build: impl Fn() -> Command,
    ) -> Result<Finished, GitError> {
        self.write_retrying(build, None).await
    }

    pub(super) async fn write(&self, args: &[&str]) -> Result<Finished, GitError> {
        self.write_retrying(
            || {
                let mut command = self.command();
                command.args(args);
                command
            },
            None,
        )
        .await
    }

    pub(super) async fn write_input(
        &self,
        args: &[&str],
        input: &str,
    ) -> Result<Finished, GitError> {
        self.write_retrying(
            || {
                let mut command = self.command();
                command.args(args).stdin(Stdio::piped());
                command
            },
            Some(input),
        )
        .await
    }

    async fn write_retrying(
        &self,
        build: impl Fn() -> Command,
        input: Option<&str>,
    ) -> Result<Finished, GitError> {
        let index_lock = self.git_dir().join(INDEX_LOCK);
        let mut delays = self.2.iter();
        let mut ran = false;
        loop {
            if std::fs::symlink_metadata(&index_lock).is_err() {
                let finished = collect(build(), input).await?;
                ran = true;
                if !finished.lost_a_lock() {
                    return finished.success();
                }
            }
            let Some(delay) = delays.next() else {
                return Err(GitError::Locked { ran });
            };
            sleep(*delay).await;
        }
    }
}

pub(super) async fn run(command: Command) -> Result<Finished, GitError> {
    let mut child = spawn(command)?;
    match timeout(COMMAND_TIMEOUT, finish(&mut child)).await {
        Ok(finished) => finished,
        Err(_) => {
            terminate(&mut child).await;
            Err(GitError::TimedOut)
        }
    }
}

async fn collect(command: Command, input: Option<&str>) -> Result<Finished, GitError> {
    let mut child = spawn(command)?;
    if let Some(input) = input
        && let Some(mut stdin) = child.stdin.take()
    {
        stdin.write_all(input.as_bytes()).await?;
    }
    finish(&mut child).await
}

fn spawn(mut command: Command) -> io::Result<Child> {
    command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
}

async fn finish(child: &mut Child) -> Result<Finished, GitError> {
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (status, stdout, stderr) = tokio::join!(child.wait(), read_all(stdout), read_all(stderr));
    Ok(Finished {
        code: status?.code(),
        stdout: stdout?,
        stderr: String::from_utf8_lossy(&stderr?).into_owned(),
    })
}

async fn read_all(pipe: Option<impl AsyncRead + Unpin>) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    if let Some(mut pipe) = pipe {
        pipe.read_to_end(&mut out).await?;
    }
    Ok(out)
}

async fn terminate(child: &mut Child) {
    if let Some(pid) = child.id().and_then(|pid| libc::pid_t::try_from(pid).ok()) {
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
    }
    if timeout(TERMINATE_GRACE, child.wait()).await.is_err() {
        let _ = child.kill().await;
    }
}
