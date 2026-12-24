use super::ignore::{ChainCache, IgnoreRules, KeptIgnores};
use crate::folder::sys::{DirHandle, StatInfo, lstat, stat_executable};
use crate::git::Repo;
use crate::model::{FileInfo, Kind};
use crate::util::hash::{FileSignature, compute_hash_blocking};
use crate::util::paths::RelativePath;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;

const MAX_WALK_DEPTH: usize = 200;

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub(crate) enum DirKey {
    Root,
    Dir(RelativePath),
}

pub(crate) enum NameProblem {
    NotUtf8(String),
    NotNfc(RelativePath),
    Invalid(String),
}

impl NameProblem {
    fn describe(&self) -> (Option<RelativePath>, String) {
        match self {
            NameProblem::NotUtf8(name) => (
                RelativePath::try_new(name).ok(),
                format!("{SCAN_ERROR_PREFIX}name {name:?} is not valid UTF-8; skipped"),
            ),
            NameProblem::NotNfc(path) => (
                Some(path.clone()),
                format!("{SCAN_ERROR_PREFIX}name is not NFC-normalized on disk; skipped"),
            ),
            NameProblem::Invalid(name) => (
                None,
                format!("{SCAN_ERROR_PREFIX}name {name:?} is not a valid sync path; skipped"),
            ),
        }
    }
}

pub(crate) const SCAN_ERROR_PREFIX: &str = "scan: ";

impl DirKey {
    fn join(&self, name: &std::ffi::OsStr) -> Result<RelativePath, NameProblem> {
        let lossy = name.to_string_lossy();
        let joined = match self {
            DirKey::Root => lossy.to_string(),
            DirKey::Dir(dir) => format!("{}/{}", dir.as_str(), lossy),
        };
        if name.to_str().is_none() {
            return Err(NameProblem::NotUtf8(joined));
        }
        match RelativePath::try_new(&joined) {
            Ok(path) if path.as_str() == joined => Ok(path),
            Ok(path) => Err(NameProblem::NotNfc(path)),
            Err(_) => Err(NameProblem::Invalid(joined)),
        }
    }
}

fn parent_key(path: &RelativePath) -> DirKey {
    match path.as_str().rfind('/') {
        Some(i) => RelativePath::from_str(&path.as_str()[..i])
            .map(DirKey::Dir)
            .unwrap_or(DirKey::Root),
        None => DirKey::Root,
    }
}

#[derive(Clone)]
pub(crate) enum Scope {
    All,
    Under(RelativePath),
    File(RelativePath),
}

impl Scope {
    pub(super) fn covers(&self, path: &RelativePath) -> bool {
        match self {
            Scope::All => true,
            Scope::Under(root) => path.starts_with_dir(root),
            Scope::File(root) => path == root,
        }
    }

    pub(super) fn path(&self) -> Option<&RelativePath> {
        match self {
            Scope::All => None,
            Scope::Under(path) | Scope::File(path) => Some(path),
        }
    }
}

pub(super) const MAX_HINT_SCOPES: usize = 256;

pub(super) fn coalesce_scopes(mut scopes: Vec<Scope>) -> Vec<Scope> {
    scopes.sort_by(|a, b| {
        let (a, b) = (a.path(), b.path());
        a.map(|p| p.as_str().len())
            .cmp(&b.map(|p| p.as_str().len()))
            .then_with(|| a.map(|p| p.as_str()).cmp(&b.map(|p| p.as_str())))
    });
    let mut kept: Vec<Scope> = Vec::new();
    for scope in scopes {
        let Some(path) = scope.path() else {
            return vec![Scope::All];
        };
        let covered = kept.iter().any(|existing| match existing {
            Scope::Under(dir) => path.starts_with_dir(dir),
            Scope::File(file) => path == file,
            Scope::All => true,
        });
        if !covered {
            kept.push(scope);
        }
    }
    kept
}

#[derive(Debug)]
pub(crate) enum StatContent {
    Regular {
        hash: crate::util::hash::ContentHash,
        executable: bool,
    },
    Directory,
    Symlink(String),
}

pub(crate) enum ContentProblem {
    Unsupported,
    Io(String),
}

impl StatContent {
    pub(super) fn kind(&self) -> Kind {
        match self {
            StatContent::Directory => Kind::Dir,
            StatContent::Symlink(_) => Kind::Symlink,
            StatContent::Regular { .. } => Kind::File,
        }
    }

