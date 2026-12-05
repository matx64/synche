mod detect;
mod probe;
#[cfg(unix)]
pub mod service;

#[cfg(test)]
mod tests;

pub use detect::{
    BoundaryCache, Repo, RepoKind, boundary_kind, gitdir_target, is_bare_repository, is_dot_git,
    is_never_synced, repo_kind, resolves_to, within_boundary,
};
pub use probe::{GitCapability, GitVersion, MIN_VERSION, probe};
