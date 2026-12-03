use crate::folder::commit::{
    CommitOutcome, DeleteOutcome, Displaced, check_ancestors, commit_delete, commit_file,
    ensure_parents, materialize_copy, materialize_symlink_copy, stage_symlink, symlink_copy_hash,
};
use crate::folder::needs::{self, NeedMap, TrackedNeed};
use crate::folder::sys::{StatInfo, lstat};
use crate::model::{
    Cmp, FileInfo, Kind, PeerReject, Records, ReplicaId, ReplicaRecord, Version, merge_equal,
};
use crate::store::{FileWrite, StoreError};
use crate::util::hash::{ContentHash, FileSignature};
use crate::util::paths::RelativePath;
use std::collections::HashMap;

use super::actor::FolderActor;
use super::author::Recheck;
use super::ignore::ChainCache;
use super::needs::{STATE_BLOCKED, STATE_COPY, STATE_FAILED, STATE_IGNORED, STATE_PULL};

#[derive(Debug, Clone)]
pub struct IndexRow {
    pub file: FileInfo,
    pub local_sig: Option<FileSignature>,
    pub ignored: bool,
}

impl IndexRow {
    pub fn from_parts(file: FileInfo, local_sig: Option<FileSignature>, ignored: bool) -> Self {
        Self {
            file,
            local_sig,
            ignored,
        }
    }

    pub fn as_write(&self) -> FileWrite {
        FileWrite {
            file: self.file.clone(),
            local_sig: self.local_sig,
            ignored: Some(self.ignored),
        }
    }

    pub fn sig_matches(&self, stat: &StatInfo) -> bool {
        match self.local_sig {
            Some(sig) => {
                sig.dev == stat.dev
                    && sig.ino == stat.ino
                    && sig.size == stat.size
                    && sig.mtime_ns == stat.mtime_ns
                    && sig.ctime_ns == stat.ctime_ns
            }
            None => false,
        }
    }
}

pub(crate) struct BatchState {
    pub rows: HashMap<RelativePath, Option<IndexRow>>,
    pub records: HashMap<ReplicaId, Option<ReplicaRecord>>,
    pub key_ok: HashMap<crate::model::DeviceId, bool>,
    pub ignore_cache: ChainCache,
    pub row_writes: Vec<IndexRow>,
    pub row_drops: Vec<RelativePath>,
    pub need_writes: Vec<needs::NeedRow>,
    pub need_deletes: Vec<RelativePath>,
    pub item_errors: Vec<(RelativePath, String)>,
    pub item_error_clears: Vec<RelativePath>,
    pub touched_replicas: Vec<ReplicaId>,
    pub violations: usize,
}

impl BatchState {
    pub(crate) fn new() -> Self {
        Self {
            rows: HashMap::new(),
            records: HashMap::new(),
            key_ok: HashMap::new(),
            ignore_cache: ChainCache::new(),
            row_writes: Vec::new(),
            row_drops: Vec::new(),
            need_writes: Vec::new(),
            need_deletes: Vec::new(),
            item_errors: Vec::new(),
            item_error_clears: Vec::new(),
            touched_replicas: Vec::new(),
            violations: 0,
        }
    }

    pub(crate) fn cached_row(&self, path: &RelativePath) -> Option<Option<&IndexRow>> {
        self.rows.get(path).map(|slot| slot.as_ref())
    }

    pub(crate) fn cache_row(&mut self, path: RelativePath, row: Option<IndexRow>) {
        self.rows.insert(path, row);
    }

    pub(crate) fn write_row(&mut self, row: IndexRow) {
        self.need_deletes.push(row.file.path.clone());
        self.rows.insert(row.file.path.clone(), Some(row.clone()));
        self.row_writes.push(row);
    }

    pub(crate) fn put_need(&mut self, row: needs::NeedRow) {
        self.need_writes.push(row);
    }
}

pub(crate) enum Compared {
    Dominated,
    EqualWrite {
        merged: FileInfo,
    },
    EqualNothing,
    Dominates {
        merged: FileInfo,
        local_now: Option<IndexRow>,
        sig: Option<FileSignature>,
    },
    Concurrent {
        local_now: Option<IndexRow>,
        sig: Option<FileSignature>,
    },
    HoldoffNeed,
    Failed(String),
}

pub(crate) enum ApplyError {
    Reject(String),
    Fail(String),
}

