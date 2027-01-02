use super::fleet::SupDeps;
use crate::folder::ignore::{ChainCache, IgnoreRules};
use crate::folder::links::Link;
use crate::folder::sys::lstat;
use crate::git::{is_bare_repository, is_dot_git};
use crate::model::FolderId;
use crate::net::messages::MAX_WORKTREES;
use crate::store::{FolderRow, Store, StoreError};
use crate::util::paths::{RelativePath, real_path};
use std::path::{Path, PathBuf};

const WORKTREES_DIR: &str = "worktrees";

#[derive(Debug, Clone)]
pub enum Location {
    InHome(String),
    At(PathBuf),
}

#[derive(Debug)]
pub(super) struct Place {
    pub name: String,
    pub root: PathBuf,
    pub pinned: Option<String>,
}

pub(crate) async fn root_of(
    store: &Store,
    home: &Path,
    row: &FolderRow,
) -> Result<PathBuf, StoreError> {
    Ok(match store.folder_root(row.folder_id).await? {
        Some(path) => PathBuf::from(path),
        None => home.join(&row.name),
    })
}

pub(super) async fn resolve(deps: &SupDeps, location: &Location) -> Result<Place, String> {
    let home = deps.home().await;
    let place = match location {
        Location::InHome(name) => resolve_path(&home, &home.join(validate_folder_name(name)?))?,
        Location::At(path) => resolve_path(&home, path)?,
    };
    check_git(&place.root)?;
    check_free(deps, &home, &place.root, None).await?;
    Ok(place)
}

pub(super) async fn check_worktree(deps: &SupDeps, link: &Link) -> Result<(), String> {
    check_git(&link.path)?;
    check_free(deps, &deps.home().await, &link.path, Some(link.parent)).await
}

pub(super) async fn worktree_spot(
    deps: &SupDeps,
    repo: &str,
    name: &str,
) -> Result<PathBuf, String> {
    let safe = |name: &str| {
        validate_folder_name(name.trim_start_matches('.'))
            .unwrap_or_else(|_| "worktree".to_string())
    };
    let home = deps.home().await;
    let parent = home.join(WORKTREES_DIR).join(safe(repo));
    let name = safe(name);
    let spot = std::iter::once(name.clone())
        .chain((2..=MAX_WORKTREES).map(|n| format!("{name}-{n}")))
        .map(|name| parent.join(name))
        .find(|at| at.symlink_metadata().is_err())
        .ok_or_else(|| format!("{} is full", parent.display()))?;
    check_free(deps, &home, &spot, None).await?;
    std::fs::create_dir_all(&parent).map_err(|e| e.to_string())?;
    let parent = real_path(&parent).map_err(|e| e.to_string())?;
    let leaf = spot.file_name().ok_or("the worktree has no name")?;
    Ok(parent.join(leaf))
}

fn resolve_path(home: &Path, path: &Path) -> Result<Place, String> {
    let path = expand_user(path);
    if !path.is_absolute() {
        return Err(format!("{} is not a full path", path.display()));
    }
    if path.parent() == Some(home)
        && !path.is_symlink()
        && let Some(name) = path.file_name().and_then(|leaf| leaf.to_str())
        && validate_folder_name(name).is_ok_and(|valid| valid == name)
    {
        return Ok(Place {
            root: home.join(name),
            name: name.to_string(),
            pinned: None,
        });
    }
    let root = match real_path(&path) {
        Ok(root) if root.is_dir() => root,
        Ok(_) => return Err(format!("{} is not a directory", path.display())),
        Err(_) => {
            let (Some(parent), Some(leaf)) = (path.parent(), path.file_name()) else {
                return Err(format!("{} does not exist", path.display()));
            };
            let parent =
                real_path(parent).map_err(|_| format!("{} does not exist", parent.display()))?;
            parent.join(leaf)
        }
    };
    let Some(leaf) = root.file_name() else {
        return Err(format!(
            "{} is a whole drive; pick a folder in it",
            root.display()
        ));
    };
    let text = leaf.to_str().zip(root.to_str());
    let Some((leaf, full)) = text else {
        return Err(format!("{} is not valid Unicode", root.display()));
    };
    let in_home = real_path(home).is_ok_and(|home| root.parent() == Some(home.as_path()));
    if in_home
        && let Ok(name) = validate_folder_name(leaf)
        && name == leaf
    {
        return Ok(Place {
            root: home.join(&name),
            name,
            pinned: None,
        });
    }
    let visible = leaf.trim_start_matches('.');
    Ok(Place {
        name: if visible.is_empty() { leaf } else { visible }.to_string(),
        pinned: Some(full.to_string()),
        root,
    })
}

pub(crate) fn expand_user(path: &Path) -> PathBuf {
    match (path.strip_prefix("~"), dirs::home_dir()) {
        (Ok(rest), Some(user)) => user.join(rest),
        _ => path.to_path_buf(),
    }
}

