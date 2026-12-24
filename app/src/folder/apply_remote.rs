use super::actor::FolderActor;
use super::apply::{BatchState, IndexRow, copy_hash_of};
use super::ignore::GITNAME;
use super::needs::{
    STATE_BLOCKED, STATE_COPY, STATE_FAILED, STATE_HELD, STATE_IGNORED, STATE_PULL,
};
#[cfg(unix)]
use crate::folder::commit::stage_symlink;
use crate::folder::commit::{
    DeleteOutcome, check_ancestors, materialize_copy, materialize_symlink_copy,
};
use crate::folder::needs::{self, TrackedNeed};
use crate::folder::sys::lstat;
use crate::model::{FileInfo, Kind};
use crate::store::StoreError;
use crate::util::hash::FileSignature;
use crate::util::paths::RelativePath;

const MAX_KEPT_RULES: u64 = 1024 * 1024;

impl FolderActor {
    pub(super) async fn apply_dominates(
        &mut self,
        merged: FileInfo,
        local_now: Option<IndexRow>,
        sig: Option<FileSignature>,
        bs: &mut BatchState,
    ) -> Result<(), String> {
        if self.c3_blocked(&merged.path, &merged.version, bs).await {
            self.record_blocked_need(merged, bs);
            return Ok(());
        }
        if merged.deleted {
            return self
                .apply_remote_tombstone(merged, local_now, sig, bs)
                .await;
        }
        match merged.kind {
            Kind::Dir => self.apply_remote_dir(merged, local_now, sig, bs).await,
            Kind::Symlink => self.apply_remote_symlink(merged, local_now, sig, bs).await,
            Kind::File => {
                let same_content = local_now.as_ref().is_some_and(|local| {
                    local.file.kind == Kind::File
                        && !local.file.deleted
                        && local.file.hash == merged.hash
                });
                if same_content {
                    self.apply_metadata_only(merged, local_now, bs).await
                } else {
                    self.record_pull_need(merged, bs);
                    Ok(())
                }
            }
        }
    }

    async fn apply_remote_tombstone(
        &mut self,
        merged: FileInfo,
        local_now: Option<IndexRow>,
        sig: Option<FileSignature>,
        bs: &mut BatchState,
    ) -> Result<(), String> {
        let park_hash = local_now
            .as_ref()
            .filter(|local| !local.file.deleted)
            .and_then(|local| local.file.hash);
        let base = local_now
            .as_ref()
            .map(|local| local.file.version.clone())
            .unwrap_or_default();
        if local_now
            .as_ref()
            .is_some_and(|local| local.file.kind == Kind::Dir && !local.file.deleted)
        {
            return self.apply_remote_dir_tombstone(merged, bs).await;
        }
        if let Err(error) = self.keep_ignore_rules(&merged.path).await {
            self.record_failed_need(merged, &format!("delete failed: {error}"), bs);
            return Ok(());
        }
        match self
            .commit_delete_blocking(&merged.path, sig, park_hash, bs)
            .await
        {
            Ok(outcome) => {
                if let DeleteOutcome::Changed(held) = outcome {
                    self.keep_displaced(&held, &merged.path, &base, bs).await;
                }
                self.write_row_now(merged, None, bs);
                Ok(())
            }
            Err(e) => {
                self.record_failed_need(merged, &format!("delete failed: {e}"), bs);
                Ok(())
            }
        }
    }

    async fn keep_ignore_rules(&self, path: &RelativePath) -> Result<(), StoreError> {
        if path.as_str().rsplit('/').next() != Some(GITNAME) {
            return Ok(());
        }
        let abs = self.ctx.abs(path);
        if !lstat(&abs).is_ok_and(|stat| stat.is_regular() && stat.size <= MAX_KEPT_RULES) {
            return Ok(());
        }
        let Ok(rules) = std::fs::read(&abs) else {
            return Ok(());
        };
        self.store
            .keep_ignore_rules(
                self.folder_id(),
                path.as_str(),
                &String::from_utf8_lossy(&rules),
                self.wall_now_ms(),
            )
            .await
    }