impl FolderActor {
    pub(crate) async fn apply_batch(
        &mut self,
        peer: crate::model::DeviceId,
        batch: crate::net::messages::IndexBatch,
    ) -> usize {
        if self.state.paused() || !self.remote_guard().await {
            tracing::debug!("folder paused; dropping a batch from {peer}");
            return 0;
        }
        let mut bs = BatchState::new();
        let mut batch = batch;
        for row in std::mem::take(&mut batch.files) {
            if let Err(error) = self.apply_one(row, &mut bs).await {
                tracing::warn!("apply dropped a row: {error}");
            }
        }
        let violations = bs.violations;
        if let Err(error) = self.commit_batch(Some((peer, &batch)), &mut bs).await {
            tracing::warn!("batch transaction failed; disk state wins on the next scan: {error}");
            return violations;
        }
        self.apply_pending_needs(&mut bs);
        self.release_unblocked().await;
        self.publish_max_seq();
        violations
    }

    pub(crate) async fn commit_batch(
        &mut self,
        progress: Option<(crate::model::DeviceId, &crate::net::messages::IndexBatch)>,
        bs: &mut BatchState,
    ) -> Result<(), StoreError> {
        let seqs = self.alloc_seqs(bs.row_writes.len());
        let writes: Vec<FileWrite> = bs.row_writes.iter().map(IndexRow::as_write).collect();
        let now_ms = self.wall_now_ms();
        let mut tx = self.store.begin_folder_tx(self.folder_id()).await?;
        tx.put_files(&writes, &seqs, now_ms).await?;
        if !bs.row_drops.is_empty() {
            tx.drop_rows(&bs.row_drops).await?;
        }
        for path in &bs.need_deletes {
            tx.delete_need(path).await?;
        }
        for need in &bs.need_writes {
            tx.put_need(&needs::into_write(need)).await?;
        }
        for (path, error) in &bs.item_errors {
            tx.put_item_error(path, error, now_ms).await?;
        }
        for path in &bs.item_error_clears {
            tx.delete_item_error(path).await?;
        }
        if let Some((peer, batch)) = progress
            && batch.epoch == self.ctx.status().epoch
        {
            tx.set_progress(&peer, batch.index_id, batch.last_seq)
                .await?;
        }
        tx.commit().await?;
        if !bs.touched_replicas.is_empty() {
            let _ = self
                .store
                .touch_replicas(&bs.touched_replicas, now_ms)
                .await;
        }
        if let Some(max) = seqs.iter().max() {
            self.max_seq = self.max_seq.max(*max);
            self.try_generation_bump().await;
        }
        Ok(())
    }

    pub(crate) fn apply_pending_needs(&mut self, bs: &mut BatchState) {
        for path in std::mem::take(&mut bs.need_deletes) {
            self.needs.remove(&path);
        }
        let wall_now = self.wall_now_ms();
        for row in std::mem::take(&mut bs.need_writes) {
            let mut tracked = TrackedNeed::from_row(row).armed(wall_now);
            if let Some(existing) = self.needs.get(&tracked.row.path) {
                tracked.row.attempts = tracked.row.attempts.max(existing.row.attempts);
            }
            self.needs.insert(tracked.row.path.clone(), tracked);
        }
        for (path, error) in std::mem::take(&mut bs.item_errors) {
            self.item_errors.insert(path, error);
        }
        for path in std::mem::take(&mut bs.item_error_clears) {
            self.item_errors.remove(&path);
        }
    }

    pub(crate) async fn apply_one(
        &mut self,
        row: FileInfo,
        bs: &mut BatchState,
    ) -> Result<(), String> {
        let target = row.clone();
        match self.apply_checked(row, bs).await {
            Ok(()) => Ok(()),
            Err(ApplyError::Reject(message)) => Err(message),
            Err(ApplyError::Fail(message)) => {
                self.record_failed_need(target, &message, bs);
                Ok(())
            }
        }
    }

