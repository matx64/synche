use crate::folder::activity::{Direction, Transfer};
use crate::folder::apply::{BatchState, Compared, IndexRow, map_compare};
use crate::folder::author::Recheck;
use crate::folder::commit::{self, check_ancestors, materialize_copy, prepare_staged};
use crate::folder::needs::{
    self, NeedRow, STATE_COPY, STATE_FAILED, STATE_HELD, STATE_PULL, TrackedNeed,
};
use crate::folder::sys::{lstat, stat_executable};
use crate::model::DeviceId;
use crate::model::{FileInfo, Kind, Version};
use crate::util::hash::compute_hash_blocking;
use crate::util::paths::RelativePath;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use super::actor::FolderActor;

const PULL_CONCURRENCY: usize = 4;
const READY_CAP: usize = 256;

impl FolderActor {
    pub(crate) fn dispatch_due_pulls(&mut self) {
        if self.state.paused() || self.ctx.stopping() {
            return;
        }
        let Some(puller) = self.options.puller.clone() else {
            return;
        };
        let room = PULL_CONCURRENCY.saturating_sub(self.in_flight.len());
        if room == 0 {
            return;
        }
        let now = tokio::time::Instant::now();
        if self.ready.is_empty() {
            self.ready = self.next_ready(now);
        }
        for _ in 0..room {
            let path = loop {
                let Some(path) = self.ready.pop_front() else {
                    return;
                };
                if self
                    .needs
                    .get(&path)
                    .is_some_and(|need| self.can_pull(need, now))
                {
                    break path;
                }
            };
            let Some(tracked) = self.needs.get(&path) else {
                continue;
            };
            let row = tracked.row.clone();
            self.in_flight.insert(path.clone());
            let source = self.sources.get(&path).copied();
            puller.request(self.folder_id(), &row, source);
        }
    }

    fn can_pull(&self, need: &TrackedNeed, now: tokio::time::Instant) -> bool {
        matches!(need.row.state.as_str(), STATE_PULL | STATE_COPY)
            && need.is_due(now)
            && !self.in_flight.contains(&need.row.path)
    }

    fn next_ready(&self, now: tokio::time::Instant) -> VecDeque<RelativePath> {
        let mut due: Vec<(u64, &RelativePath)> = self
            .needs
            .values()
            .filter(|need| self.can_pull(need, now))
            .map(|need| (need.row.target.seq, &need.row.path))
            .collect();
        if due.len() > READY_CAP {
            due.select_nth_unstable(READY_CAP);
            due.truncate(READY_CAP);
        }
        due.sort_unstable();
        due.into_iter().map(|(_, path)| path.clone()).collect()
    }

    pub(crate) fn handle_peer_ready(&mut self, peer: DeviceId) {
        if let Some(puller) = &self.options.puller {
            puller.forget(self.folder_id(), peer);
        }
        let wall_now = self.wall_now_ms();
        self.needs.reset_transfers(wall_now);
        self.dispatch_due_pulls();
    }

    pub(crate) fn handle_pull_failed(&mut self, path: RelativePath, error: String) {
        self.in_flight.remove(&path);
        let now = tokio::time::Instant::now();
        let wall_now = self.wall_now_ms();
        let failed = self.needs.update(&path, |tracked| {
            tracked.record_failure(
                needs::PULL_BACKOFF_START_MS,
                needs::PULL_BACKOFF_MAX_MS,
                now,
                wall_now,
                &error,
            )
        });
        if failed.is_none() {
            return;
        }
        self.item_errors.insert(path, error);
        self.publish_status();
    }

