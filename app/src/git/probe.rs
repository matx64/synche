use std::fmt;
use std::process::Stdio;
use std::time::Duration;

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

pub const MIN_VERSION: GitVersion = GitVersion {
    major: 2,
    minor: 48,
    patch: 0,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct GitVersion {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl GitVersion {
    pub fn parse(output: &str) -> Option<GitVersion> {
        let number = output
            .trim()
            .strip_prefix("git version ")?
            .split_whitespace()
            .next()?;
        let mut parts = number.split('.');
        let major = leading_number(parts.next()?)?;
        let minor = leading_number(parts.next()?)?;
        let patch = parts.next().and_then(leading_number).unwrap_or(0);
        Some(GitVersion {
            major,
            minor,
            patch,
        })
    }
}

impl fmt::Display for GitVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

fn leading_number(text: &str) -> Option<u32> {
    let end = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    text[..end].parse().ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitCapability {
    Missing(&'static str),
    Outdated(GitVersion),
    Ready(GitVersion),
}

impl Default for GitCapability {
    fn default() -> Self {
        GitCapability::Missing("git was not probed")
    }
}

impl GitCapability {
    pub fn from_version_output(output: &str) -> GitCapability {
        match GitVersion::parse(output) {
            Some(version) if version >= MIN_VERSION => GitCapability::Ready(version),
            Some(version) => GitCapability::Outdated(version),
            None => GitCapability::Missing("git did not report a version"),
        }
    }

    pub fn supported(self) -> bool {
        matches!(self, GitCapability::Ready(_))
    }

    pub fn version(self) -> Option<GitVersion> {
        match self {
            GitCapability::Missing(_) => None,
            GitCapability::Outdated(version) | GitCapability::Ready(version) => Some(version),
        }
    }

    pub fn reason(self) -> Option<&'static str> {
        match self {
            GitCapability::Missing(reason) => Some(reason),
            _ => None,
        }
    }

    pub fn warning(self) -> Option<String> {
        let found = match self {
            GitCapability::Ready(_) => return None,
            GitCapability::Outdated(version) => format!("git {version} is too old"),
            GitCapability::Missing(reason) => reason.to_string(),
        };
        Some(format!(
            "{found}; repo mode needs git {}.{} or newer, so .git stays excluded and nothing is written under it",
            MIN_VERSION.major, MIN_VERSION.minor
        ))
    }
}

pub async fn probe() -> GitCapability {
    let mut command = tokio::process::Command::new("git");
    command
        .arg("--version")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    match tokio::time::timeout(PROBE_TIMEOUT, command.output()).await {
        Ok(Ok(output)) if output.status.success() => {
            GitCapability::from_version_output(&String::from_utf8_lossy(&output.stdout))
        }
        Ok(Ok(_)) => GitCapability::Missing("git --version failed"),
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            GitCapability::Missing("git was not found")
        }
        Ok(Err(_)) => GitCapability::Missing("git could not be run"),
        Err(_) => GitCapability::Missing("git --version timed out"),
    }
}
