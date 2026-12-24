use crate::util::paths::{RelativePath, real_path};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

const DOT_GIT: &str = ".git";
const GITFILE_MAX_BYTES: u64 = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoKind {
    Repository,
    LinkedWorktree,
    Submodule,
}

impl RepoKind {
    pub fn is_boundary(self) -> bool {
        self != RepoKind::Repository
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repo {
    pub path: Option<RelativePath>,
    pub kind: RepoKind,
}

#[derive(Default)]
pub struct BoundaryCache {
    entries: HashMap<PathBuf, bool>,
}

pub fn resolves_to(name: &OsStr, reserved: &str) -> bool {
    name.to_str().is_some_and(|name| {
        name.chars()
            .filter(|c| !is_hfs_ignorable(*c))
            .map(fold_to_ascii)
            .eq(reserved.chars())
    })
}

fn fold_to_ascii(c: char) -> char {
    match c {
        '\u{17f}' => 's',
        '\u{212a}' => 'k',
        _ => c.to_ascii_lowercase(),
    }
}

fn is_hfs_ignorable(c: char) -> bool {
    matches!(
        c,
        '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}'
    )
}

pub fn is_dot_git(name: &OsStr) -> bool {
    resolves_to(name, DOT_GIT)
}

pub fn is_never_synced(rel: &RelativePath) -> bool {
    rel.as_str().split('/').any(|c| is_dot_git(c.as_ref()))
}

pub fn within_boundary(
    root: &Path,
    rel: &RelativePath,
    leaf_may_be_dir: bool,
    cache: &mut BoundaryCache,
) -> bool {
    let mut current = root.to_path_buf();
    let mut components = rel.as_str().split('/').peekable();
    while let Some(component) = components.next() {
        if components.peek().is_none() && !leaf_may_be_dir {
            break;
        }
        current.push(component);
        let boundary = *cache
            .entries
            .entry(current.clone())
            .or_insert_with(|| boundary_kind_under(root, &current).is_some());
        if boundary {
            return true;
        }
    }
    false
}

pub fn boundary_kind(dir: &Path) -> Option<RepoKind> {
    let kind = repo_kind(dir).filter(|kind| kind.is_boundary())?;
    std::fs::symlink_metadata(dir)
        .is_ok_and(|meta| meta.is_dir())
        .then_some(kind)
}

pub fn boundary_kind_under(root: &Path, dir: &Path) -> Option<RepoKind> {
    match boundary_kind(dir) {
        Some(RepoKind::LinkedWorktree) if tracked_worktree(root, dir) => None,
        other => other,
    }
}

pub fn tracked_worktree(root: &Path, dir: &Path) -> bool {
    if repo_kind(dir) != Some(RepoKind::LinkedWorktree) {
        return false;
    }
    let Some(target) = gitdir_target(dir) else {
        return false;
    };
    let common = normalize(&target);
    let total = common.components().count();
    if total < 3 {
        return false;
    }
    let mut parts = common.components().skip(total - 3);
    let parent = parts.next();
    let worktrees = parts.next();
    let name = parts.next();
    match (parent, worktrees, name) {
        (Some(parent), Some(worktrees), Some(_)) => {
            if worktrees.as_os_str() != OsStr::new("worktrees")
                || parent.as_os_str() == OsStr::new("modules")
            {
                return false;
            }
        }
        _ => return false,
    }
    let mut common_dir = PathBuf::new();
    for component in common.components().take(total - 2) {
        common_dir.push(component.as_os_str());
    }
    let rest = match common_dir.strip_prefix(root) {
        Ok(rest) => rest.to_path_buf(),
        Err(_) => {
            let Ok(resolved) = real_path(root) else {
                return false;
            };
            match common_dir.strip_prefix(resolved) {
                Ok(rest) => rest.to_path_buf(),
                Err(_) => return false,
            }
        }
    };
    let mut current = root.to_path_buf();
    let mut depth = 0usize;
    for component in rest.components() {
        current.push(component);
        depth += 1;
        if !std::fs::symlink_metadata(&current).is_ok_and(|meta| meta.is_dir()) {
            return false;
        }
        if boundary_kind(&current).is_some() {
            return false;
        }
    }
    if depth < 1 || !current.file_name().is_some_and(is_dot_git) {
        return false;
    }
    let repo = match current.parent() {
        Some(repo) => repo.to_path_buf(),
        None => return false,
    };
    repo_kind(&repo) == Some(RepoKind::Repository)
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub fn repo_kind(dir: &Path) -> Option<RepoKind> {
    let meta = std::fs::metadata(dir.join(DOT_GIT)).ok()?;
    if meta.is_dir() {
        return Some(RepoKind::Repository);
    }
    gitdir_pointer(dir).map(|target| classify_gitdir(&target))
}

pub fn gitdir_target(work_tree: &Path) -> Option<PathBuf> {
    gitdir_pointer(work_tree).map(|target| work_tree.join(target))
}

fn gitdir_pointer(work_tree: &Path) -> Option<PathBuf> {
    let dot_git = work_tree.join(DOT_GIT);
    if !std::fs::metadata(&dot_git).ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    std::fs::File::open(dot_git)
        .ok()?
        .take(GITFILE_MAX_BYTES + 1)
        .read_to_string(&mut text)
        .ok()?;
    if text.len() as u64 > GITFILE_MAX_BYTES {
        return None;
    }
    let target = text.lines().next()?.strip_prefix("gitdir:")?;
    Some(PathBuf::from(target.trim())).filter(|path| !path.as_os_str().is_empty())
}

fn classify_gitdir(target: &Path) -> RepoKind {
    let names: Vec<&OsStr> = target
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .collect();
    match names.as_slice() {
        [.., parent, directory, _] if *directory == "worktrees" && *parent != "modules" => {
            RepoKind::LinkedWorktree
        }
        _ if names.iter().any(|name| *name == "modules") => RepoKind::Submodule,
        _ => RepoKind::Repository,
    }
}

pub fn is_bare_repository(dir: &Path) -> bool {
    dir.join("HEAD").is_file() && dir.join("objects").is_dir() && dir.join("refs").is_dir()
}