    pub(crate) async fn handle_pull_done(
        &mut self,
        path: RelativePath,
        staged: PathBuf,
        from: Option<DeviceId>,
    ) {
        self.in_flight.remove(&path);
        if self.state.paused() {
            let _ = std::fs::remove_file(&staged);
            return;
        }
        let need = match self.needs.get(&path) {
            Some(tracked)
                if matches!(tracked.row.state.as_str(), STATE_PULL | STATE_COPY)
                    && tracked.row.target.hash.is_some() =>
            {
                tracked.row.clone()
            }
            _ => {
                let _ = std::fs::remove_file(&staged);
                return;
            }
        };
        let Some(want_hash) = need.target.hash else {
            return;
        };
        let hashing = tokio::task::spawn_blocking({
            let staged = staged.clone();
            move || compute_hash_blocking(&staged)
        });
        let hashed = tokio::select! {
            hashed = hashing => hashed,
            () = self.ctx.stopped() => return,
        };
        match hashed {
            Ok(Ok(hashed)) if hashed.hash == want_hash => {}
            Ok(Ok(_)) => {
                self.fail_pull(&need, &staged, "staged hash mismatch").await;
                return;
            }
            _ => {
                self.fail_pull(&need, &staged, "staged file unreadable")
                    .await;
                return;
            }
        }
        if !matches!(self.remote_guard().await, super::scan::BatchGuard::Accept) {
            let _ = std::fs::remove_file(&staged);
            return;
        }
        if need.state == STATE_COPY {
            self.commit_copy(need, staged, from).await;
        } else {
            self.commit_pull(need, staged, from).await;
        }
        if !self.needs.contains_key(&path) {
            self.dispatch_due_pulls();
        }
    }

    fn record_received(&self, path: &RelativePath, from: Option<DeviceId>) {
        if let Some(device) = from {
            self.ctx.activity.record(Transfer {
                direction: Direction::Received,
                path: path.as_str().to_string(),
                device,
                at_ms: self.wall_now_ms(),
            });
        }
    }

    async fn commit_pull(&mut self, need: NeedRow, staged: PathBuf, from: Option<DeviceId>) {
        let path = need.path.clone();
        if let Err(error) = check_ancestors(&self.ctx.root, &path) {
            self.demote_to_failed(&need, Some(&staged), &error).await;
            return;
        }
        let mut bs = BatchState::new();
        let local = self.read_row(&path, &mut bs).await;
        let sig = match self.recheck_disk(&path, local.clone(), &mut bs).await {
            Ok(Recheck::Fresh | Recheck::Missing) => None,
            Ok(Recheck::InSync(sig)) => sig,
            Ok(Recheck::Authored(_)) => {
                let _ = std::fs::remove_file(&staged);
                self.flush(&mut bs).await;
                self.reapply(need.target).await;
                return;
            }
            Ok(Recheck::Holdoff) => {
                self.demote_to_failed(&need, Some(&staged), "local change pending")
                    .await;
                return;
            }
            Err(error) => {
                self.demote_to_failed(&need, Some(&staged), &error).await;
                return;
            }
        };
        let merged = match map_compare(local.clone(), need.target.clone()) {
            Compared::Dominates { merged, .. } | Compared::EqualWrite { merged } => merged,
            _ => {
                let _ = std::fs::remove_file(&staged);
                self.flush(&mut bs).await;
                self.reapply(need.target).await;
                return;
            }
        };
        if let Err(error) = self.ensure_parents_blocking(&path).await {
            self.demote_to_failed(&need, Some(&staged), &error).await;
            return;
        }
        if let Err(error) = self.author_parent_rows(&path, &mut bs).await {
            self.demote_to_failed(&need, Some(&staged), &error).await;
            return;
        }
        let abs = self.ctx.abs(&path);
        let mut sig = sig;
        if lstat(&abs).is_ok_and(|stat| stat.is_dir()) {
            match self.clear_directory(&need, &staged, from, &mut bs).await {
                DirOutcome::Cleared => sig = None,
                DirOutcome::Handled => return,
            }
        }
        if let Err(error) = prepare_staged(&staged, &need.target) {
            self.demote_to_failed(&need, Some(&staged), &error.to_string())
                .await;
            return;
        }
        let live_file = local
            .as_ref()
            .filter(|row| !row.file.deleted && row.file.kind == Kind::File);
        let local_hash = live_file.and_then(|row| row.file.hash);
        let base_version = local
            .as_ref()
            .map(|row| row.file.version.clone())
            .unwrap_or_default();
        let result = self
            .commit_file_blocking(&path, &staged, sig, local_hash, &bs)
            .await;
        match result {
            Ok(outcome) => {
                self.record_received(&path, from);
                self.hold_at("after_commit").await;
                self.settle_commit(merged, &outcome, &base_version, &mut bs)
                    .await;
                bs.need_deletes.push(path);
                self.flush(&mut bs).await;
            }
            Err(error) if commit::is_target_moved(&error) => {
                let _ = std::fs::remove_file(&staged);
                self.flush(&mut bs).await;
                self.rearm(&path);
            }
            Err(error) if commit::is_displaced_kept(&error) => {
                self.demote_to_failed(&need, None, &format!("commit failed: {error}"))
                    .await;
            }
            Err(error) => {
                self.demote_to_failed(&need, Some(&staged), &format!("commit failed: {error}"))
                    .await;
            }
        }
    }