    fn matches_row(&self, row: &FileInfo) -> bool {
        if row.deleted {
            return false;
        }
        match self {
            StatContent::Regular { hash, executable } => {
                row.kind == Kind::File
                    && row.hash.as_ref() == Some(hash)
                    && row.executable == *executable
            }
            StatContent::Directory => row.kind == Kind::Dir,
            StatContent::Symlink(target) => {
                row.kind == Kind::Symlink && row.symlink_target.as_deref() == Some(target.as_str())
            }
        }
    }
}

pub(crate) struct PendingChange {
    pub(super) path: RelativePath,
    pub(super) content: StatContent,
    pub(super) base: Option<FileInfo>,
    pub(super) mtime_ns: i64,
    pub(super) size: u64,
    pub(super) sig: Option<FileSignature>,
}

pub(crate) struct WalkOutput {
    pub(crate) pending: Vec<PendingChange>,
    pub(crate) seen: HashSet<RelativePath>,
    pub(crate) listed_ok: HashSet<DirKey>,
    pub(crate) found_dirs: Vec<PathBuf>,
    pub(crate) missing: Vec<(RelativePath, Kind)>,
    pub(crate) refresh: Vec<(RelativePath, FileSignature)>,
    pub(crate) to_flag: Vec<RelativePath>,
    pub(crate) replaced_dirs: HashSet<RelativePath>,
    pub(crate) ignored_skipped: usize,
    pub(crate) warnings: Vec<String>,
    pub(crate) item_errors: Vec<(RelativePath, String)>,
    pub(crate) repos: Vec<Repo>,
}

pub(crate) struct WalkInput {
    pub(crate) root: PathBuf,
    pub(crate) ignore_rules: IgnoreRules,
    pub(crate) live: HashMap<RelativePath, (FileInfo, Option<FileSignature>)>,
    pub(crate) scopes: Vec<Scope>,
    pub(crate) root_dev: u64,
    pub(crate) local_worktrees: Arc<[RelativePath]>,
    pub(crate) kept_ignores: KeptIgnores,
    pub(crate) stop: tokio::sync::watch::Receiver<bool>,
}

impl WalkInput {
    fn covers(&self, path: &RelativePath) -> bool {
        self.scopes.iter().any(|scope| scope.covers(path))
    }

    fn is_leftover(
        &self,
        path: &RelativePath,
        is_dir: bool,
        cache: &mut Option<ChainCache>,
    ) -> bool {
        cache.as_mut().is_some_and(|cache| {
            self.live.get(path).is_none_or(|(file, _)| file.deleted)
                && self
                    .ignore_rules
                    .is_ignored(&self.root, path, is_dir, cache)
        })
    }
}

pub(crate) fn run_walk(input: WalkInput) -> WalkOutput {
    let mut output = WalkOutput {
        pending: Vec::new(),
        seen: HashSet::new(),
        listed_ok: HashSet::new(),
        found_dirs: Vec::new(),
        missing: Vec::new(),
        refresh: Vec::new(),
        to_flag: Vec::new(),
        replaced_dirs: HashSet::new(),
        ignored_skipped: 0,
        warnings: Vec::new(),
        item_errors: Vec::new(),
        repos: Vec::new(),
    };
    for scope in &input.scopes {
        walk_scope(&input, scope, &mut output);
    }
    collect_unseen(&input, &mut output);
    output
}

fn walk_scope(input: &WalkInput, scope: &Scope, output: &mut WalkOutput) {
    if let Scope::Under(path) | Scope::File(path) = scope {
        let is_dir = lstat(&input.root.join(path.as_str()))
            .map_or_else(|_| matches!(scope, Scope::Under(_)), |stat| stat.is_dir());
        if input
            .ignore_rules
            .decide(&input.root, path, is_dir, &mut ChainCache::new())
            .is_ignored()
            || crate::folder::covers_local_worktree(&input.local_worktrees, path)
            || input.is_leftover(path, is_dir, &mut input.kept_ignores.cache())
        {
            note_boundary(input, path, output);
            return;
        }
    }
    match scope {
        Scope::All => {
            let root_handle = match DirHandle::open_root(&input.root) {
                Ok(handle) => handle,
                Err(e) => {
                    output.warnings.push(format!("walk error at root: {e}"));
                    return;
                }
            };
            walk_dir(input, &root_handle, &DirKey::Root, output, 0);
        }
        Scope::Under(path) => match open_parent_of_dir(&input.root, path) {
            Ok((parent, name)) => {
                walk_child_dir(input, &parent, name.as_ref(), path.clone(), output, 0);
            }
            Err(_) if gone_as_dir(&input.root, path) => {
                probe_entry(input, path, output);
            }
            Err(e) => {
                output.warnings.push(format!("walk error at {path}: {e}"));
                output
                    .item_errors
                    .push((path.clone(), format!("{SCAN_ERROR_PREFIX}{e}")));
            }
        },
        Scope::File(path) => probe_entry(input, path, output),
    }
}

