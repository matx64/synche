use super::actor::FolderActor;
use super::author::Recheck;
use super::ignore::ChainCache;
use crate::folder::commit::{
    CommitOutcome, DeleteOutcome, Displaced, check_ancestors, check_name, commit_delete,
    commit_file, ensure_parents, symlink_copy_hash,
};
use crate::folder::needs::{self, TrackedNeed};
use crate::folder::sys::StatInfo;
use crate::model::{
    Cmp, FileInfo, Kind, MAX_AXES, PeerReject, Records, ReplicaId, Version, WARN_AXES, merge_equal,
};
use crate::store::{FileWrite, StoreError};
use crate::util::hash::{ContentHash, FileSignature};
use crate::util::paths::RelativePath;
use std::collections::{HashMap, HashSet};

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
    pub records: Records,
    pub unrecorded: HashSet<ReplicaId>,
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
    pub peer: Option<crate::model::DeviceId>,
    pub resync: bool,
    pub reset_progress: bool,
    pub batch_hashes: HashSet<ContentHash>,
}

impl BatchState {
    pub(crate) fn new() -> Self {
        Self {
            rows: HashMap::new(),
            records: Records::default(),
            unrecorded: HashSet::new(),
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
            peer: None,
            resync: false,
            reset_progress: false,
            batch_hashes: HashSet::new(),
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

    fn wanted_hashes(&self) -> HashSet<ContentHash> {
        let queued = self.need_writes.iter().filter_map(|need| need.target.hash);
        self.batch_hashes.iter().copied().chain(queued).collect()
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
    ) -> super::BatchOutcome {
        self.hold_at("batch").await;
        if self.state.paused() {
            tracing::debug!("folder paused; dropping a batch from {peer}");
            return super::BatchOutcome::default();
        }
        match self.remote_guard().await {
            super::scan::BatchGuard::Accept => {}
            super::scan::BatchGuard::Refuse => {
                tracing::debug!("folder refused a batch from {peer}");
                return super::BatchOutcome::default();
            }
            super::scan::BatchGuard::Rescan => {
                if batch.epoch == self.ctx.status().epoch {
                    tracing::debug!("folder refused a batch from {peer}; restarting the exchange");
                    self.ctx.bump_epoch();
                }
                return super::BatchOutcome::default();
            }
        }
        let mut bs = BatchState::new();
        bs.peer = Some(peer);
        if let Some(puller) = &self.options.puller {
            puller.forget(self.folder_id(), peer);
        }
        let mut batch = batch;
        let mut rows = std::mem::take(&mut batch.files);
        let replaced = super::scan::replaced_dirs(&rows);
        rows.sort_by_key(|row| super::scan::replacement_rank(&row.path, row.deleted, &replaced));
        bs.batch_hashes = rows
            .iter()
            .filter(|row| !row.deleted && row.kind == Kind::File)
            .filter_map(|row| row.hash)
            .collect();
        let mut interrupted = false;
        for row in rows {
            if self.ctx.stopping() {
                interrupted = true;
                break;
            }
            if let Err(error) = self.apply_one(row, &mut bs).await {
                tracing::warn!("apply dropped a row from {peer}: {error}");
            }
        }
        let violations = bs.violations;
        let resync = bs.resync;
        let progress = (!interrupted).then_some((peer, &batch));
        if let Err(error) = self.commit_batch(progress, &mut bs).await {
            tracing::warn!("batch transaction failed; disk state wins on the next scan: {error}");
            self.flag_guard_pause(&format!("index commit failed: {error}"))
                .await;
            return super::BatchOutcome {
                violations,
                resync: false,
            };
        }
        self.guard_retry_backoff_ms = crate::folder::GUARD_RETRY_BACKOFF_MS;
        if resync {
            self.ctx.bump_epoch();
        }
        self.apply_pending_needs(&mut bs);
        self.release_unblocked().await;
        self.release_worktree_holds().await;
        self.retry_under_new_dirs().await;
        self.publish_max_seq();
        super::BatchOutcome { violations, resync }
    }

    fn keep_newer_needs(&self, bs: &mut BatchState) {
        let written: HashMap<&RelativePath, &Version> = bs
            .row_writes
            .iter()
            .map(|row| (&row.file.path, &row.file.version))
            .collect();
        bs.need_deletes.retain(|path| {
            let Some(version) = written.get(path) else {
                return true;
            };
            !self.needs.get(path).is_some_and(|tracked| {
                tracked.row.state != needs::STATE_IGNORED
                    && tracked.row.target.version.compare(version) == Cmp::Dominates
            })
        });
    }

    async fn keep_origins_behind_copies(&self, bs: &mut BatchState) -> Result<(), StoreError> {
        let mut origins = Vec::new();
        for row in &bs.row_writes {
            if row.file.deleted {
                continue;
            }
            let Some(origin) = row.file.path.conflict_origin() else {
                continue;
            };
            let stored = self
                .store
                .get_file(self.folder_id(), &row.file.path)
                .await?;
            if stored.is_some_and(|old| !old.file.deleted && old.file.hash == row.file.hash) {
                origins.push(origin);
            }
        }
        for origin in origins {
            let queued = bs
                .row_writes
                .iter()
                .rposition(|row| row.file.path == origin);
            if let Some(index) = queued {
                let row = bs.row_writes.remove(index);
                bs.row_writes.push(row);
            } else if let Some(stored) = self.store.get_file(self.folder_id(), &origin).await?
                && !stored.file.deleted
            {
                bs.row_writes.push(IndexRow::from_parts(
                    stored.file,
                    stored.local_sig,
                    stored.ignored,
                ));
            }
        }
        Ok(())
    }

    pub(crate) async fn commit_batch(
        &mut self,
        progress: Option<(crate::model::DeviceId, &crate::net::messages::IndexBatch)>,
        bs: &mut BatchState,
    ) -> Result<(), StoreError> {
        self.keep_newer_needs(bs);
        self.keep_origins_behind_copies(bs).await?;
        self.new_dirs.extend(
            bs.row_writes
                .iter()
                .filter(|row| !row.file.deleted && row.file.kind == Kind::Dir)
                .map(|row| row.file.path.clone()),
        );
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
        if bs.reset_progress {
            tx.delete_progress().await?;
            tx.clear_rejections().await?;
        } else if let Some((peer, batch)) = progress
            && batch.epoch == self.ctx.status().epoch
        {
            tx.set_progress(&peer, batch.index_id, batch.last_seq)
                .await?;
        }
        tx.commit().await?;
        self.warn_wide_rows(&bs.row_writes);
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
            self.sources.remove(&path);
        }
        let wall_now = self.wall_now_ms();
        for row in std::mem::take(&mut bs.need_writes) {
            let tracked = TrackedNeed::from_row(row).armed(wall_now);
            self.needs.insert(tracked);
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
            if reject == PeerReject::TooManyAxes {
                bs.violations += 1;
            }
            if let PeerReject::MissingRecord(replica) | PeerReject::UntrustedKey(replica) = &reject
            {
                let device = self.record_device(*replica).await;
                let _ = self
                    .store
                    .log_h2_rejection(self.folder_id(), *replica, device.as_ref())
                    .await;
            }
            if let PeerReject::MissingRecord(replica) = &reject
                && let Some(peer) = bs.peer
            {
                self.handle_missing_record(*replica, peer, bs).await;
            }
            return Err(ApplyError::Reject(format!(
                "row {} rejected: {reject}",
                row.path
            )));
        }
        let local = self.read_row(&row.path, bs).await;
        let ignored = local.as_ref().is_some_and(|local| local.ignored)
            || self.ctx.is_local_worktree(&row.path)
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
        if let Err(problem) = check_name(&row.path) {
            if !row.deleted || local.as_ref().is_some_and(|local| !local.file.deleted) {
                return Err(ApplyError::Fail(problem));
            }
            let merged = match &local {
                Some(local) => merge_equal(&local.file, &row)
                    .map_err(|full| ApplyError::Fail(full.to_string()))?,
                None => Some(row),
            };
            if let Some(merged) = merged {
                self.write_row_now(merged, None, bs);
            }
            return Ok(());
        }
        if !row.deleted
            && self.ctx.pending_worktree_covering(&row.path)
            && self.hold_for_worktree(&row, bs)
        {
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

    async fn handle_missing_record(
        &mut self,
        replica: ReplicaId,
        peer: crate::model::DeviceId,
        bs: &mut BatchState,
    ) {
        match self.store.over_cap_replica_device(replica).await {
            Ok(Some(device)) => {
                self.ctx.publish(|status| {
                    status.warning = Some(format!(
                        "device {} exceeded the replica limit",
                        device.short()
                    ));
                });
                return;
            }
            Err(error) => {
                tracing::warn!("over-cap lookup failed: {error}");
                return;
            }
            Ok(None) => {}
        }
        let now = self.wall_now_ms();
        match self.store.resync_decision(&peer, replica, now).await {
            Ok(crate::store::ResyncDecision::Allowed) => {
                if let Err(error) = self
                    .store
                    .mark_replicas_resync(&peer, Some((replica, now)))
                    .await
                {
                    tracing::warn!("clearing replicas_have failed: {error}");
                    return;
                }
                bs.resync = true;
                bs.reset_progress = true;
            }
            Ok(reason) => {
                tracing::debug!("resync with {peer} for replica {replica:x} withheld: {reason:?}");
            }
            Err(error) => tracing::warn!("resync decision failed: {error}"),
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
            Ok(Recheck::Missing) => map_compare(None, row.clone()),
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
        let needed = self.needs.wanted_hashes();
        let batch_hashes = bs.wanted_hashes();
        super::commit::run_blocking(move || {
            commit_file(&root, &rel, &staged, sig, local_hash, &|hash| {
                needed.contains_key(hash) || batch_hashes.contains(hash)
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
        let needed = self.needs.wanted_hashes();
        let batch_hashes = bs.wanted_hashes();
        super::commit::run_blocking(move || {
            commit_delete(&root, &rel, sig, hash, &|hash| {
                needed.contains_key(hash) || batch_hashes.contains(hash)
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

    fn pending_losers<'a>(
        &'a self,
        origin: &'a RelativePath,
        bs: &'a BatchState,
    ) -> impl Iterator<Item = &'a FileInfo> {
        let settled = |path: &RelativePath| {
            bs.need_deletes.contains(path) || bs.need_writes.iter().any(|need| need.path == *path)
        };
        let queued = bs
            .need_writes
            .iter()
            .filter(move |need| need.path.conflict_origin().is_some_and(|of| of == *origin));
        self.needs
            .copies_of(origin)
            .map(|tracked| &tracked.row)
            .filter(move |need| !settled(&need.path))
            .chain(queued)
            .map(|need| &need.target)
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
        for loser in self.pending_losers(&trunc, bs) {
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
        if row.version.over_cap() {
            return Err(PeerReject::TooManyAxes);
        }
        let current = self.store.replica().await.unwrap_or(0);
        let issued = self.store.issued_max().await;
        let folder = self.folder_id();
        for (axis, _) in row.version.iter() {
            if bs.records.get(axis).is_none() && !bs.unrecorded.contains(&axis) {
                let stored = self.store.stored_record(axis).await.ok().flatten();
                if stored.is_none_or(|record| bs.records.admit_attested(&record) != Ok(axis)) {
                    bs.unrecorded.insert(axis);
                }
            }
            if let Some(key) = bs.records.get(axis).map(|record| record.device)
                && let std::collections::hash_map::Entry::Vacant(e) = bs.key_ok.entry(key)
            {
                e.insert(self.trust.key_accepted(folder, &key).await);
            }
        }
        row.check_peer(current, issued, &bs.records, |key| {
            bs.key_ok.get(key) == Some(&true)
        })
    }

    async fn record_device(&self, replica: ReplicaId) -> Option<crate::model::DeviceId> {
        self.store
            .record(replica)
            .await
            .ok()
            .flatten()
            .map(|record| record.device)
    }

    pub(crate) fn warn_wide_rows(&mut self, rows: &[IndexRow]) {
        for row in rows {
            if row.file.version.axes() <= WARN_AXES || !self.wide_rows.insert(row.file.path.clone())
            {
                continue;
            }
            let message = format!(
                "{} has more than {WARN_AXES} version axes (cap {MAX_AXES})",
                row.file.path
            );
            tracing::warn!("folder {}: {message}", self.ctx.spec.name);
            self.ctx.publish(|status| status.warning = Some(message));
        }
    }

    pub(crate) fn alloc_seqs(&mut self, count: usize) -> Vec<u64> {
        let start = self.next_seq;
        self.next_seq += count as u64;
        (start..self.next_seq).collect()
    }

    pub(crate) async fn has_live_children(&self, dir: &RelativePath, bs: &mut BatchState) -> bool {
        let pending = bs.rows.iter().any(|(path, row)| {
            path.as_str() != dir.as_str()
                && path.starts_with_dir(dir)
                && row
                    .as_ref()
                    .is_some_and(|row| !row.file.deleted && !row.ignored)
        });
        if pending {
            return true;
        }
        let overridden: HashSet<&str> = bs.rows.keys().map(|path| path.as_str()).collect();
        self.store
            .live_descendants(self.folder_id(), dir, overridden.len() + 1)
            .await
            .is_ok_and(|paths| paths.iter().any(|path| !overridden.contains(path.as_str())))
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
        base: &Version,
        bs: &mut BatchState,
    ) {
        if let Displaced::Changed(displaced, _) = &outcome.displaced {
            self.keep_displaced(displaced, &merged.path, base, bs).await;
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

pub(super) fn copy_hash_of(file: &FileInfo) -> Option<ContentHash> {
    match file.kind {
        Kind::File => file.hash,
        Kind::Symlink => file.symlink_target.as_deref().map(symlink_copy_hash),
        Kind::Dir => None,
    }
}

pub(crate) fn map_compare(local: Option<IndexRow>, row: FileInfo) -> Compared {
    let Some(current) = local else {
        return Compared::Dominates {
            merged: row,
            local_now: None,
            sig: None,
        };
    };
    match row.compare(&current.file) {
        Cmp::Equal => match merge_equal(&current.file, &row) {
            Ok(Some(merged)) => Compared::EqualWrite { merged },
            Ok(None) => Compared::EqualNothing,
            Err(full) => Compared::Failed(full.to_string()),
        },
        Cmp::Dominated => Compared::Dominated,
        Cmp::Dominates => match crate::model::accept_dominates(&current.file, &row) {
            Ok(merged) => Compared::Dominates {
                merged,
                local_now: Some(current),
                sig: None,
            },
            Err(full) => Compared::Failed(full.to_string()),
        },
        Cmp::Concurrent => Compared::Concurrent {
            local_now: Some(current),
            sig: None,
        },
    }
}