    pub(crate) fn rearm(&mut self, path: &RelativePath) {
        self.needs.update(path, |tracked| tracked.due = None);
    }

    async fn clear_directory(
        &mut self,
        need: &NeedRow,
        staged: &Path,
        from: Option<DeviceId>,
        bs: &mut BatchState,
    ) -> DirOutcome {
        let path = &need.path;
        match std::fs::remove_dir(self.ctx.abs(path)) {
            Ok(()) => DirOutcome::Cleared,
            Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => {
                if !self.has_live_children(path, bs).await {
                    self.demote_to_failed(need, Some(staged), "blocked by ignored content")
                        .await;
                    return DirOutcome::Handled;
                }
                let authored = match self.author_change_of(Kind::Dir, path, bs).await {
                    Ok(authored) => authored,
                    Err(error) => {
                        self.demote_to_failed(need, Some(staged), &error).await;
                        return DirOutcome::Handled;
                    }
                };
                let sig = lstat(&self.ctx.abs(path)).ok().map(|s| s.sig());
                bs.write_row(IndexRow::from_parts(authored.clone(), sig, false));
                if let Err(error) = self.record_copy_need(&need.target, &authored, bs) {
                    self.demote_to_failed(need, Some(staged), &error).await;
                    return DirOutcome::Handled;
                }
                bs.need_deletes.push(path.clone());
                let Some(copy_need) = bs
                    .need_writes
                    .iter()
                    .find(|row| row.state == STATE_COPY)
                    .cloned()
                else {
                    self.demote_to_failed(need, Some(staged), "copy name unavailable")
                        .await;
                    return DirOutcome::Handled;
                };
                self.flush(bs).await;
                self.commit_copy(copy_need, staged.to_path_buf(), from)
                    .await;
                DirOutcome::Handled
            }
            Err(e) => {
                self.demote_to_failed(need, Some(staged), &format!("commit failed: {e}"))
                    .await;
                DirOutcome::Handled
            }
        }
    }

    async fn commit_copy(&mut self, need: NeedRow, staged: PathBuf, from: Option<DeviceId>) {
        let Some(origin) = need.copy_of.clone() else {
            self.demote_to_failed(&need, Some(&staged), "copy need without an origin")
                .await;
            return;
        };
        let mut bs = BatchState::new();
        let parents = match check_ancestors(&self.ctx.root, &need.path) {
            Ok(()) => self.ensure_parents_blocking(&need.path).await,
            Err(error) => Err(error),
        };
        if let Err(error) = parents {
            self.demote_to_failed(&need, Some(&staged), &error).await;
            return;
        }
        if let Err(error) = self.author_parent_rows(&need.path, &mut bs).await {
            self.demote_to_failed(&need, Some(&staged), &error).await;
            return;
        }
        if let Err(error) = prepare_staged(&staged, &need.target) {
            self.demote_to_failed(&need, Some(&staged), &error.to_string())
                .await;
            return;
        }
        let mut loser = need.target.clone();
        loser.path = origin.clone();
        let placed = materialize_copy(self.ctx.root.clone(), loser, Some(staged.clone())).await;
        let Ok(Some(copy_path)) = placed else {
            self.demote_to_failed(&need, Some(&staged), "copy name exhausted")
                .await;
            return;
        };
        self.record_received(&copy_path, from);
        let _ = std::fs::remove_file(&staged);
        let mut row = need.target.clone();
        row.path = copy_path.clone();
        let sig = lstat(&self.ctx.abs(&copy_path)).ok().map(|s| s.sig());
        bs.write_row(IndexRow::from_parts(row, sig, false));
        bs.need_deletes.push(need.path.clone());
        bs.item_error_clears.push(need.path);
        self.flush(&mut bs).await;
        let winner = self.needs.get(&origin).filter(|need| need.is_blocked());
        if let Some(target) = winner.map(|need| need.row.target.clone()) {
            self.release_if_unblocked(target).await;
        }
    }