fn gone_as_dir(root: &std::path::Path, rel: &RelativePath) -> bool {
    match lstat(&root.join(rel.as_str())) {
        Ok(stat) => !stat.is_dir(),
        Err(error) => matches!(
            error.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
        ),
    }
}

fn probe_entry(input: &WalkInput, path: &RelativePath, output: &mut WalkOutput) {
    let Some(parent) = parent_dir_path(path) else {
        output.listed_ok.insert(DirKey::Root);
        match DirHandle::open_root(&input.root)
            .and_then(|root| root.stat_child(path.as_str().as_ref()))
        {
            Ok(None) => {}
            Ok(Some(stat)) => diff_entry(input, path.clone(), &stat, output),
            Err(e) => {
                output.listed_ok.remove(&DirKey::Root);
                output.warnings.push(format!("walk error at {path}: {e}"));
            }
        }
        return;
    };
    let parent_handle = match open_dir_at(&input.root, &parent) {
        Ok(handle) => handle,
        Err(_) if gone_as_dir(&input.root, &parent) => {
            probe_entry(input, &parent, output);
            return;
        }
        Err(e) => {
            output.warnings.push(format!("walk error at {parent}: {e}"));
            return;
        }
    };
    let name = path.as_str().rsplit('/').next().unwrap_or(path.as_str());
    match parent_handle.stat_child(name.as_ref()) {
        Ok(None) => {
            output.listed_ok.insert(parent_key(path));
        }
        Ok(Some(stat)) => {
            output.listed_ok.insert(parent_key(path));
            diff_entry(input, path.clone(), &stat, output);
        }
        Err(e) => {
            output.warnings.push(format!("walk error at {path}: {e}"));
        }
    }
}

fn collect_unseen(input: &WalkInput, output: &mut WalkOutput) {
    let mut cache = ChainCache::new();
    let mut missing_dirs = output.replaced_dirs.clone();
    let mut unseen: Vec<(&RelativePath, &FileInfo)> = Vec::new();
    for (path, (file, _)) in &input.live {
        if file.deleted || output.seen.contains(path) || !input.covers(path) {
            continue;
        }
        if input
            .ignore_rules
            .decide(&input.root, path, file.kind == Kind::Dir, &mut cache)
            .is_ignored()
            || crate::folder::covers_local_worktree(&input.local_worktrees, path)
        {
            output.to_flag.push(path.clone());
            continue;
        }
        unseen.push((path, file));
        if file.kind == Kind::Dir && output.listed_ok.contains(&parent_key(path)) {
            missing_dirs.insert(path.clone());
        }
    }
    for (path, file) in unseen {
        let direct = output.listed_ok.contains(&parent_key(path));
        if direct || has_missing_ancestor(path, &missing_dirs) {
            output.missing.push((path.clone(), file.kind));
        }
    }
    output.missing.sort_by(|a, b| {
        depth(&b.0)
            .cmp(&depth(&a.0))
            .then_with(|| a.0.as_str().cmp(b.0.as_str()))
    });
}

fn depth(path: &RelativePath) -> usize {
    path.as_str().matches('/').count()
}

pub(super) fn has_missing_ancestor(
    path: &RelativePath,
    missing_dirs: &HashSet<RelativePath>,
) -> bool {
    let mut current = path.as_str();
    while let Some(i) = current.rfind('/') {
        current = &current[..i];
        if RelativePath::from_str(current).is_ok_and(|ancestor| missing_dirs.contains(&ancestor)) {
            return true;
        }
    }
    false
}

fn parent_dir_path(path: &RelativePath) -> Option<RelativePath> {
    path.as_str()
        .rfind('/')
        .and_then(|i| RelativePath::from_str(&path.as_str()[..i]).ok())
}

fn open_dir_at(root: &std::path::Path, rel: &RelativePath) -> Result<DirHandle, std::io::Error> {
    let mut handle = DirHandle::open_root(root)?;
    for component in rel.as_str().split('/') {
        handle = handle.open_child(component.as_ref())?;
    }
    Ok(handle)
}