    async fn apply_remote_dir_tombstone(
        &mut self,
        merged: FileInfo,
        bs: &mut BatchState,
    ) -> Result<(), String> {
        let abs = self.ctx.abs(&merged.path);
        match std::fs::remove_dir(&abs) {
            Ok(()) => {
                self.write_row_now(merged, None, bs);
                Ok(())
            }
            Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => {
                if self.has_live_children(&merged.path, bs).await {
                    let authored = self.author_change_of(Kind::Dir, &merged.path, bs).await?;
                    let sig = lstat(&abs).ok().map(|s| s.sig());
                    bs.write_row(IndexRow::from_parts(authored, sig, false));
                    Ok(())
                } else {
                    self.write_row_now(merged, None, bs);
                    Ok(())
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.write_row_now(merged, None, bs);
                Ok(())
            }
            Err(e) => {
                self.record_failed_need(merged, &format!("directory delete failed: {e}"), bs);
                Ok(())
            }
        }
    }

    async fn apply_remote_dir(
        &mut self,
        merged: FileInfo,
        local_now: Option<IndexRow>,
        sig: Option<FileSignature>,
        bs: &mut BatchState,
    ) -> Result<(), String> {
        if let Err(error) = check_ancestors(&self.ctx.root, &merged.path) {
            self.record_failed_need(merged.clone(), &error, bs);
            return Ok(());
        }
        if let Err(error) = self.ensure_parents_blocking(&merged.path).await {
            self.record_failed_need(merged.clone(), &error, bs);
            return Ok(());
        }
        self.author_parent_rows(&merged.path, bs).await?;
        let abs = self.ctx.abs(&merged.path);
        let stat = lstat(&abs).ok();
        match stat {
            Some(stat) if stat.is_dir() => {
                self.write_row_now(merged, Some(stat.sig()), bs);
                Ok(())
            }
            Some(_) => self.replace_file_with_dir(merged, local_now, sig, bs).await,
            None => match super::commit::create_dir(&self.ctx.root, &merged.path) {
                Ok(()) => {
                    let sig = lstat(&abs).ok().map(|s| s.sig());
                    self.write_row_now(merged, sig, bs);
                    Ok(())
                }
                Err(e) => {
                    self.record_failed_need(merged, &format!("directory create failed: {e}"), bs);
                    Ok(())
                }
            },
        }
    }

    async fn replace_file_with_dir(
        &mut self,
        merged: FileInfo,
        local_now: Option<IndexRow>,
        sig: Option<FileSignature>,
        bs: &mut BatchState,
    ) -> Result<(), String> {
        let live = local_now.filter(|local| !local.file.deleted);
        let base = live
            .as_ref()
            .map(|local| local.file.version.clone())
            .unwrap_or_default();
        let hash = live.as_ref().and_then(|local| local.file.hash);
        match self
            .commit_delete_blocking(&merged.path, sig, hash, bs)
            .await
        {
            Ok(DeleteOutcome::Changed(held)) => {
                self.keep_displaced(&held, &merged.path, &base, bs).await;
            }
            Ok(_) => {}
            Err(e) => {
                self.record_failed_need(merged, &format!("file removal failed: {e}"), bs);
                return Ok(());
            }
        }
        match super::commit::create_dir(&self.ctx.root, &merged.path) {
            Ok(()) => {
                let sig = lstat(self.ctx.abs(&merged.path).as_path())
                    .ok()
                    .map(|s| s.sig());
                self.write_row_now(merged, sig, bs);
                Ok(())
            }
            Err(e) => {
                self.record_failed_need(merged, &format!("directory create failed: {e}"), bs);
                Ok(())
            }
        }
    }

    async fn apply_remote_symlink(
        &mut self,
        merged: FileInfo,
        local_now: Option<IndexRow>,
        sig: Option<FileSignature>,
        bs: &mut BatchState,
    ) -> Result<(), String> {
        #[cfg(not(unix))]
        {
            let _ = (local_now, sig);
            self.record_failed_need(merged, "symlinks unsupported on this platform", bs);
            Ok(())
        }
        #[cfg(unix)]
        {
            if let Err(error) = check_ancestors(&self.ctx.root, &merged.path) {
                self.record_failed_need(merged.clone(), &error, bs);
                return Ok(());
            }
            let _ = self.ensure_parents_blocking(&merged.path).await;
            let abs = self.ctx.abs(&merged.path);
            let mut sig = sig;
            if lstat(&abs).is_ok_and(|stat| stat.is_dir()) {
                match std::fs::remove_dir(&abs) {
                    Ok(()) => sig = None,
                    Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => {
                        return self.keep_directory_over(merged, bs).await;
                    }
                    Err(e) => {
                        let message = format!("directory replace failed: {e}");
                        self.record_failed_need(merged, &message, bs);
                        return Ok(());
                    }
                }
            }
            let Some(target) = merged.symlink_target.clone() else {
                self.record_failed_need(merged, "symlink row without a target", bs);
                return Ok(());
            };
            let base_version = local_now
                .as_ref()
                .map(|local| local.file.version.clone())
                .unwrap_or_default();
            let staged = match stage_symlink(
                &self.ctx.tmp_dir(),
                &super::commit::path_key(&merged.path),
                &target,
            ) {
                Ok(staged) => staged,
                Err(e) => {
                    self.record_failed_need(merged, &format!("symlink staging failed: {e}"), bs);
                    return Ok(());
                }
            };
            match self
                .commit_file_blocking(&merged.path, &staged, sig, None, bs)
                .await
            {
                Ok(outcome) => {
                    self.settle_commit(merged, &outcome, &base_version, bs)
                        .await;
                    Ok(())
                }
                Err(e) => {
                    if !super::commit::is_displaced_kept(&e) {
                        let _ = std::fs::remove_file(&staged);
                    }
                    self.record_failed_need(merged, &format!("symlink commit failed: {e}"), bs);
                    Ok(())
                }
            }
        }
    }

    #[cfg(unix)]
    async fn keep_directory_over(
        &mut self,
        merged: FileInfo,
        bs: &mut BatchState,
    ) -> Result<(), String> {
        if !self.has_live_children(&merged.path, bs).await {
            self.record_failed_need(merged, "blocked by ignored content", bs);
            return Ok(());
        }
        let authored = self.author_change_of(Kind::Dir, &merged.path, bs).await?;
        let sig = lstat(&self.ctx.abs(&merged.path)).ok().map(|s| s.sig());
        if !self.materialize_copy_row(&merged, bs).await? {
            return Err("local change pending".to_string());
        }
        bs.write_row(IndexRow::from_parts(authored, sig, false));
        bs.need_deletes.push(merged.path);
        Ok(())
    }

    async fn apply_metadata_only(
        &mut self,
        merged: FileInfo,
        local_now: Option<IndexRow>,
        bs: &mut BatchState,
    ) -> Result<(), String> {
        if let Err(error) = check_ancestors(&self.ctx.root, &merged.path) {
            self.record_failed_need(merged, &error, bs);
            return Ok(());
        }
        let abs = self.ctx.abs(&merged.path);
        match super::sys::set_exec_bit_in_place(&abs, merged.executable) {
            Ok(final_stat) => {
                let keep_sig = local_now
                    .as_ref()
                    .and_then(|local| local.local_sig)
                    .is_some_and(|sig| {
                        sig.ino == final_stat.ino
                            && sig.size == final_stat.size
                            && sig.mtime_ns == final_stat.mtime_ns
                    });
                let sig = keep_sig.then_some(final_stat.sig());
                self.write_row_now(merged, sig, bs);
                Ok(())
            }
            Err(super::sys::ExecError::Io { source, .. }) => {
                self.record_failed_need(merged, &format!("exec bit change failed: {source}"), bs);
                Ok(())
            }
            Err(super::sys::ExecError::Unsupported) => {
                self.record_failed_need(merged, "exec bit change unsupported for this file", bs);
                Ok(())
            }
        }
    }

    pub(super) async fn apply_conflict(
        &mut self,
        row: FileInfo,
        local_now: Option<IndexRow>,
        sig: Option<FileSignature>,
        bs: &mut BatchState,
    ) -> Result<(), String> {
        let Some(local) = local_now else {
            return Ok(());
        };
        let (winner_ref, loser_ref) = crate::model::winner(&local.file, &row);
        let winner_is_local = winner_ref == &local.file;
        let winner = winner_ref.clone();
        let loser = loser_ref.clone();
        let merged_version = local
            .file
            .version
            .pointwise_max(&row.version)
            .map_err(|full| full.to_string())?;
        let only_exec_differs = winner.kind == loser.kind
            && winner.hash == loser.hash
            && winner.symlink_target == loser.symlink_target;
        let copy_loser = (!loser.deleted && !only_exec_differs && copy_hash_of(&loser).is_some())
            .then_some(loser);
        let winner_row = {
            let mut row = winner;
            row.version = merged_version;
            row
        };
        if let Some(copy_loser) = &copy_loser {
            if winner_is_local && copy_loser.kind == Kind::File {
                self.record_copy_need(copy_loser, &winner_row, bs)?;
            } else if !self.materialize_copy_row(copy_loser, bs).await? {
                return Err("local change pending".to_string());
            }
        }
        if winner_is_local {
            self.write_merged_or_block(winner_row, bs).await;
            return Ok(());
        }
        self.apply_dominates(winner_row, Some(local), sig, bs).await
    }

    async fn materialize_copy_row(
        &mut self,
        loser: &FileInfo,
        bs: &mut BatchState,
    ) -> Result<bool, String> {
        if !self.can_author().await {
            return Ok(false);
        }
        if loser.kind == Kind::Symlink {
            let copy_path = materialize_symlink_copy(&self.ctx.root, loser)
                .map_err(|_| "copy name exhausted".to_string())?;
            let mut copy_row = loser.clone();
            copy_row.path = copy_path.clone();
            let copy_sig = lstat(&self.ctx.abs(&copy_path)).ok().map(|s| s.sig());
            bs.write_row(IndexRow::from_parts(copy_row, copy_sig, false));
            return Ok(true);
        }
        let disk = self.ctx.abs(&loser.path);
        let source = match lstat(&disk) {
            Ok(stat) if stat.is_regular() => Some(disk.clone()),
            _ => None,
        };
        let copy_path = materialize_copy(self.ctx.root.clone(), loser.clone(), source.clone())
            .await
            .map_err(|_| "copy name exhausted".to_string())?;
        let Some(copy_path) = copy_path else {
            return Ok(true);
        };
        let mut copy_row = loser.clone();
        copy_row.path = copy_path.clone();
        let copy_sig = lstat(self.ctx.abs(&copy_path).as_path())
            .ok()
            .map(|s| s.sig());
        bs.write_row(IndexRow::from_parts(copy_row, copy_sig, false));
        Ok(true)
    }

    pub(crate) fn record_copy_need(
        &mut self,
        loser: &FileInfo,
        winner_row: &FileInfo,
        bs: &mut BatchState,
    ) -> Result<(), String> {
        let hash = loser
            .hash
            .ok_or_else(|| "conflict loser without a hash".to_string())?;
        let copy_path = loser
            .path
            .conflict_file_name(loser.mtime_ns, &loser.modified_by, &hash, None)
            .map_err(|_| "conflict copy name unavailable".to_string())?;
        let mut target = loser.clone();
        target.path = copy_path.clone();
        let need = needs::new_row(
            copy_path.clone(),
            STATE_COPY,
            target,
            Some(winner_row.path.clone()),
            self.wall_now_ms(),
        );
        if let Some(peer) = bs.peer {
            self.sources.insert(copy_path, peer);
        }
        bs.put_need(need);
        Ok(())
    }

    pub(crate) fn record_pull_need(&mut self, target: FileInfo, bs: &mut BatchState) {
        let path = target.path.clone();
        if let Some(peer) = bs.peer {
            self.sources.insert(path.clone(), peer);
        }
        let new_hash = target.hash;
        let row = match self.needs.get(&path) {
            Some(existing) if existing.row.state == STATE_PULL => {
                let mut row = existing.row.clone();
                let hash_changed = existing.row.target.hash != new_hash;
                row.target = target;
                if hash_changed {
                    row.attempts = 0;
                    row.last_error = None;
                }
                row
            }
            _ => needs::new_row(path.clone(), STATE_PULL, target, None, self.wall_now_ms()),
        };
        bs.put_need(row);
    }

    pub(super) fn record_blocked_need(&mut self, target: FileInfo, bs: &mut BatchState) {
        let path = target.path.clone();
        let need = needs::new_row(path, STATE_BLOCKED, target, None, self.wall_now_ms());
        bs.put_need(need);
    }

    pub(super) fn record_ignored_need(&mut self, target: FileInfo, bs: &mut BatchState) {
        let path = target.path.clone();
        let need = needs::new_row(path, STATE_IGNORED, target, None, self.wall_now_ms());
        bs.put_need(need);
    }

    pub(crate) fn hold_for_worktree(&mut self, target: &FileInfo, bs: &mut BatchState) -> bool {
        let wall_now = self.wall_now_ms();
        if let Some(existing) = self.needs.get_mut(&target.path)
            && existing.row.state == STATE_HELD
        {
            if existing.row.next_retry_at <= wall_now {
                return false;
            }
            existing.row.target = target.clone();
            bs.put_need(existing.row.clone());
            return true;
        }
        let mut need = needs::new_row(
            target.path.clone(),
            STATE_HELD,
            target.clone(),
            None,
            wall_now,
        );
        need.next_retry_at = wall_now.saturating_add(self.options.worktree_hold_ms);
        bs.put_need(need);
        true
    }

    pub(crate) fn record_failed_need(
        &mut self,
        target: FileInfo,
        error: &str,
        bs: &mut BatchState,
    ) {
        let path = target.path.clone();
        let mut need = needs::new_row(path, STATE_FAILED, target, None, self.wall_now_ms());
        need.attempts = self
            .needs
            .get(&need.path)
            .filter(|existing| existing.row.state == STATE_FAILED)
            .map(|existing| existing.row.attempts + 1)
            .unwrap_or(1);
        let mut tracked = TrackedNeed::from_row(need);
        tracked.record_failure(
            needs::APPLY_BACKOFF_START_MS,
            needs::APPLY_BACKOFF_MAX_MS,
            tokio::time::Instant::now(),
            self.wall_now_ms(),
            error,
        );
        bs.item_errors
            .push((tracked.row.path.clone(), error.to_string()));
        bs.put_need(tracked.row.clone());
        self.needs.insert(tracked.row.path.clone(), tracked);
    }
}