fn comparable(path: &Path) -> PathBuf {
    if let Ok(real) = real_path(path) {
        return real;
    }
    match (path.parent().map(real_path), path.file_name()) {
        (Some(Ok(parent)), Some(leaf)) => parent.join(leaf),
        _ => path.to_path_buf(),
    }
}

fn check_git(root: &Path) -> Result<(), String> {
    let root = comparable(root);
    let has_dot_git = |dir: &Path| dir.join(".git").symlink_metadata().is_ok();
    let inside_git = root
        .ancestors()
        .any(|dir| dir.file_name().is_some_and(is_dot_git))
        || root
            .ancestors()
            .find(|dir| has_dot_git(dir) || is_bare_repository(dir))
            .is_some_and(is_bare_repository);
    if inside_git {
        return Err(format!(
            "{} holds git's own files; share the repository's working folder instead",
            root.display()
        ));
    }
    let ignored = !has_dot_git(&root)
        && root.parent().is_some_and(|parent| {
            root.file_name()
                .and_then(|leaf| leaf.to_str())
                .and_then(|leaf| RelativePath::try_new(leaf).ok())
                .is_some_and(|leaf| {
                    IgnoreRules::new(Vec::new()).is_ignored(
                        parent,
                        &leaf,
                        true,
                        &mut ChainCache::new(),
                    )
                })
        });
    if ignored {
        return Err(format!(
            "git ignores {} in the repository around it, so nothing in it would sync",
            root.display()
        ));
    }
    Ok(())
}

fn inside(path: &Path, outer: &Path) -> bool {
    let identity = |path: &Path| {
        lstat(path)
            .ok()
            .filter(|stat| stat.ino != 0)
            .map(|stat| (stat.dev, stat.ino))
    };
    path.starts_with(outer)
        || identity(outer).is_some_and(|outer| {
            path.ancestors()
                .any(|dir| identity(dir).is_some_and(|dir| dir == outer))
        })
}

async fn check_free(
    deps: &SupDeps,
    home: &Path,
    root: &Path,
    parent: Option<FolderId>,
) -> Result<(), String> {
    let root = comparable(root);
    if inside(&comparable(home), &root) {
        return Err(format!(
            "{} holds the home folder {}; pick a folder in it",
            root.display(),
            home.display()
        ));
    }
    for own in &deps.own_dirs {
        let own = comparable(own);
        if inside(&own, &root) || inside(&root, &own) {
            return Err(format!(
                "{} holds files Synche needs for itself ({})",
                root.display(),
                own.display()
            ));
        }
    }
    for row in deps.store.all_folders().await.map_err(|e| e.to_string())? {
        let other = root_of(&deps.store, home, &row)
            .await
            .map_err(|e| e.to_string())?;
        let other = comparable(&other);
        if other == root {
            return Err(format!("{} already syncs as {}", root.display(), row.name));
        }
        if parent == Some(row.folder_id) {
            continue;
        }
        if let Some(message) = overlap(&root, &other) {
            return Err(message);
        }
    }
    Ok(())
}

pub(super) fn related(links: &[Link], a: FolderId, b: FolderId) -> bool {
    links.iter().any(|link| {
        (link.folder == a && link.parent == b) || (link.folder == b && link.parent == a)
    })
}

pub(super) fn overlap(a: &Path, b: &Path) -> Option<String> {
    let (a, b) = (&comparable(a), &comparable(b));
    let (inner, outer) = match (inside(a, b), inside(b, a)) {
        (true, _) => (a, b),
        (_, true) => (b, a),
        _ => return None,
    };
    Some(format!(
        "{} is inside {}, and both would sync the same files",
        inner.display(),
        outer.display()
    ))
}

pub(crate) async fn check_home(store: &Store, home: &Path) -> Result<(), String> {
    let real_home = comparable(home);
    let links = store.worktree_links().await.map_err(|e| e.to_string())?;
    let mut roots: Vec<(FolderId, PathBuf)> = Vec::new();
    for row in store.all_folders().await.map_err(|e| e.to_string())? {
        let root = root_of(store, home, &row)
            .await
            .map_err(|e| e.to_string())?;
        let root = comparable(&root);
        if inside(&real_home, &root) {
            return Err(format!(
                "{} is inside {}, which already syncs",
                home.display(),
                root.display()
            ));
        }
        if let Some(message) = roots
            .iter()
            .filter(|(other, _)| !related(&links, row.folder_id, *other))
            .find_map(|(_, other)| overlap(&root, other))
        {
            return Err(message);
        }
        roots.push((row.folder_id, root));
    }
    Ok(())
}

pub(crate) fn validate_folder_name(name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() || name.len() > 255 {
        return Err("folder name must be 1..255 bytes".to_string());
    }
    if name == "." || name == ".." || name.contains('/') || name.contains('\\') {
        return Err("folder name must be a single path component".to_string());
    }
    if name.starts_with('.') {
        return Err("folder name must not start with a dot".to_string());
    }
    let path = RelativePath::try_from(name.to_string())
        .map_err(|_| "folder name is not a valid path component".to_string())?;
    crate::folder::commit::check_name(&path)?;
    Ok(name.to_string())
}