fn open_parent_of_dir<'a>(
    root: &std::path::Path,
    rel: &'a RelativePath,
) -> Result<(DirHandle, &'a str), std::io::Error> {
    let (parent, name) = match rel.as_str().rsplit_once('/') {
        Some((parent, name)) => (Some(parent), name),
        None => (None, rel.as_str()),
    };
    let mut handle = DirHandle::open_root(root)?;
    for component in parent.into_iter().flat_map(|parent| parent.split('/')) {
        handle = handle.open_child(component.as_ref())?;
    }
    handle.open_child(name.as_ref())?;
    Ok((handle, name))
}

fn walk_dir(
    input: &WalkInput,
    dir: &DirHandle,
    key: &DirKey,
    output: &mut WalkOutput,
    depth: usize,
) {
    if depth > MAX_WALK_DEPTH {
        return;
    }
    let entries = match dir.entries() {
        Ok(entries) => entries,
        Err(e) => {
            let where_ = match key {
                DirKey::Root => "root".to_string(),
                DirKey::Dir(path) => path.as_str().to_string(),
            };
            output.warnings.push(format!("walk error at {where_}: {e}"));
            if let DirKey::Dir(path) = key {
                output
                    .item_errors
                    .push((path.clone(), format!("{SCAN_ERROR_PREFIX}{e}")));
            }
            return;
        }
    };
    output.listed_ok.insert(key.clone());
    let mut cache = ChainCache::new();
    let mut kept_cache = input.kept_ignores.cache();
    let mut has_dot_git = false;
    for (name, stat) in entries {
        if *input.stop.borrow() {
            return;
        }
        has_dot_git |= crate::git::is_dot_git(&name);
        let child_rel = match key.join(&name) {
            Ok(child_rel) => child_rel,
            Err(problem) => {
                let (path, message) = problem.describe();
                output.warnings.push(format!("warning: {message}"));
                if let Some(path) = path {
                    output.item_errors.push((path, message));
                }
                continue;
            }
        };
        let is_dir = stat.as_ref().is_some_and(StatInfo::is_dir);
        if super::is_permanently_excluded(&child_rel)
            || crate::folder::covers_local_worktree(&input.local_worktrees, &child_rel)
            || input
                .ignore_rules
                .decide_listed(&input.root, &child_rel, is_dir, &mut cache)
                .is_ignored()
            || input.is_leftover(&child_rel, is_dir, &mut kept_cache)
        {
            output.ignored_skipped += 1;
            if is_dir {
                note_boundary(input, &child_rel, output);
            }
            continue;
        }
        let Some(stat) = stat else {
            continue;
        };
        if stat.is_dir() {
            walk_child_dir(input, dir, &name, child_rel, output, depth);
        } else {
            diff_entry(input, child_rel, &stat, output);
        }
    }
    if has_dot_git {
        note_repo(input, key, output);
    }
}

fn note_repo(input: &WalkInput, key: &DirKey, output: &mut WalkOutput) {
    let (path, abs) = match key {
        DirKey::Root => (None, input.root.clone()),
        DirKey::Dir(path) => (Some(path.clone()), input.root.join(path.as_str())),
    };
    if let Some(kind) = crate::git::repo_kind(&abs) {
        output.repos.push(Repo { path, kind });
    }
}

fn note_boundary(input: &WalkInput, path: &RelativePath, output: &mut WalkOutput) {
    if let Some(kind) =
        crate::git::boundary_kind_under(&input.root, &input.root.join(path.as_str()))
    {
        output.repos.push(Repo {
            path: Some(path.clone()),
            kind,
        });
    }
}

