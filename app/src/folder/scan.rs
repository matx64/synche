use super::resets::RESET_IGNORE;
use crate::folder::sys::{DirHandle, StatInfo, lstat};
use crate::model::{FileInfo, Kind, Version};
use crate::store::StoreError;
use crate::util::hash::{FileSignature, compute_hash_blocking};
use crate::util::paths::RelativePath;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use super::actor::FolderActor;
use super::apply::IndexRow;
use super::ignore::{ChainCache, IgnoreRules};
use super::marker::{self, MarkerState, StartDecision};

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
        Some(i) => RelativePath::try_from(&path.as_str()[..i])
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
    fn covers(&self, path: &RelativePath) -> bool {
        match self {
            Scope::All => true,
            Scope::Under(root) => path.starts_with_dir(root),
            Scope::File(root) => path == root,
        }
    }

    fn path(&self) -> Option<&RelativePath> {
        match self {
            Scope::All => None,
            Scope::Under(path) | Scope::File(path) => Some(path),
        }
    }
}

const MAX_HINT_SCOPES: usize = 256;

fn coalesce_scopes(mut scopes: Vec<Scope>) -> Vec<Scope> {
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
pub(crate) enum GuardResult {
    Proceed,
    Paused(&'static str),
    Failed(String),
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
    fn kind(&self) -> Kind {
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
    path: RelativePath,
    content: StatContent,
    base: Option<FileInfo>,
    mtime_ns: i64,
    size: u64,
    sig: Option<FileSignature>,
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
}

pub(crate) struct WalkInput {
    pub(crate) root: PathBuf,
    pub(crate) ignore_rules: IgnoreRules,
    pub(crate) live: HashMap<RelativePath, (FileInfo, Option<FileSignature>)>,
    pub(crate) scopes: Vec<Scope>,
    pub(crate) root_dev: u64,
}

impl WalkInput {
    fn covers(&self, path: &RelativePath) -> bool {
        self.scopes.iter().any(|scope| scope.covers(path))
    }
}

impl FolderActor {
    pub(crate) async fn guard(&mut self, root: &DirHandle) -> GuardResult {
        let fd_stat = match root.stat() {
            Ok(stat) => stat,
            Err(_) => return GuardResult::Paused("root missing"),
        };
        match lstat(&self.ctx.root) {
            Ok(path_stat) if path_stat.dev == fd_stat.dev && path_stat.ino == fd_stat.ino => {}
            _ => return GuardResult::Paused("root replaced"),
        }
        let marker_state = match marker::read_through(root) {
            Ok(state) => state,
            Err(_) => return GuardResult::Paused("marker unreadable"),
        };
        let row = match self.store.folder_row(self.folder_id()).await {
            Ok(Some(row)) => row,
            Ok(None) => return GuardResult::Failed("folder row vanished".to_string()),
            Err(e) => return GuardResult::Failed(e.to_string()),
        };
        let decision = marker::decide(
            &self.ctx.spec,
            &self.ctx.root,
            Some(row),
            marker_state,
            Some(fd_stat),
            self.restore_mode,
        );
        match decision {
            StartDecision::Scan {
                bump_generation,
                rotate_index_id,
                restore_pending,
            } => {
                let already_flagged = self.restore_mode;
                let throttled = !restore_pending
                    && !rotate_index_id
                    && self.wall_now_ms() - self.last_generation_bump_ms
                        < self.options.generation_bump_interval_ms;
                if !already_flagged
                    && !throttled
                    && let Err(e) = self
                        .bump_generation(
                            bump_generation,
                            rotate_index_id,
                            restore_pending,
                            fd_stat.dev,
                        )
                        .await
                {
                    return GuardResult::Failed(e);
                }
                if restore_pending && !already_flagged {
                    self.scan_due = true;
                    self.restore_mode = true;
                }
                GuardResult::Proceed
            }
            StartDecision::Readopt {
                reason,
                bump_generation,
            } => {
                if let Err(e) = self.adopt_folder(bump_generation).await {
                    return GuardResult::Failed(e);
                }
                tracing::info!("folder re-adopted: {reason}");
                GuardResult::Proceed
            }
            StartDecision::AdoptExistingDirectory => {
                if let Err(e) = self.adopt_folder(1).await {
                    return GuardResult::Failed(e);
                }
                GuardResult::Proceed
            }
            StartDecision::Pause(reason) => GuardResult::Paused(reason),
        }
    }

    pub(crate) async fn bump_generation(
        &mut self,
        generation: u64,
        rotate_index_id: bool,
        restore_pending: bool,
        root_dev: u64,
    ) -> Result<(), String> {
        let adoption = match self.cached_row_adoption {
            Some(adoption) => adoption,
            None => return Err("no folder row".to_string()),
        };
        let marker_file = marker::Marker::new(self.folder_id(), adoption, generation);
        self.write_marker(marker_file)
            .await
            .map_err(|e| e.to_string())?;
        let index_id = if rotate_index_id {
            match self.store.rotate_index_id(self.folder_id()).await {
                Ok(id) => Some(id),
                Err(e) => return Err(e.to_string()),
            }
        } else {
            None
        };
        let mut tx = match self.store.begin_folder_tx(self.folder_id()).await {
            Ok(tx) => tx,
            Err(e) => return Err(e.to_string()),
        };
        if tx
            .set_folder_flags(restore_pending, Some(root_dev), Some(generation), index_id)
            .await
            .is_err()
            || tx.commit().await.is_err()
        {
            return Err("generation transaction failed".to_string());
        }
        self.last_generation_bump_ms = self.wall_now_ms();
        if let Some(index_id) = index_id {
            self.ctx.publish(|status| status.index_id = index_id);
        }
        self.restore_mode |= restore_pending;
        self.pending_root_dev_write = !restore_pending;
        Ok(())
    }

    pub(crate) async fn remote_guard(&mut self) -> bool {
        let root = match DirHandle::open_root(&self.ctx.root) {
            Ok(root) => root,
            Err(_) => {
                self.pause("root missing").await;
                return false;
            }
        };
        match self.guard(&root).await {
            GuardResult::Proceed if self.scan_due => false,
            GuardResult::Proceed => true,
            GuardResult::Paused(reason) => {
                self.pause(reason).await;
                false
            }
            GuardResult::Failed(error) => {
                tracing::warn!("folder guard failed: {error}");
                false
            }
        }
    }

    pub(crate) async fn light_guard(
        &self,
        root: &DirHandle,
        snapshot: &MarkerState,
    ) -> GuardResult {
        let Ok(fd_stat) = root.stat() else {
            return GuardResult::Paused("root missing");
        };
        match lstat(&self.ctx.root) {
            Ok(path_stat) if path_stat.dev == fd_stat.dev && path_stat.ino == fd_stat.ino => {}
            _ => return GuardResult::Paused("root replaced"),
        }
        let current = match marker::read_through(root) {
            Ok(state) => state,
            Err(_) => return GuardResult::Paused("marker unreadable"),
        };
        if &current != snapshot {
            return GuardResult::Paused("marker changed");
        }
        GuardResult::Proceed
    }

    pub(crate) async fn run_scan(&mut self, hints: Option<Vec<RelativePath>>) {
        let root = match DirHandle::open_root(&self.ctx.root) {
            Ok(root) => root,
            Err(_) => {
                self.pause("root missing").await;
                return;
            }
        };
        let guard_result = self.guard(&root).await;
        match guard_result {
            GuardResult::Proceed => {}
            GuardResult::Paused(reason) => {
                self.pause(reason).await;
                return;
            }
            GuardResult::Failed(error) => {
                tracing::warn!("folder guard failed: {error}");
                return;
            }
        }
        let snapshot = match marker::read_through(&root) {
            Ok(state) => state,
            Err(_) => {
                self.pause("marker unreadable").await;
                return;
            }
        };
        let root_dev = match root.stat() {
            Ok(stat) => stat.dev,
            Err(_) => {
                self.pause("root missing").await;
                return;
            }
        };
        let hints = if std::mem::take(&mut self.scan_due) {
            None
        } else {
            hints
        };
        let scopes = match hints {
            None => vec![Scope::All],
            Some(paths) => self.scopes_for_hints(paths).await,
        };
        let scope_list = scopes.clone();
        let rows = match self.load_scope_rows(&scopes).await {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!("scan could not read the index: {e}");
                return;
            }
        };
        let mut cache = ChainCache::new();
        let mut live: HashMap<RelativePath, (FileInfo, Option<FileSignature>)> = HashMap::new();
        let mut flagged_unignore: Vec<(RelativePath, FileInfo, Option<FileSignature>)> = Vec::new();
        for stored in rows {
            if stored.ignored {
                let still = self
                    .ignore_rules
                    .decide(
                        &self.ctx.root,
                        &stored.file.path,
                        stored.file.kind == Kind::Dir,
                        &mut cache,
                    )
                    .is_ignored();
                if still {
                    continue;
                }
                flagged_unignore.push((
                    stored.file.path.clone(),
                    stored.file.clone(),
                    stored.local_sig,
                ));
            }
            live.insert(stored.file.path.clone(), (stored.file, stored.local_sig));
        }
        let root_path = self.ctx.root.clone();
        let ignore_rules = self.ignore_rules.clone();
        let walk = tokio::task::spawn_blocking(move || {
            run_walk(WalkInput {
                root: root_path,
                ignore_rules,
                live,
                scopes,
                root_dev,
            })
        })
        .await;
        let walk = match walk {
            Ok(walk) => walk,
            Err(e) => {
                tracing::warn!("scan walk failed to run: {e}");
                return;
            }
        };
        for warning in &walk.warnings {
            tracing::warn!("folder {}: {warning}", self.ctx.spec.name);
        }
        self.finish_scan(&root, &snapshot, walk, &scope_list, flagged_unignore)
            .await;
    }

    async fn scopes_for_hints(&self, paths: Vec<RelativePath>) -> Vec<Scope> {
        let mut scopes = Vec::with_capacity(paths.len());
        for path in paths {
            let scope = match lstat(&self.ctx.abs(&path)) {
                Ok(stat) if stat.is_dir() => Scope::Under(path),
                _ => {
                    let was_dir = matches!(
                        self.store.get_file(self.folder_id(), &path).await,
                        Ok(Some(row)) if row.file.kind == Kind::Dir
                    );
                    if was_dir {
                        Scope::Under(path)
                    } else {
                        Scope::File(path)
                    }
                }
            };
            scopes.push(scope);
        }
        let scopes = coalesce_scopes(scopes);
        if scopes.len() > MAX_HINT_SCOPES {
            return vec![Scope::All];
        }
        scopes
    }

    async fn load_scope_rows(
        &self,
        scopes: &[Scope],
    ) -> Result<Vec<crate::store::FileRow>, StoreError> {
        if matches!(scopes, [Scope::All]) {
            return self.store.files_for_folder(self.folder_id()).await;
        }
        let mut by_path: HashMap<RelativePath, crate::store::FileRow> = HashMap::new();
        for scope in scopes {
            let Some(path) = scope.path() else {
                continue;
            };
            let mut wanted = vec![path.clone()];
            let mut current = path.as_str();
            while let Some(i) = current.rfind('/') {
                current = &current[..i];
                if let Ok(ancestor) = RelativePath::try_from(current) {
                    wanted.push(ancestor);
                }
            }
            for wanted_path in wanted {
                if let Some(row) = self.store.get_file(self.folder_id(), &wanted_path).await? {
                    by_path.insert(row.file.path.clone(), row);
                }
            }
            if matches!(scope, Scope::Under(_)) {
                for row in self
                    .store
                    .files_under_prefix(self.folder_id(), path)
                    .await?
                {
                    by_path.insert(row.file.path.clone(), row);
                }
            }
        }
        Ok(by_path.into_values().collect())
    }

    async fn finish_scan(
        &mut self,
        root: &DirHandle,
        snapshot: &MarkerState,
        walk: WalkOutput,
        scopes: &[Scope],
        flagged_unignore: Vec<(RelativePath, FileInfo, Option<FileSignature>)>,
    ) {
        let full = matches!(scopes, [Scope::All]);
        self.sync_scan_errors(&walk.item_errors, scopes).await;
        let completed = !walk
            .warnings
            .iter()
            .any(|warning| warning.starts_with("walk error at "));
        if !completed {
            let first = walk
                .warnings
                .iter()
                .find(|warning| warning.starts_with("walk error at "))
                .cloned();
            self.ctx.publish(move |status| status.warning = first);
        } else if full {
            self.ctx.publish(|status| {
                if status
                    .warning
                    .as_deref()
                    .is_some_and(|warning| warning.starts_with("walk error at "))
                {
                    status.warning = None;
                }
            });
        }
        let mut rows: Vec<IndexRow> = Vec::new();
        let mut authoring_failed = false;
        for change in walk.pending {
            let base_version = change
                .base
                .as_ref()
                .map(|file| file.version.clone())
                .unwrap_or_else(Version::default);
            let file = match self
                .author_entry(
                    &change.path,
                    &change.content,
                    &base_version,
                    change.mtime_ns,
                    change.size,
                )
                .await
            {
                Ok(file) => file,
                Err(e) => {
                    authoring_failed = true;
                    tracing::warn!(
                        "folder {}: authoring unavailable at {}: {e}",
                        self.ctx.spec.name,
                        change.path
                    );
                    continue;
                }
            };
            rows.push(IndexRow::from_parts(file, change.sig, false));
        }
        for (path, kind) in &walk.missing {
            if self.restore_mode {
                continue;
            }
            let base_version = match self.store.get_file(self.folder_id(), path).await {
                Ok(Some(stored)) => stored.file.version,
                _ => Version::default(),
            };
            match self.author_tombstone_of(path, *kind, &base_version).await {
                Ok(file) => rows.push(IndexRow::from_parts(file, None, false)),
                Err(e) => {
                    authoring_failed = true;
                    tracing::warn!(
                        "folder {}: tombstone unavailable at {}: {e}",
                        self.ctx.spec.name,
                        path
                    );
                }
            }
        }
        let authored_paths: HashSet<RelativePath> =
            rows.iter().map(|row| row.file.path.clone()).collect();
        let unflagged = !flagged_unignore.is_empty();
        for (path, file, sig) in flagged_unignore {
            if !authored_paths.contains(&path) {
                rows.push(IndexRow::from_parts(file, sig, false));
            }
        }
        let drops: Vec<RelativePath> = if self.restore_mode {
            walk.missing.iter().map(|(path, _)| path.clone()).collect()
        } else {
            Vec::new()
        };
        let replaced = replaced_dirs(rows.iter().map(|row| &row.file));
        rows.sort_by(|a, b| {
            replacement_rank(&a.file.path, a.file.deleted, &replaced)
                .cmp(&replacement_rank(&b.file.path, b.file.deleted, &replaced))
                .then_with(|| match a.file.deleted {
                    false => a.file.path.as_str().cmp(b.file.path.as_str()),
                    true => std::cmp::Ordering::Equal,
                })
        });
        if (!walk.refresh.is_empty() || !walk.to_flag.is_empty())
            && let Ok(mut tx) = self.store.begin_folder_tx(self.folder_id()).await
            && tx.set_local_sigs(&walk.refresh).await.is_ok()
            && tx.set_ignored(&walk.to_flag, true).await.is_ok()
        {
            let _ = tx.commit().await;
        }
        if authoring_failed {
            tracing::warn!(
                "folder {}: scan ran with authoring unavailable",
                self.ctx.spec.name
            );
        }
        let chunk_size = self.options.chunk_rows.max(1);
        let total_chunks = rows.len().div_ceil(chunk_size);
        for (index, chunk) in rows.chunks(chunk_size).enumerate() {
            let is_final = index + 1 == total_chunks;
            self.race("scan_chunk");
            let destructive =
                chunk.iter().any(|row| row.file.deleted) || is_final && !drops.is_empty();
            if destructive
                && let GuardResult::Paused(reason) = self.light_guard(root, snapshot).await
            {
                self.pause(reason).await;
                return;
            }
            if let Err(e) = self
                .commit_scan_chunk(chunk, &drops, completed && full && is_final, root)
                .await
            {
                tracing::warn!(
                    "folder {}: scan chunk commit failed: {e}",
                    self.ctx.spec.name
                );
                return;
            }
        }
        if total_chunks == 0
            && completed
            && full
            && (!drops.is_empty() || self.restore_mode || self.pending_root_dev_write)
            && let Err(e) = self.commit_scan_chunk(&[], &drops, true, root).await
        {
            tracing::warn!(
                "folder {}: scan finalization failed: {e}",
                self.ctx.spec.name
            );
            return;
        }
        self.reapply_needs_for(&authored_paths).await;
        self.release_unignored(unflagged, scopes).await;
        if completed && full {
            super::commit::sweep_parked_after_rescan(&self.ctx.parked_dir(), &self.needs).ok();
            self.sync_watcher(&walk.found_dirs, true).await;
        } else if completed {
            self.sync_watcher(&walk.found_dirs, false).await;
        }
        if completed && (!authored_paths.is_empty() || full) {
            self.try_generation_bump().await;
        }
        if matches!(self.state, super::FolderStateKind::Scanning) {
            self.mark_active();
            self.ctx.bump_epoch();
        }
        self.publish_max_seq();
    }

    async fn sync_scan_errors(&mut self, found: &[(RelativePath, String)], scopes: &[Scope]) {
        let reported: HashSet<&RelativePath> = found.iter().map(|(path, _)| path).collect();
        let stale: Vec<RelativePath> = self
            .item_errors
            .iter()
            .filter(|(path, text)| {
                text.starts_with(SCAN_ERROR_PREFIX)
                    && !reported.contains(path)
                    && scopes.iter().any(|scope| scope.covers(path))
            })
            .map(|(path, _)| path.clone())
            .collect();
        let fresh: Vec<&(RelativePath, String)> = found
            .iter()
            .filter(|(path, text)| self.item_errors.get(path) != Some(text))
            .collect();
        if stale.is_empty() && fresh.is_empty() {
            return;
        }
        let now_ms = self.wall_now_ms();
        let Ok(mut tx) = self.store.begin_folder_tx(self.folder_id()).await else {
            return;
        };
        for path in &stale {
            if tx.delete_item_error(path).await.is_err() {
                return;
            }
        }
        for (path, text) in &fresh {
            if tx.put_item_error(path, text, now_ms).await.is_err() {
                return;
            }
        }
        if tx.commit().await.is_err() {
            return;
        }
        for path in stale {
            self.item_errors.remove(&path);
        }
        for (path, text) in fresh {
            self.item_errors.insert(path.clone(), text.clone());
        }
    }

    async fn reapply_needs_for(&mut self, paths: &HashSet<RelativePath>) {
        let targets: Vec<FileInfo> = paths
            .iter()
            .filter_map(|path| self.needs.get(path))
            .filter(|tracked| {
                matches!(
                    tracked.row.state.as_str(),
                    super::needs::STATE_PULL
                        | super::needs::STATE_BLOCKED
                        | super::needs::STATE_FAILED
                )
            })
            .map(|tracked| tracked.row.target.clone())
            .collect();
        for target in targets {
            self.reapply(target).await;
        }
    }

    async fn release_unignored(&mut self, unflagged: bool, scopes: &[Scope]) {
        let mut cache = ChainCache::new();
        let released: Vec<FileInfo> = self
            .needs
            .values()
            .filter(|tracked| {
                tracked.row.state == super::needs::STATE_IGNORED
                    && scopes.iter().any(|scope| scope.covers(&tracked.row.path))
                    && !self
                        .ignore_rules
                        .decide(
                            &self.ctx.root,
                            &tracked.row.path,
                            tracked.row.target.kind == Kind::Dir,
                            &mut cache,
                        )
                        .is_ignored()
            })
            .map(|tracked| tracked.row.target.clone())
            .collect();
        if unflagged || !released.is_empty() {
            self.reset_watch.arm(RESET_IGNORE);
        }
        for target in released {
            self.reapply(target).await;
        }
    }

    async fn commit_scan_chunk(
        &mut self,
        chunk: &[IndexRow],
        drops: &[RelativePath],
        final_full_chunk: bool,
        root: &DirHandle,
    ) -> Result<(), StoreError> {
        let seqs = self.alloc_seqs(chunk.len());
        let now_ms = self.wall_now_ms();
        let mut tx = self.store.begin_folder_tx(self.folder_id()).await?;
        let writes: Vec<crate::store::FileWrite> = chunk.iter().map(IndexRow::as_write).collect();
        tx.put_files(&writes, &seqs, now_ms).await?;
        if final_full_chunk && !drops.is_empty() {
            tx.drop_rows(drops).await?;
        }
        if final_full_chunk {
            let stat = root.stat().ok();
            if self.restore_mode {
                tx.set_folder_flags(false, stat.map(|s| s.dev), None, None)
                    .await?;
                tx.delete_progress().await?;
                #[cfg(test)]
                self.hold_at("reset_commit").await;
            } else if self.pending_root_dev_write {
                tx.set_folder_flags(false, stat.map(|s| s.dev), None, None)
                    .await?;
            }
        }
        tx.commit().await?;
        if final_full_chunk {
            let restored = std::mem::take(&mut self.restore_mode);
            self.pending_root_dev_write = false;
            if restored {
                self.ctx.bump_epoch();
            }
        }
        if let Some(max) = seqs.iter().max() {
            self.max_seq = self.max_seq.max(*max);
        }
        Ok(())
    }

    async fn sync_watcher(&self, found_dirs: &[PathBuf], prune: bool) {
        let Some(watcher) = self.watcher.clone() else {
            return;
        };
        let dirs = found_dirs.to_vec();
        let _ = tokio::task::spawn_blocking(move || watcher.sync(&dirs, prune)).await;
    }

    async fn author_entry(
        &self,
        rel: &RelativePath,
        content: &StatContent,
        base_version: &Version,
        mtime_ns: i64,
        size: u64,
    ) -> Result<FileInfo, String> {
        let (replica, counter) = self.draw_author().await.map_err(draw_error_message)?;
        let version = base_version.author(replica, counter);
        let (hash, symlink_target, executable) = match content {
            StatContent::Regular { hash, executable } => (Some(*hash), None, *executable),
            StatContent::Directory => (None, None, false),
            StatContent::Symlink(target) => (None, Some(target.clone()), false),
        };
        Ok(FileInfo {
            path: rel.clone(),
            kind: content.kind(),
            size,
            mtime_ns,
            executable,
            hash,
            symlink_target,
            deleted: false,
            version,
            modified_by: self.device,
            seq: 0,
        })
    }

    pub(crate) async fn author_tombstone_of(
        &self,
        path: &RelativePath,
        kind: Kind,
        base_version: &Version,
    ) -> Result<FileInfo, String> {
        let (replica, counter) = self.draw_author().await.map_err(draw_error_message)?;
        let version = base_version.author(replica, counter);
        Ok(FileInfo {
            path: path.clone(),
            kind,
            size: 0,
            mtime_ns: 0,
            executable: false,
            hash: None,
            symlink_target: None,
            deleted: true,
            version,
            modified_by: self.device,
            seq: 0,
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
        {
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

fn has_missing_ancestor(path: &RelativePath, missing_dirs: &HashSet<RelativePath>) -> bool {
    let mut current = path.as_str();
    while let Some(i) = current.rfind('/') {
        current = &current[..i];
        if RelativePath::try_from(current).is_ok_and(|ancestor| missing_dirs.contains(&ancestor)) {
            return true;
        }
    }
    false
}

pub(crate) fn replaced_dirs<'a>(
    rows: impl IntoIterator<Item = &'a FileInfo>,
) -> HashSet<RelativePath> {
    rows.into_iter()
        .filter(|row| !row.deleted && row.kind != Kind::Dir)
        .map(|row| row.path.clone())
        .collect()
}

pub(crate) fn replacement_rank(
    path: &RelativePath,
    deleted: bool,
    replaced: &HashSet<RelativePath>,
) -> usize {
    if !deleted {
        1
    } else if has_missing_ancestor(path, replaced) {
        0
    } else {
        2
    }
}

fn draw_error_message(error: super::actor::DrawError) -> String {
    match error {
        super::actor::DrawError::Holdoff => "authoring held off".to_string(),
        super::actor::DrawError::Store(e) => e.to_string(),
    }
}

fn parent_dir_path(path: &RelativePath) -> Option<RelativePath> {
    path.as_str()
        .rfind('/')
        .and_then(|i| RelativePath::try_from(&path.as_str()[..i]).ok())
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
    for (name, stat) in entries {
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
            || input
                .ignore_rules
                .decide(&input.root, &child_rel, is_dir, &mut cache)
                .is_ignored()
        {
            output.ignored_skipped += 1;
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
    if super::is_bare_repository(&abs) {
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
    output.seen.insert(rel.clone());
    let base = input.live.get(&rel).map(|(file, _)| file.clone());
    match &base {
        Some(file) if !file.deleted && file.kind == Kind::Dir => return,
        Some(file) if file.deleted && !has_child && has_ignored_child => return,
        _ => {}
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
    let content = match stat_content(&input.root, &rel, stat) {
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
                executable: stat.executable(),
            })
            .map_err(|e| ContentProblem::Io(e.to_string()));
    }
    Err(ContentProblem::Unsupported)
}