    pub(crate) async fn keep_displaced(
        &mut self,
        displaced: &Path,
        origin: &RelativePath,
        base: &Version,
        bs: &mut BatchState,
    ) {
        if self.copy_displaced(displaced, origin, base, bs).await {
            return;
        }
        match commit::quarantine_displaced(&self.ctx.root, displaced, origin) {
            Some(kept) => {
                tracing::warn!("displaced content of {origin} kept at {}", kept.display())
            }
            None => tracing::warn!(
                "displaced content of {origin} could not be kept; it stays at {}",
                displaced.display()
            ),
        }
    }

    async fn copy_displaced(
        &mut self,
        displaced: &Path,
        origin: &RelativePath,
        base: &Version,
        bs: &mut BatchState,
    ) -> bool {
        let Some(stat) = lstat(displaced).ok() else {
            return false;
        };
        let stored_exec = self
            .read_row(origin, bs)
            .await
            .map(|row| row.file.executable)
            .unwrap_or(false);
        let loser = if stat.is_regular() {
            let hashed = tokio::task::spawn_blocking({
                let displaced = displaced.to_path_buf();
                move || compute_hash_blocking(&displaced)
            })
            .await;
            let Ok(Ok(hashed)) = hashed else {
                return false;
            };
            FileInfo {
                path: origin.clone(),
                kind: Kind::File,
                size: stat.size,
                mtime_ns: stat.mtime_ns,
                executable: stat_executable(&stat, stored_exec),
                hash: Some(hashed.hash),
                symlink_target: None,
                deleted: false,
                version: base.clone(),
                modified_by: self.device,
                seq: 0,
            }
        } else if stat.is_symlink() {
            let Ok(target) = std::fs::read_link(displaced) else {
                return false;
            };
            FileInfo {
                path: origin.clone(),
                kind: Kind::Symlink,
                size: 0,
                mtime_ns: stat.mtime_ns,
                executable: false,
                hash: None,
                symlink_target: Some(target.to_string_lossy().to_string()),
                deleted: false,
                version: base.clone(),
                modified_by: self.device,
                seq: 0,
            }
        } else {
            return false;
        };
        let copy_path = if loser.kind == Kind::Symlink {
            commit::materialize_symlink_copy(&self.ctx.root, &loser).ok()
        } else {
            match materialize_copy(
                self.ctx.root.clone(),
                loser.clone(),
                Some(displaced.to_path_buf()),
            )
            .await
            {
                Ok(Some(path)) => Some(path),
                _ => None,
            }
        };
        let Some(copy_path) = copy_path else {
            return false;
        };
        let _ = std::fs::remove_file(displaced);
        let mut row = loser;
        row.path = copy_path.clone();
        row.version = match self.author_version(base).await {
            Ok(version) => version,
            Err(error) => {
                tracing::warn!(
                    "{copy_path} is left for the next scan to index: {}",
                    error.to_message()
                );
                self.ctx.push_hints(false, [copy_path]);
                return true;
            }
        };
        let sig = lstat(&self.ctx.abs(&copy_path)).ok().map(|s| s.sig());
        bs.write_row(IndexRow::from_parts(row, sig, false));
        true
    }

    pub(crate) async fn flush(&mut self, bs: &mut BatchState) -> bool {
        if bs.row_writes.is_empty()
            && bs.row_drops.is_empty()
            && bs.need_writes.is_empty()
            && bs.need_deletes.is_empty()
            && bs.item_errors.is_empty()
            && bs.item_error_clears.is_empty()
        {
            return true;
        }
        match self.commit_batch(None, bs).await {
            Ok(()) => {
                self.apply_pending_needs(bs);
                self.publish_max_seq();
                true
            }
            Err(error) => {
                tracing::warn!("transaction failed; disk state wins on the next scan: {error}");
                false
            }
        }
    }

    pub(crate) async fn reapply(&mut self, target: FileInfo) {
        let mut bs = BatchState::new();
        bs.need_deletes.push(target.path.clone());
        if let Err(error) = self.apply_one(target, &mut bs).await {
            tracing::warn!("reapply dropped a row: {error}");
        }
        self.flush(&mut bs).await;
    }

    pub(crate) async fn release_unblocked(&mut self) {
        if self.state.paused() {
            return;
        }
        let blocked: Vec<FileInfo> = self
            .needs
            .values()
            .filter(|tracked| tracked.is_blocked())
            .map(|tracked| tracked.row.target.clone())
            .collect();
        for target in blocked {
            if self.ctx.stopping() {
                return;
            }
            self.release_if_unblocked(target).await;
        }
    }