fn walk_child_dir(
    input: &WalkInput,
    dir: &DirHandle,
    name: &std::ffi::OsStr,
    child_rel: RelativePath,
    output: &mut WalkOutput,
    depth: usize,
) {
    let abs = input.root.join(child_rel.as_str());
    if crate::git::is_bare_repository(&abs) {
        output.seen.insert(child_rel.clone());
        output.warnings.push(format!(
            "warning: bare repository not synced at {child_rel}"
        ));
        return;
    }
    let opened = dir.open_child(name).and_then(|child| {
        let stat = child.stat()?;
        Ok((child, stat))
    });
    let (child, child_stat) = match opened {
        Ok(opened) => opened,
        Err(e) => {
            output.seen.insert(child_rel.clone());
            output
                .warnings
                .push(format!("walk error at {child_rel}: {e}"));
            output
                .item_errors
                .push((child_rel, format!("{SCAN_ERROR_PREFIX}{e}")));
            return;
        }
    };
    if child_stat.dev != input.root_dev {
        output.seen.insert(child_rel.clone());
        output
            .warnings
            .push(format!("warning: nested mount at {child_rel}"));
        return;
    }
    output.found_dirs.push(abs);
    let seen_before = output.seen.len();
    let ignored_before = output.ignored_skipped;
    walk_dir(
        input,
        &child,
        &DirKey::Dir(child_rel.clone()),
        output,
        depth + 1,
    );
    let has_child = output.seen.len() > seen_before;
    let has_ignored_child = output.ignored_skipped > ignored_before;
    diff_dir(input, child_rel, has_child, has_ignored_child, output);
}

fn diff_dir(
    input: &WalkInput,
    rel: RelativePath,
    has_child: bool,
    has_ignored_child: bool,
    output: &mut WalkOutput,
) {
    let base = input.live.get(&rel).map(|(file, _)| file.clone());
    if base.as_ref().is_some_and(|file| file.deleted) && !has_child && has_ignored_child {
        return;
    }
    output.seen.insert(rel.clone());
    if base
        .as_ref()
        .is_some_and(|file| !file.deleted && file.kind == Kind::Dir)
    {
        return;
    }
    let stat = lstat(&input.root.join(rel.as_str())).ok();
    output.pending.push(PendingChange {
        path: rel,
        content: StatContent::Directory,
        base,
        mtime_ns: stat.map_or(0, |s| s.mtime_ns),
        size: 0,
        sig: stat.map(|s| s.sig()),
    });
}

fn diff_entry(input: &WalkInput, rel: RelativePath, stat: &StatInfo, output: &mut WalkOutput) {
    if stat.is_dir() {
        return;
    }
    output.seen.insert(rel.clone());
    let (base, sig) = match input.live.get(&rel) {
        Some((file, sig)) => (Some(file.clone()), *sig),
        None => (None, None),
    };
    if base
        .as_ref()
        .is_some_and(|row| !row.deleted && row.kind == Kind::Dir)
    {
        output.replaced_dirs.insert(rel.clone());
    }
    if let Some(sig) = sig
        && sig.dev == stat.dev
        && sig.ino == stat.ino
        && sig.size == stat.size
        && sig.mtime_ns == stat.mtime_ns
        && sig.ctime_ns == stat.ctime_ns
        && base.as_ref().is_some_and(|row| !row.deleted)
    {
        return;
    }
    let content = match stat_content(
        &input.root,
        &rel,
        stat,
        base.as_ref().map(|row| row.executable).unwrap_or(false),
    ) {
        Ok(content) => content,
        Err(ContentProblem::Unsupported) => {
            if base.as_ref().is_some_and(|row| !row.deleted) {
                output.item_errors.push((
                    rel,
                    format!("{SCAN_ERROR_PREFIX}unsupported file type; the row is unchanged"),
                ));
            }
            return;
        }
        Err(ContentProblem::Io(e)) => {
            output
                .item_errors
                .push((rel, format!("{SCAN_ERROR_PREFIX}{e}")));
            return;
        }
    };
    if let Some(base) = &base
        && content.matches_row(base)
    {
        output.refresh.push((rel, stat.sig()));
        return;
    }
    output.pending.push(PendingChange {
        path: rel,
        content,
        base,
        mtime_ns: stat.mtime_ns,
        size: stat.size,
        sig: Some(stat.sig()),
    });
}

fn stat_content(
    root: &std::path::Path,
    rel: &RelativePath,
    stat: &StatInfo,
    stored_exec: bool,
) -> Result<StatContent, ContentProblem> {
    if stat.is_dir() {
        return Ok(StatContent::Directory);
    }
    let abs = root.join(rel.as_str());
    if stat.is_symlink() {
        return std::fs::read_link(&abs)
            .map(|target| StatContent::Symlink(target.to_string_lossy().to_string()))
            .map_err(|e| ContentProblem::Io(e.to_string()));
    }
    if stat.is_regular() {
        return compute_hash_blocking(&abs)
            .map(|hashed| StatContent::Regular {
                hash: hashed.hash,
                executable: stat_executable(stat, stored_exec),
            })
            .map_err(|e| ContentProblem::Io(e.to_string()));
    }
    Err(ContentProblem::Unsupported)
}
