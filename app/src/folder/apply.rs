use crate::folder::commit::{
    CommitOutcome, DeleteOutcome, Displaced, check_ancestors, commit_delete, commit_file,
    ensure_parents, materialize_copy, stage_symlink,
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

    pub fn sig_matches(&self, stat: &StatInfo) -> bool {
        match self.local_sig {
            Some(sig) => {
                sig.dev == stat.dev
                    && sig.ino == stat.ino
                    && sig.size == stat.size
                    && sig.mtime_ns == stat.mtime_ns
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
    pub row_writes: Vec<(IndexRow, u64)>,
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

    pub(crate) fn write_row(&mut self, row: IndexRow, seq: u64) {
        self.rows.insert(row.file.path.clone(), Some(row.clone()));
        self.row_writes.push((row, seq));
    }

    pub(crate) fn put_need(&mut self, row: needs::NeedRow) {
        self.need_writes.push(row);
    }
}

enum Compared {
    Dominated,
    EqualWrite {
        merged: FileInfo,
    },
    EqualNothing,
    Dominates {
        merged: FileInfo,
        local_now: Option<IndexRow>,
    },
    Concurrent {
        local_now: Option<IndexRow>,
    },
    HoldoffNeed,
}

impl FolderActor {
    pub(crate) async fn apply_batch(
        &mut self,
        peer: crate::model::DeviceId,
        batch: crate::net::messages::IndexBatch,
    ) {
        if self.state.paused() {
            tracing::debug!("folder paused; dropping a batch from {peer}");
            return;
        }
        let mut bs = BatchState::new();
        let mut batch = batch;
        for row in std::mem::take(&mut batch.files) {
            if let Err(error) = self.apply_one(row, &mut bs).await {
                tracing::warn!("apply dropped a row: {error}");
            }
        }
        if let Err(error) = self.commit_batch(Some((peer, &batch)), &mut bs).await {
            tracing::warn!("batch transaction failed; disk state wins on the next scan: {error}");
            return;
        }
        self.apply_pending_needs(&mut bs);
        self.release_unblocked().await;
        self.publish_max_seq();
    }

    pub(crate) async fn commit_batch(
        &mut self,
        progress: Option<(crate::model::DeviceId, &crate::net::messages::IndexBatch)>,
        bs: &mut BatchState,
    ) -> Result<(), StoreError> {
        let mut seqs = Vec::with_capacity(bs.row_writes.len());
        for _ in 0..bs.row_writes.len() {
            seqs.push(self.alloc_seq());
        }
        let writes: Vec<FileWrite> = bs
            .row_writes
            .iter()
            .map(|(row, _)| FileWrite {
                file: row.file.clone(),
                local_sig: row.local_sig,
                ignored: Some(row.ignored),
            })
            .collect();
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
        if super::is_permanently_excluded(&row.path) {
            bs.violations += 1;
            return Err(format!("excluded path {}", row.path));
        }
        if row.kind == Kind::File && !row.deleted && row.hash.is_none() {
            bs.violations += 1;
            return Err(format!("live file {} without a hash", row.path));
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
            return Err(format!("row {} rejected: {reject}", row.path));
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
        for (axis, _) in row.version.iter() {
            bs.touched_replicas.push(axis);
        }
        let comparison = self.compare_and_recheck(&row, local, bs).await?;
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
            Compared::Dominates { merged, local_now } => {
                self.apply_dominates(merged, local_now, bs).await
            }
            Compared::Concurrent { local_now } => self.apply_conflict(row, local_now, bs).await,
            Compared::HoldoffNeed => {
                self.record_failed_need(row, "local change pending", bs);
                Ok(())
            }
        }
    }

    async fn compare_and_recheck(
        &mut self,
        row: &FileInfo,
        local: Option<IndexRow>,
        bs: &mut BatchState,
    ) -> Result<Compared, String> {
        match map_compare(local.clone(), row.clone()) {
            Compared::Dominated => Ok(Compared::Dominated),
            Compared::Dominates { merged, local_now } => {
                match self.recheck_disk(&row.path, local_now.clone(), bs).await? {
                    Recheck::Fresh | Recheck::InSync => {
                        Ok(Compared::Dominates { merged, local_now })
                    }
                    Recheck::Authored(authored) => Ok(map_compare(Some(*authored), row.clone())),
                    Recheck::Holdoff => Ok(Compared::HoldoffNeed),
                }
            }
            Compared::Concurrent { local_now } => {
                match self.recheck_disk(&row.path, local_now.clone(), bs).await? {
                    Recheck::Fresh | Recheck::InSync => Ok(Compared::Concurrent { local_now }),
                    Recheck::Authored(authored) => Ok(map_compare(Some(*authored), row.clone())),
                    Recheck::Holdoff => Ok(Compared::HoldoffNeed),
                }
            }
            other => Ok(other),
        }
    }

    pub(crate) async fn write_merged_or_block(&mut self, merged: FileInfo, bs: &mut BatchState) {
        if self.c3_blocked(&merged.path, &merged.version, bs).await {
            self.record_blocked_need(merged, bs);
            return;
        }
        let existing = self.read_row(&merged.path, bs).await;
        let seq = self.alloc_seq();
        let row = IndexRow::from_parts(merged.clone(), existing.and_then(|r| r.local_sig), false);
        bs.write_row(row, seq);
        bs.item_error_clears.push(merged.path.clone());
    }

    async fn apply_dominates(
        &mut self,
        merged: FileInfo,
        local_now: Option<IndexRow>,
        bs: &mut BatchState,
    ) -> Result<(), String> {
        if self.c3_blocked(&merged.path, &merged.version, bs).await {
            self.record_blocked_need(merged, bs);
            return Ok(());
        }
        if merged.deleted {
            return self.apply_remote_tombstone(merged, local_now, bs).await;
        }
        match merged.kind {
            Kind::Dir => self.apply_remote_dir(merged, local_now, bs).await,
            Kind::Symlink => self.apply_remote_symlink(merged, local_now, bs).await,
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
        bs: &mut BatchState,
    ) -> Result<(), String> {
        let park_hash = local_now
            .as_ref()
            .filter(|local| !local.file.deleted)
            .and_then(|local| local.file.hash);
        if local_now
            .as_ref()
            .is_some_and(|local| local.file.kind == Kind::Dir && !local.file.deleted)
        {
            return self.apply_remote_dir_tombstone(merged, bs).await;
        }
        let wants = |hash: &ContentHash| needs::needs_wanting_hash(&self.pending_needs(bs), hash);
        match commit_delete(&self.ctx.root, &merged.path, park_hash, &wants) {
            Ok(DeleteOutcome::Mismatch(_)) => {
                let stat = lstat(&self.ctx.abs(&merged.path)).ok();
                let authored = self
                    .authored_row_for_disk(&merged.path, stat, bs)
                    .await
                    .map_err(|e| e.to_message())?;
                match authored.file.compare(&merged) {
                    Cmp::Dominates | Cmp::Equal => {
                        self.write_row_now(authored.file, authored.local_sig, bs);
                        Ok(())
                    }
                    Cmp::Dominated => {
                        self.write_row_now(merged, None, bs);
                        Ok(())
                    }
                    Cmp::Concurrent => self.apply_conflict(merged, Some(authored), bs).await,
                }
            }
            Ok(_) => {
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
                    let seq = self.alloc_seq();
                    bs.write_row(IndexRow::from_parts(authored, sig, false), seq);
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
        bs: &mut BatchState,
    ) -> Result<(), String> {
        if let Err(error) = check_ancestors(&self.ctx.root, &merged.path) {
            self.record_failed_need(merged.clone(), &error, bs);
            return Ok(());
        }
        if let Err(error) = ensure_parents(&self.ctx.root, &merged.path) {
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
            Some(_) => {
                let _ = local_now;
                self.replace_file_with_dir(merged, bs).await
            }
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
        bs: &mut BatchState,
    ) -> Result<(), String> {
        let local = self.read_row(&merged.path, bs).await;
        if let Some(local) = local
            && !local.file.deleted
        {
            let wants =
                |hash: &ContentHash| needs::needs_wanting_hash(&self.pending_needs(bs), hash);
            let _ = commit_delete(&self.ctx.root, &merged.path, local.file.hash, &wants);
        } else {
            let _ = std::fs::remove_file(self.ctx.abs(&merged.path));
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
        bs: &mut BatchState,
    ) -> Result<(), String> {
        #[cfg(not(unix))]
        {
            let _ = (local_now, bs);
            self.record_failed_need(merged, "symlinks unsupported on this platform", bs);
            return Ok(());
        }
        #[cfg(unix)]
        {
            if let Err(error) = check_ancestors(&self.ctx.root, &merged.path) {
                self.record_failed_need(merged.clone(), &error, bs);
                return Ok(());
            }
            let _ = ensure_parents(&self.ctx.root, &merged.path);
            let Some(target) = merged.symlink_target.clone() else {
                self.record_failed_need(merged, "symlink row without a target", bs);
                return Ok(());
            };
            let expected_sig = local_now
                .as_ref()
                .filter(|local| !local.file.deleted)
                .and_then(|local| local.local_sig);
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
            let wants = |_hash: &ContentHash| false;
            match commit_file(
                &self.ctx.root,
                &merged.path,
                &staged,
                expected_sig,
                None,
                &wants,
            ) {
                Ok(outcome) => {
                    self.write_row_after_commit(merged, &outcome, bs);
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
        let copy_loser = if !loser.deleted && loser.hash.is_some() && !only_exec_differs {
            Some(loser.clone())
        } else {
            None
        };
        let winner_row = {
            let mut row = winner;
            row.version = merged_version;
            row
        };
        if winner_row.kind == Kind::Dir {
            if let Some(copy_loser) = &copy_loser {
                if winner_is_local {
                    self.record_copy_need(copy_loser, &winner_row, bs);
                    return Ok(());
                }
                self.materialize_copy_row(copy_loser, bs).await?;
            }
            if winner_is_local {
                self.write_merged_or_block(winner_row, bs).await;
            } else {
                self.apply_remote_dir(winner_row, None, bs).await?;
            }
            return Ok(());
        }
        match copy_loser {
            Some(copy_loser) if !winner_is_local => {
                self.materialize_copy_row(&copy_loser, bs).await?;
                self.record_pull_need(winner_row, bs);
                return Ok(());
            }
            Some(copy_loser) => {
                self.record_copy_need(&copy_loser, &winner_row, bs);
                self.write_merged_or_block(winner_row, bs).await;
            }
            None if winner_is_local => {
                self.write_merged_or_block(winner_row, bs).await;
                return Ok(());
            }
            None => {
                self.record_pull_need(winner_row, bs);
                return Ok(());
            }
        }
        Ok(())
    }

    async fn materialize_copy_row(
        &mut self,
        loser: &FileInfo,
        bs: &mut BatchState,
    ) -> Result<(), String> {
        if !self.can_author().await {
            self.record_copy_need(loser, loser, bs);
            return Ok(());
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
            return Ok(());
        };
        let mut copy_row = loser.clone();
        copy_row.path = copy_path.clone();
        let copy_sig = lstat(self.ctx.abs(&copy_path).as_path())
            .ok()
            .map(|s| s.sig());
        let seq = self.alloc_seq();
        bs.write_row(IndexRow::from_parts(copy_row, copy_sig, false), seq);
        Ok(())
    }

    pub(crate) fn record_copy_need(
        &mut self,
        loser: &FileInfo,
        winner_row: &FileInfo,
        bs: &mut BatchState,
    ) {
        let Some(hash) = loser.hash else {
            return;
        };
        let copy_path =
            match loser
                .path
                .conflict_file_name(loser.mtime_ns, &loser.modified_by, &hash, None)
            {
                Ok(path) => path,
                Err(_) => return,
            };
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
        for (row, _) in &bs.row_writes {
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

    pub(crate) fn alloc_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        seq
    }

    pub(crate) async fn has_live_children(&self, dir: &RelativePath, bs: &mut BatchState) -> bool {
        let mut paths: Vec<&RelativePath> = bs.rows.keys().collect();
        for (row, _) in &bs.row_writes {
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
        let seq = self.alloc_seq();
        bs.write_row(IndexRow::from_parts(merged.clone(), sig, false), seq);
        bs.item_error_clears.push(merged.path.clone());
    }

    pub(crate) fn write_row_after_commit(
        &mut self,
        merged: FileInfo,
        outcome: &CommitOutcome,
        bs: &mut BatchState,
    ) {
        if let Displaced::Changed(stat) = &outcome.displaced {
            tracing::warn!(
                "target {} changed during commit; the displaced file (ino {}) is kept in tmp",
                merged.path,
                stat.ino
            );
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
        let seq = self.alloc_seq();
        bs.write_row(IndexRow::from_parts(merged.clone(), sig, false), seq);
        bs.item_error_clears.push(merged.path.clone());
    }
}

fn map_compare(local: Option<IndexRow>, row: FileInfo) -> Compared {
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
        },
        Cmp::Concurrent => Compared::Concurrent { local_now: local },
    }
}