    async fn release_if_unblocked(&mut self, target: FileInfo) {
        let bs = BatchState::new();
        if !self.c3_blocked(&target.path, &target.version, &bs).await {
            self.reapply(target).await;
        }
    }

    pub(crate) async fn release_worktree_holds(&mut self) {
        if self.state.paused() {
            return;
        }
        let wall_now = self.wall_now_ms();
        let due: Vec<FileInfo> = self
            .needs
            .values()
            .filter(|tracked| tracked.row.state == STATE_HELD)
            .filter(|tracked| {
                tracked.row.next_retry_at <= wall_now
                    || !self.ctx.pending_worktree_covering(&tracked.row.path)
            })
            .map(|tracked| tracked.row.target.clone())
            .collect();
        for target in due {
            if self.ctx.stopping() {
                return;
            }
            self.reapply(target).await;
        }
    }

    pub(crate) async fn retry_under_new_dirs(&mut self) {
        let dirs = std::mem::take(&mut self.new_dirs);
        let waiting: std::collections::HashSet<RelativePath> = self
            .needs
            .values()
            .filter(|tracked| tracked.row.state == STATE_FAILED)
            .map(|tracked| tracked.row.path.clone())
            .filter(|path| {
                dirs.iter()
                    .any(|dir| path != dir && path.starts_with_dir(dir))
            })
            .collect();
        if !waiting.is_empty() {
            self.retry_failed(Some(&waiting), true).await;
        }
    }

    pub(crate) async fn retry_failed(
        &mut self,
        only: Option<&std::collections::HashSet<RelativePath>>,
        force: bool,
    ) {
        if self.state.paused() {
            return;
        }
        let now = tokio::time::Instant::now();
        let due: Vec<FileInfo> = self
            .needs
            .values()
            .filter(|tracked| {
                tracked.row.state == STATE_FAILED
                    && (force || tracked.is_due(now))
                    && only.is_none_or(|paths| paths.contains(&tracked.row.path))
            })
            .map(|tracked| tracked.row.target.clone())
            .collect();
        for target in due {
            if self.ctx.stopping() {
                return;
            }
            self.reapply(target).await;
        }
    }

    pub(crate) async fn fail_pull(&mut self, need: &NeedRow, staged: &Path, error: &str) {
        let _ = std::fs::remove_file(staged);
        let now = tokio::time::Instant::now();
        let wall_now = self.wall_now_ms();
        if self
            .needs
            .get(&need.path)
            .is_none_or(|tracked| tracked.row.target != need.target)
        {
            return;
        }
        let failed = self.needs.update(&need.path, |tracked| {
            tracked.record_failure(
                needs::PULL_BACKOFF_START_MS,
                needs::PULL_BACKOFF_MAX_MS,
                now,
                wall_now,
                error,
            )
        });
        let Some(row) = failed.map(|tracked| tracked.row.clone()) else {
            return;
        };
        self.persist_need_error(&row, error).await;
    }

    pub(crate) async fn demote_to_failed(
        &mut self,
        need: &NeedRow,
        staged: Option<&Path>,
        error: &str,
    ) {
        if let Some(staged) = staged {
            let _ = std::fs::remove_file(staged);
        }
        let mut row = need.clone();
        row.state = STATE_FAILED.to_string();
        let mut tracked = TrackedNeed::from_row(row);
        tracked.row.attempts = need.attempts;
        tracked.record_failure(
            needs::APPLY_BACKOFF_START_MS,
            needs::APPLY_BACKOFF_MAX_MS,
            tokio::time::Instant::now(),
            self.wall_now_ms(),
            error,
        );
        let row = tracked.row.clone();
        self.needs.insert(tracked);
        self.persist_need_error(&row, error).await;
    }

    async fn persist_need_error(&mut self, row: &NeedRow, error: &str) {
        let now_ms = self.wall_now_ms();
        if let Ok(mut tx) = self.store.begin_folder_tx(self.folder_id()).await
            && tx.put_need(&needs::into_write(row)).await.is_ok()
            && tx.put_item_error(&row.path, error, now_ms).await.is_ok()
        {
            let _ = tx.commit().await;
        }
        self.item_errors.insert(row.path.clone(), error.to_string());
        self.publish_status();
    }
}

enum DirOutcome {
    Cleared,
    Handled,
}