    async fn apply_checked(
        &mut self,
        row: FileInfo,
        bs: &mut BatchState,
    ) -> Result<(), ApplyError> {
        if super::is_permanently_excluded(&row.path) {
            bs.violations += 1;
            return Err(ApplyError::Reject(format!("excluded path {}", row.path)));
        }
        if row.kind == Kind::File && !row.deleted && row.hash.is_none() {
            bs.violations += 1;
            return Err(ApplyError::Reject(format!(
                "live file {} without a hash",
                row.path
            )));
        }
        if let Err(reject) = self.check_peer(&row, bs).await {
            if let PeerReject::MissingRecord(replica) | PeerReject::UntrustedKey(replica) = &reject
            {
                let device = self.record_device(*replica).await;
                let _ = self
                    .store
                    .log_h2_rejection(self.folder_id(), *replica, device.as_ref())
                    .await;
            }
            return Err(ApplyError::Reject(format!(
                "row {} rejected: {reject}",
                row.path
            )));
        }
        let local = self.read_row(&row.path, bs).await;
        let ignored = local.as_ref().is_some_and(|local| local.ignored)
            || self
                .ignore_rules
                .decide(
                    &self.ctx.root,
                    &row.path,
                    row.kind == Kind::Dir,
                    &mut bs.ignore_cache,
                )
                .is_ignored();
        if ignored {
            self.record_ignored_need(row, bs);
            return Ok(());
        }
        check_ancestors(&self.ctx.root, &row.path).map_err(ApplyError::Fail)?;
        for (axis, _) in row.version.iter() {
            bs.touched_replicas.push(axis);
        }
        let comparison = self.compare_and_recheck(&row, local, bs).await;
        match comparison {
            Compared::Dominated => Ok(()),
            Compared::EqualNothing => {
                if self.c3_blocked(&row.path, &row.version, bs).await {
                    self.record_blocked_need(row, bs);
                }
                Ok(())
            }
            Compared::EqualWrite { merged } => {
                self.write_merged_or_block(merged, bs).await;
                Ok(())
            }
            Compared::Dominates {
                merged,
                local_now,
                sig,
            } => self
                .apply_dominates(merged, local_now, sig, bs)
                .await
                .map_err(ApplyError::Fail),
            Compared::Concurrent { local_now, sig } => self
                .apply_conflict(row, local_now, sig, bs)
                .await
                .map_err(ApplyError::Fail),
            Compared::HoldoffNeed => Err(ApplyError::Fail("local change pending".to_string())),
            Compared::Failed(message) => Err(ApplyError::Fail(message)),
        }
    }

    async fn compare_and_recheck(
        &mut self,
        row: &FileInfo,
        local: Option<IndexRow>,
        bs: &mut BatchState,
    ) -> Compared {
        let compared = map_compare(local, row.clone());
        let (path, local_now) = match &compared {
            Compared::Dominates { local_now, .. } | Compared::Concurrent { local_now, .. } => {
                (row.path.clone(), local_now.clone())
            }
            _ => return compared,
        };
        match self.recheck_disk(&path, local_now, bs).await {
            Ok(Recheck::Fresh) => compared,
            Ok(Recheck::InSync(sig)) => match compared {
                Compared::Dominates {
                    merged, local_now, ..
                } => Compared::Dominates {
                    merged,
                    local_now,
                    sig,
                },
                Compared::Concurrent { local_now, .. } => Compared::Concurrent { local_now, sig },
                other => other,
            },
            Ok(Recheck::Authored(authored)) => {
                let sig = authored.local_sig;
                match map_compare(Some(*authored), row.clone()) {
                    Compared::Dominates {
                        merged, local_now, ..
                    } => Compared::Dominates {
                        merged,
                        local_now,
                        sig,
                    },
                    Compared::Concurrent { local_now, .. } => {
                        Compared::Concurrent { local_now, sig }
                    }
                    other => other,
                }
            }
            Ok(Recheck::Holdoff) => Compared::HoldoffNeed,
            Err(message) => Compared::Failed(message),
        }
    }

    pub(crate) async fn write_merged_or_block(&mut self, merged: FileInfo, bs: &mut BatchState) {
        if self.c3_blocked(&merged.path, &merged.version, bs).await {
            self.record_blocked_need(merged, bs);
            return;
        }
        let existing = self.read_row(&merged.path, bs).await;
        let row = IndexRow::from_parts(merged.clone(), existing.and_then(|r| r.local_sig), false);
        bs.write_row(row);
        bs.item_error_clears.push(merged.path.clone());
    }

