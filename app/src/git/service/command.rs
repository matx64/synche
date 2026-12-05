use crate::git::gitdir_target;
use std::io;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
const TERMINATE_GRACE: Duration = Duration::from_secs(5);
const LOCK_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_secs(1),
];
const INDEX_LOCK: &str = "index.lock";
const MAX_ERROR_CHARS: usize = 400;
const INHERITED: [&str; 10] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_PARAMETERS",
    "GIT_DIR",
    "GIT_INDEX_FILE",
    "GIT_NAMESPACE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_SHALLOW_FILE",
    "GIT_WORK_TREE",
];

#[derive(Debug, Error)]
pub(super) enum GitError {
    #[error("waiting for git lock")]
    Locked,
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

pub(super) fn git() -> Command {
    let mut command = Command::new("git");
    for name in INHERITED {
        command.env_remove(name);
    }
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    command
}

#[derive(Debug, Clone)]
pub(super) struct WorkTree(pub PathBuf);

impl WorkTree {
    pub(super) fn git_dir(&self) -> PathBuf {
        gitdir_target(&self.0).unwrap_or_else(|| self.0.join(".git"))
    }

    pub(super) fn command(&self) -> Command {
        let mut command = git();
        let mut git_dir = std::ffi::OsString::from("--git-dir=");
        git_dir.push(self.0.join(".git"));
        let mut work_tree = std::ffi::OsString::from("--work-tree=");
        work_tree.push(&self.0);
        command.arg(git_dir).arg(work_tree).current_dir(&self.0);
        command
    }

    pub(super) async fn read(&self, args: &[&str]) -> Result<Finished, GitError> {
        let mut command = self.command();
        command.env("GIT_OPTIONAL_LOCKS", "0").args(args);
        run(command).await
    }

    pub(super) async fn write(&self, build: impl Fn() -> Command) -> Result<Finished, GitError> {
        let index_lock = self.git_dir().join(INDEX_LOCK);
        let mut delays = LOCK_RETRY_DELAYS.iter();
        loop {
            if std::fs::symlink_metadata(&index_lock).is_err() {
                let finished = run(build()).await?;
                if !finished.lost_a_lock() {
                    return finished.success();
                }
            }
            let Some(delay) = delays.next() else {
                return Err(GitError::Locked);
            };
            sleep(*delay).await;
        }
    }
}

pub(super) async fn run(mut command: Command) -> Result<Finished, GitError> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn()?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let finished = timeout(COMMAND_TIMEOUT, async {
        tokio::join!(child.wait(), read_all(stdout), read_all(stderr))
    })
    .await;
    let Ok((status, stdout, stderr)) = finished else {
        terminate(&mut child).await;
        return Err(GitError::TimedOut);
    };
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
