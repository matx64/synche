use super::actor::FolderActor;
use super::apply::IndexRow;
use super::author::DrawFail;
use super::ignore::{ChainCache, KeptIgnores};
use super::marker::{self, MarkerState, StartDecision};
use super::resets::RESET_IGNORE;
use super::walk::{
    MAX_HINT_SCOPES, SCAN_ERROR_PREFIX, Scope, StatContent, WalkInput, WalkOutput, coalesce_scopes,
    has_missing_ancestor, run_walk,
};
use crate::folder::GitNote;
use crate::folder::sys::{DirHandle, lstat};
use crate::git::RepoKind;
use crate::model::{FileInfo, Kind, Version, VersionFull};
use crate::store::{KeptRules, StoreError};
use crate::util::hash::FileSignature;
use crate::util::paths::RelativePath;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::str::FromStr;

const KEPT_RULES_GRACE_MS: i64 = 60_000;

#[derive(Debug)]
pub(crate) enum GuardResult {
    Proceed,
    Paused(&'static str),
    Failed(String),
}

pub(crate) enum BatchGuard {
    Accept,
    Refuse,
    Rescan,
}

impl FolderActor {
    pub(crate) async fn guard(&mut self, root: &DirHandle) -> GuardResult {
        let fd_stat = match root.stat() {
            Ok(stat) => stat,
            Err(_) => return GuardResult::Paused(marker::ROOT_MISSING),
        };
        match lstat(&self.ctx.root) {
            Ok(path_stat) if path_stat.dev == fd_stat.dev && path_stat.ino == fd_stat.ino => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return GuardResult::Paused(marker::ROOT_MISSING);
            }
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
            self.root_returned,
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
                self.root_returned = false;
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
                self.root_returned = false;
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
            .set_folder_flags(
                restore_pending,
                (!restore_pending).then_some(root_dev),
                Some(generation),
                index_id,
            )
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

    pub(crate) async fn flag_guard_pause(&mut self, reason: &str) {
        if self.guard_pause.is_some() {
            return;
        }
        self.guard_pause = Some(reason.to_string());
        self.guard_retry_at = self.wall_now_ms() + self.guard_retry_backoff_ms;
        self.ctx.publish(|status| {
            status.state = super::FolderStateKind::Paused(reason.to_string());
            status.warning = Some(reason.to_string());
        });
    }

    fn clear_guard_pause(&mut self) {
        let Some(reason) = self.guard_pause.take() else {
            return;
        };
        tracing::info!("folder guard recovered: {reason}");
        let state = self.state.clone();
        self.ctx.publish(|status| {
            status.state = state;
            if status.warning.as_deref() == Some(reason.as_str()) {
                status.warning = None;
            }
        });
        self.ctx.bump_epoch();
    }

    pub(crate) async fn remote_guard(&mut self) -> BatchGuard {
        let root = match DirHandle::open_root(&self.ctx.root) {
            Ok(root) => root,
            Err(_) => {
                self.pause(marker::ROOT_MISSING).await;
                return BatchGuard::Refuse;
            }
        };
        match self.guard(&root).await {
            GuardResult::Proceed if self.scan_due => {
                self.clear_guard_pause();
                BatchGuard::Rescan
            }
            GuardResult::Proceed => {
                self.clear_guard_pause();
                BatchGuard::Accept
            }
            GuardResult::Paused(reason) => {
                self.pause(reason).await;
                BatchGuard::Refuse
            }
            GuardResult::Failed(error) => {
                tracing::warn!("folder guard failed: {error}");
                self.flag_guard_pause(&error).await;
                BatchGuard::Refuse
            }
        }
    }

    pub(crate) async fn light_guard(
        &self,
        root: &DirHandle,
        snapshot: &MarkerState,
    ) -> GuardResult {
        let Ok(fd_stat) = root.stat() else {
            return GuardResult::Paused(marker::ROOT_MISSING);
        };
        match lstat(&self.ctx.root) {
            Ok(path_stat) if path_stat.dev == fd_stat.dev && path_stat.ino == fd_stat.ino => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return GuardResult::Paused(marker::ROOT_MISSING);
            }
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
                self.pause(marker::ROOT_MISSING).await;
                return;
            }
        };
        let guard_result = self.guard(&root).await;
        match guard_result {
            GuardResult::Proceed => self.clear_guard_pause(),
            GuardResult::Paused(reason) => {
                self.pause(reason).await;
                return;
            }
            GuardResult::Failed(error) => {
                tracing::warn!("folder guard failed: {error}");
                self.flag_guard_pause(&error).await;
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
                self.pause(marker::ROOT_MISSING).await;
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
        let kept_ignores = self.kept_ignores().await;
        let mut cache = kept_ignores.cache().unwrap_or_default();
        let kept = kept_ignores.clone();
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
                    .is_ignored()
                    || self.ctx.is_local_worktree(&stored.file.path);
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
        let local_worktrees = self.ctx.local_worktrees();
        let stop = self.ctx.stop_signal();
        let walking = tokio::task::spawn_blocking(move || {
            run_walk(WalkInput {
                root: root_path,
                ignore_rules,
                live,
                scopes,
                root_dev,
                local_worktrees,
                kept_ignores,
                stop,
            })
        });
        let walk = tokio::select! {
            walk = walking => walk,
            () = self.ctx.stopped() => return,
        };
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
        self.finish_scan(&root, &snapshot, walk, &scope_list, flagged_unignore, &kept)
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
                if let Ok(ancestor) = RelativePath::from_str(current) {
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
        kept: &KeptIgnores,
    ) {
        let full = matches!(scopes, [Scope::All]);
        let mut item_errors = walk.item_errors.clone();
        let full_row = format!("{SCAN_ERROR_PREFIX}{VersionFull}");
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
        self.ctx.update_repos(
            |repo| {
                completed
                    && scopes.iter().any(|scope| match &repo.path {
                        Some(path) => scope.covers(path),
                        None => matches!(scope, Scope::All),
                    })
            },
            walk.repos,
        );
        let capability = (!self.ctx.repos().is_empty())
            .then(|| self.options.git.warning())
            .flatten();
        self.ctx.set_git_note(GitNote::Capability, "", capability);
        let has_root_repo = self
            .ctx
            .repos()
            .iter()
            .any(|repo| repo.path.is_none() && repo.kind == RepoKind::Repository);
        if has_root_repo {
            if !self.exclude_written {
                self.write_exclude_line().await;
                self.exclude_written = true;
            }
        } else {
            self.exclude_written = false;
        }
        let mut rows: Vec<IndexRow> = Vec::new();
        let mut authoring_failed = false;
        for change in walk.pending {
            if self.ctx.stopping() {
                return;
            }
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
                Err(DrawFail::Full) => {
                    item_errors.push((change.path.clone(), full_row.clone()));
                    continue;
                }
                Err(e) => {
                    authoring_failed = true;
                    tracing::warn!(
                        "folder {}: authoring unavailable at {}: {}",
                        self.ctx.spec.name,
                        change.path,
                        e.to_message()
                    );
                    continue;
                }
            };
            rows.push(IndexRow::from_parts(file, change.sig, false));
        }
        for (path, kind) in &walk.missing {
            if self.ctx.stopping() {
                return;
            }
            if self.restore_mode {
                continue;
            }
            let base_version = match self.store.get_file(self.folder_id(), path).await {
                Ok(Some(stored)) => stored.file.version,
                _ => Version::default(),
            };
            match self.author_tombstone_of(path, *kind, &base_version).await {
                Ok(file) => rows.push(IndexRow::from_parts(file, None, false)),
                Err(DrawFail::Full) => item_errors.push((path.clone(), full_row.clone())),
                Err(e) => {
                    authoring_failed = true;
                    tracing::warn!(
                        "folder {}: tombstone unavailable at {}: {}",
                        self.ctx.spec.name,
                        path,
                        e.to_message()
                    );
                }
            }
        }
        self.sync_scan_errors(&item_errors, scopes).await;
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
            if self.ctx.stopping() {
                return;
            }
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
        self.release_unignored(unflagged, scopes, kept).await;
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

    async fn kept_ignores(&mut self) -> KeptIgnores {
        let now = self.wall_now_ms();
        let cutoff = now - KEPT_RULES_GRACE_MS;
        let stored = self
            .store
            .kept_ignore_rules(self.folder_id(), &self.device, now, cutoff)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!("could not read the kept ignore rules: {error}");
                Vec::new()
            });
        let mut kept = KeptIgnores::default();
        for KeptRules {
            path,
            rules,
            stored_at,
            stale,
        } in stored
        {
            let file = self.ctx.root.join(&path);
            let replaced = lstat(&file).is_ok();
            if !stale && !replaced {
                kept.add(file, &rules);
                if stored_at >= cutoff {
                    self.kept_rules_end = Some(stored_at + KEPT_RULES_GRACE_MS);
                }
                continue;
            }
            if let Err(error) = self
                .store
                .forget_ignore_rules(self.folder_id(), &path)
                .await
            {
                tracing::warn!("could not drop kept ignore rules: {error}");
            } else if !replaced {
                self.ctx.push_hints(true, []);
            }
        }
        kept
    }

