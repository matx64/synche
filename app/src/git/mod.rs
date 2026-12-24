mod detect;
mod probe;
pub mod service;

#[cfg(all(test, unix))]
mod tests;

pub use detect::{
    BoundaryCache, Repo, RepoKind, boundary_kind, boundary_kind_under, gitdir_target,
    is_bare_repository, is_dot_git, is_never_synced, repo_kind, resolves_to, tracked_worktree,
    within_boundary,
};
pub use probe::{GitCapability, GitVersion, MIN_VERSION, probe};

pub const NO_REPO_PROGRAMS: [&str; 4] = [
    "-c",
    "core.fsmonitor=false",
    "-c",
    if cfg!(windows) {
        "core.hooksPath=<none>"
    } else {
        "core.hooksPath=/dev/null"
    },
];
