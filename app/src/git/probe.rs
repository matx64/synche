use std::fmt;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GitCapability {
    #[default]
    Missing,
    Outdated(GitVersion),
    Ready(GitVersion),
}

impl GitCapability {
    pub fn from_version_output(output: &str) -> GitCapability {
        match GitVersion::parse(output) {
            Some(version) if version >= MIN_VERSION => GitCapability::Ready(version),
            Some(version) => GitCapability::Outdated(version),
            None => GitCapability::Missing,
        }
    }

    pub fn supported(self) -> bool {
        matches!(self, GitCapability::Ready(_))
    }

    pub fn version(self) -> Option<GitVersion> {
        match self {
            GitCapability::Missing => None,
            GitCapability::Outdated(version) | GitCapability::Ready(version) => Some(version),
        }
    }

    pub fn warning(self) -> Option<String> {
        let found = match self {
            GitCapability::Ready(_) => return None,
            GitCapability::Outdated(version) => format!("git {version} is too old"),
            GitCapability::Missing => "git was not found".to_string(),
        };
        Some(format!(
            "{found}; repo mode needs git {}.{} or newer, so .git stays excluded and nothing is written under it",
            MIN_VERSION.major, MIN_VERSION.minor
        ))
    }
}

pub fn probe() -> GitCapability {
    match std::process::Command::new("git").arg("--version").output() {
        Ok(output) if output.status.success() => {
            GitCapability::from_version_output(&String::from_utf8_lossy(&output.stdout))
        }
        _ => GitCapability::Missing,
    }
}