    async fn apply_dominates(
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
            let _ = (local_now, sig, bs);
            self.record_failed_need(merged, "symlinks unsupported on this platform", bs);
            return Ok(());
        }
        #[cfg(unix)]
        {
            if let Err(error) = check_ancestors(&self.ctx.root, &merged.path) {
                self.record_failed_need(merged.clone(), &error, bs);
                return Ok(());
            }
            let _ = self.ensure_parents_blocking(&merged.path).await;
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
                    self.settle_commit(merged, &outcome, &staged, &base_version, bs)
                        .await;
                    Ok(())
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&staged);
                    self.record_failed_need(merged, &format!("symlink commit failed: {e}"), bs);
                    Ok(())
                }
            }
        }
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

    async fn apply_conflict(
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
        let merged_version = local.file.version.pointwise_max(&row.version);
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
            copy_path,
            STATE_COPY,
            target,
            Some(winner_row.path.clone()),
            self.wall_now_ms(),
        );
        bs.put_need(need);
        Ok(())
    }

    pub(crate) fn record_pull_need(&mut self, target: FileInfo, bs: &mut BatchState) {
        let path = target.path.clone();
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

    fn record_blocked_need(&mut self, target: FileInfo, bs: &mut BatchState) {
        let path = target.path.clone();
        let need = needs::new_row(path, STATE_BLOCKED, target, None, self.wall_now_ms());
        bs.put_need(need);
    }

    fn record_ignored_need(&mut self, target: FileInfo, bs: &mut BatchState) {
        let path = target.path.clone();
        let need = needs::new_row(path, STATE_IGNORED, target, None, self.wall_now_ms());
        bs.put_need(need);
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

    pub(crate) async fn commit_file_blocking(
        &self,
        rel: &RelativePath,
        staged: &std::path::Path,
        sig: Option<FileSignature>,
        local_hash: Option<ContentHash>,
        bs: &BatchState,
    ) -> std::io::Result<CommitOutcome> {
        self.race("before_commit");
        let root = self.ctx.root.clone();
        let rel = rel.clone();
        let staged = staged.to_path_buf();
        let needs_map = self.pending_needs(bs);
        super::commit::run_blocking(move || {
            commit_file(&root, &rel, &staged, sig, local_hash, &|hash| {
                needs::needs_wanting_hash(&needs_map, hash)
            })
        })
        .await
    }

    pub(crate) async fn commit_delete_blocking(
        &self,
        rel: &RelativePath,
        sig: Option<FileSignature>,
        hash: Option<ContentHash>,
        bs: &BatchState,
    ) -> std::io::Result<DeleteOutcome> {
        self.race("before_delete");
        let root = self.ctx.root.clone();
        let rel = rel.clone();
        let needs_map = self.pending_needs(bs);
        super::commit::run_blocking(move || {
            commit_delete(&root, &rel, sig, hash, &|hash| {
                needs::needs_wanting_hash(&needs_map, hash)
            })
        })
        .await
    }

    pub(crate) async fn ensure_parents_blocking(&self, rel: &RelativePath) -> Result<(), String> {
        let root = self.ctx.root.clone();
        let rel = rel.clone();
        super::commit::run_blocking(move || {
            ensure_parents(&root, &rel)
                .map(|_| ())
                .map_err(std::io::Error::other)
        })
        .await
        .map_err(|e| e.to_string())
    }

    pub(crate) fn pending_needs(&self, bs: &BatchState) -> NeedMap {
        let mut map = self.needs.clone();
        for path in &bs.need_deletes {
            map.remove(path);
        }
        for row in &bs.need_writes {
            map.insert(row.path.clone(), TrackedNeed::from_row(row.clone()));
        }
        map
    }

    pub(crate) async fn c3_blocked(
        &self,
        path: &RelativePath,
        version: &Version,
        bs: &BatchState,
    ) -> bool {
        let Ok(trunc) = path.conflict_trunc() else {
            return false;
        };
        let pending = self.pending_needs(bs);
        for loser in needs::known_losers(&pending, &trunc) {
            let Some(loser_hash) = loser.hash else {
                continue;
            };
            let at_or_above = loser
                .version
                .iter()
                .all(|(axis, counter)| version.get(axis).unwrap_or(0) >= counter);
            if !at_or_above {
                continue;
            }
            if self.content_row_exists(loser_hash, bs).await {
                continue;
            }
            return true;
        }
        false
    }

    async fn content_row_exists(&self, hash: ContentHash, bs: &BatchState) -> bool {
        for row in bs.rows.values().flatten() {
            if !row.file.deleted && row.file.hash == Some(hash) {
                return true;
            }
        }
        for row in &bs.row_writes {
            if !row.file.deleted && row.file.hash == Some(hash) {
                return true;
            }
        }
        match self
            .store
            .live_files_with_hash(self.folder_id(), &hash, 16)
            .await
        {
            Ok(rows) => rows.iter().any(
                |(path, _, _)| !matches!(bs.cached_row(path), Some(Some(row)) if row.file.deleted),
            ),
            Err(_) => false,
        }
    }

    pub(crate) async fn read_row(
        &self,
        path: &RelativePath,
        bs: &mut BatchState,
    ) -> Option<IndexRow> {
        if let Some(cached) = bs.cached_row(path) {
            return cached.cloned();
        }
        let stored = self
            .store
            .get_file(self.folder_id(), path)
            .await
            .ok()
            .flatten();
        let index_row =
            stored.map(|row| IndexRow::from_parts(row.file, row.local_sig, row.ignored));
        bs.cache_row(path.clone(), index_row.clone());
        index_row
    }

    async fn check_peer(&mut self, row: &FileInfo, bs: &mut BatchState) -> Result<(), PeerReject> {
        let current = self.store.replica().await.unwrap_or(0);
        let issued = self.store.issued_max().await;
        let folder = self.folder_id();
        for (axis, _) in row.version.iter() {
            if let std::collections::hash_map::Entry::Vacant(e) = bs.records.entry(axis) {
                let record = self.store.record(axis).await.ok().flatten();
                e.insert(record);
            }
        }
        let mut records = Records::default();
        for record in bs.records.values().flatten() {
            let _ = records.admit(*record);
        }
        for (axis, _) in row.version.iter() {
            let Some(record) = bs.records.get(&axis).cloned().flatten() else {
                return Err(PeerReject::MissingRecord(axis));
            };
            let key = record.device;
            if let std::collections::hash_map::Entry::Vacant(e) = bs.key_ok.entry(key) {
                let accepted = self.trust.key_accepted(folder, &key).await;
                e.insert(accepted);
            }
            if !bs.key_ok[&key] {
                return Err(PeerReject::UntrustedKey(axis));
            }
        }
        row.check_peer(current, issued, &records, |_key| true)
    }

    async fn record_device(&self, replica: ReplicaId) -> Option<crate::model::DeviceId> {
        self.store
            .record(replica)
            .await
            .ok()
            .flatten()
            .map(|record| record.device)
    }

    pub(crate) fn alloc_seqs(&mut self, count: usize) -> Vec<u64> {
        let start = self.next_seq;
        self.next_seq += count as u64;
        (start..self.next_seq).collect()
    }

    pub(crate) async fn has_live_children(&self, dir: &RelativePath, bs: &mut BatchState) -> bool {
        let mut paths: Vec<&RelativePath> = bs.rows.keys().collect();
        for row in &bs.row_writes {
            paths.push(&row.file.path);
        }
        for path in paths {
            if path.as_str() != dir.as_str()
                && path.starts_with_dir(dir)
                && let Some(Some(row)) = bs.rows.get(path)
                && !row.file.deleted
            {
                return true;
            }
        }
        self.store
            .has_live_child(self.folder_id(), dir)
            .await
            .unwrap_or(false)
    }

    pub(crate) fn write_row_now(
        &mut self,
        merged: FileInfo,
        sig: Option<FileSignature>,
        bs: &mut BatchState,
    ) {
        bs.write_row(IndexRow::from_parts(merged.clone(), sig, false));
        bs.item_error_clears.push(merged.path.clone());
    }

    pub(crate) async fn settle_commit(
        &mut self,
        merged: FileInfo,
        outcome: &CommitOutcome,
        staged: &std::path::Path,
        base: &Version,
        bs: &mut BatchState,
    ) {
        if let Displaced::Changed(_) = &outcome.displaced {
            let displaced = super::commit::displaced_path(staged);
            self.keep_displaced(&displaced, &merged.path, base, bs)
                .await;
        }
        let sig = match outcome.final_stat {
            Some(stat) => {
                let staged = &outcome.staged_stat;
                (stat.ino == staged.ino
                    && stat.size == staged.size
                    && stat.mtime_ns == staged.mtime_ns)
                    .then_some(stat.sig())
            }
            None => None,
        };
        bs.write_row(IndexRow::from_parts(merged.clone(), sig, false));
        bs.item_error_clears.push(merged.path.clone());
    }
}

fn copy_hash_of(file: &FileInfo) -> Option<ContentHash> {
    match file.kind {
        Kind::File => file.hash,
        Kind::Symlink => file.symlink_target.as_deref().map(symlink_copy_hash),
        Kind::Dir => None,
    }
}

pub(crate) fn map_compare(local: Option<IndexRow>, row: FileInfo) -> Compared {
    let raw = match &local {
        None => Cmp::Dominates,
        Some(local) => row.compare(&local.file),
    };
    match raw {
        Cmp::Equal => match merge_equal(&local.expect("equal requires a local row").file, &row) {
            Some(merged) => Compared::EqualWrite { merged },
            None => Compared::EqualNothing,
        },
        Cmp::Dominated => Compared::Dominated,
        Cmp::Dominates => Compared::Dominates {
            merged: match &local {
                Some(local) => crate::model::accept_dominates(&local.file, &row),
                None => row,
            },
            local_now: local,
            sig: None,
        },
        Cmp::Concurrent => Compared::Concurrent {
            local_now: local,
            sig: None,
        },
    }
}