    async fn release_unignored(&mut self, unflagged: bool, scopes: &[Scope], kept: &KeptIgnores) {
        let mut cache = ChainCache::new();
        let mut kept_cache = kept.cache().unwrap_or_default();
        let released: Vec<FileInfo> = self
            .needs
            .values()
            .filter(|tracked| {
                tracked.row.state == super::needs::STATE_IGNORED
                    && scopes.iter().any(|scope| scope.covers(&tracked.row.path))
                    && !self.ctx.is_local_worktree(&tracked.row.path)
                    && !self
                        .ignore_rules
                        .decide(
                            &self.ctx.root,
                            &tracked.row.path,
                            tracked.row.target.kind == Kind::Dir,
                            if tracked.row.target.deleted {
                                &mut kept_cache
                            } else {
                                &mut cache
                            },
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
        self.warn_wide_rows(chunk);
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
    ) -> Result<FileInfo, DrawFail> {
        self.require_room(base_version).await?;
        let (replica, counter) = self.draw_author().await.map_err(draw_fail)?;
        let version = base_version
            .author(replica, counter)
            .map_err(|_| DrawFail::Full)?;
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
    ) -> Result<FileInfo, DrawFail> {
        self.require_room(base_version).await?;
        let (replica, counter) = self.draw_author().await.map_err(draw_fail)?;
        let version = base_version
            .author(replica, counter)
            .map_err(|_| DrawFail::Full)?;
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

fn draw_fail(error: super::actor::DrawError) -> DrawFail {
    match error {
        super::actor::DrawError::Holdoff => DrawFail::Holdoff,
        super::actor::DrawError::Store(e) => DrawFail::Other(e.to_string()),
    }
}
