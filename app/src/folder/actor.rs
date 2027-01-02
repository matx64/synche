use crate::folder::needs::{NeedMap, TrackedNeed};
use crate::folder::sys::DirHandle;
use crate::identity::TrustStore;
use crate::model::{DeviceId, FileInfo, ReplicaId};
use crate::store::Store;
use crate::util::hash::compute_hash_blocking;
use crate::util::paths::RelativePath;
use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use super::apply::{BatchState, IndexRow};
use super::author::{DrawFail, Recheck};
use super::commit;
use super::ignore::IgnoreRules;
use super::marker::{self, ROOT_MISSING};
use super::watch::{self, WatchHandle};
use super::{
    ApiCommand, FolderCtx, FolderMsg, FolderOptions, FolderStateKind, FolderStatus, ResolveAction,
};

const PULL_TICK_MS: u64 = 500;
#[cfg(test)]
pub(crate) type RaceHook = Arc<dyn Fn(&str) + Send + Sync>;

const USER_PAUSE_REASON: &str = "paused by user";

pub(crate) struct FolderActor {
    pub(crate) ctx: Arc<FolderCtx>,
    pub(crate) store: Arc<Store>,
    pub(crate) trust: Arc<TrustStore>,
    pub(crate) device: DeviceId,
    pub(crate) options: FolderOptions,
    pub(crate) ignore_rules: IgnoreRules,
    pub(crate) state: FolderStateKind,
    pub(crate) needs: NeedMap,
    pub(crate) item_errors: HashMap<RelativePath, String>,
    pub(crate) wide_rows: HashSet<RelativePath>,
    pub(crate) watcher: Option<WatchHandle>,
    pub(crate) services_started: bool,
    pub(crate) restore_mode: bool,
    pub(crate) scan_due: bool,
    pub(crate) kept_rules_end: Option<i64>,
    pub(crate) guard_pause: Option<String>,
    pub(crate) root_retry_at: i64,
    pub(crate) root_returned: bool,
    pub(crate) paused_at: std::time::SystemTime,
    pub(crate) guard_retry_at: i64,
    pub(crate) guard_retry_backoff_ms: i64,
    pub(crate) pending_root_dev_write: bool,
    pub(crate) cached_row_adoption: Option<u128>,
    pub(crate) last_generation_bump_ms: i64,
    pub(crate) cached_draw: Option<(ReplicaId, u64)>,
    pub(crate) next_seq: u64,
    pub(crate) max_seq: u64,
    pub(crate) in_flight: HashSet<RelativePath>,
    pub(crate) ready: std::collections::VecDeque<RelativePath>,
    pub(crate) new_dirs: HashSet<RelativePath>,
    pub(crate) sources: HashMap<RelativePath, crate::model::DeviceId>,
    pub(crate) reset_watch: super::resets::ResetWatch,
    pub(crate) registry: Arc<super::FolderRegistry>,
    pub(crate) watcher_limit_60s: bool,
    pub(crate) exclude_written: bool,
    pub(crate) msgs: tokio::sync::mpsc::Sender<FolderMsg>,
    #[cfg(test)]
    pub(crate) hook: Option<RaceHook>,
}

const FILE_TIME_LAG: Duration = Duration::from_millis(100);

impl FolderActor {
    pub(crate) fn new(
        ctx: Arc<FolderCtx>,
        args: super::SpawnArgs,
        msgs: tokio::sync::mpsc::Sender<FolderMsg>,
    ) -> Self {
        Self {
            ignore_rules: IgnoreRules::new(ctx.spec.ignore_patterns.clone()),
            state: FolderStateKind::Scanning,
            needs: NeedMap::new(),
            item_errors: HashMap::new(),
            wide_rows: HashSet::new(),
            watcher: None,
            services_started: false,
            restore_mode: false,
            scan_due: false,
            kept_rules_end: None,
            guard_pause: None,
            root_retry_at: 0,
            root_returned: false,
            paused_at: std::time::SystemTime::now(),
            guard_retry_at: 0,
            guard_retry_backoff_ms: crate::folder::GUARD_RETRY_BACKOFF_MS,
            pending_root_dev_write: false,
            cached_row_adoption: None,
            last_generation_bump_ms: 0,
            cached_draw: None,
            next_seq: 1,
            max_seq: 0,
            in_flight: HashSet::new(),
            ready: Default::default(),
            new_dirs: HashSet::new(),
            sources: HashMap::new(),
            reset_watch: super::resets::ResetWatch::default(),
            watcher_limit_60s: false,
            exclude_written: false,
            msgs,
            #[cfg(test)]
            hook: None,
            ctx,
            registry: args.registry,
            store: args.store,
            trust: args.trust,
            device: args.device,
            options: args.options,
        }
    }

    #[cfg(test)]
    pub(crate) fn race(&self, point: &str) {
        if let Some(hook) = &self.hook {
            hook(point);
        }
    }

    #[cfg(not(test))]
    #[inline(always)]
    pub(crate) fn race(&self, _point: &str) {}

    #[cfg(test)]
    pub(crate) async fn hold_at(&self, point: &'static str) {
        crate::sim::holds::wait(point, self.device, self.folder_id()).await;
    }

    #[cfg(not(test))]
    #[inline(always)]
    pub(crate) async fn hold_at(&self, _point: &'static str) {}

    pub(crate) fn folder_id(&self) -> crate::model::FolderId {
        self.ctx.spec.folder_id
    }

    pub(crate) fn wall_now_ms(&self) -> i64 {
        self.options.clock.now_ms()
    }

    pub(crate) async fn run(mut self, mut rx: tokio::sync::mpsc::Receiver<FolderMsg>) {
        if let Err(error) = self.initialize().await {
            tracing::warn!("folder {} start failed: {error}", self.ctx.spec.name);
            self.pause("start failed").await;
        }
        let mut pull_tick = tokio::time::interval(Duration::from_millis(PULL_TICK_MS));
        pull_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let periodic = Duration::from_millis(self.options.rescan_interval_ms.max(1_000) as u64);
        let mut periodic_tick =
            tokio::time::interval_at(tokio::time::Instant::now() + periodic, periodic);
        periodic_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let limit = Duration::from_millis(crate::folder::WATCH_LIMIT_RESCAN_INTERVAL_MS as u64);
        let mut limit_tick = tokio::time::interval_at(tokio::time::Instant::now() + limit, limit);
        limit_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let gc = Duration::from_millis(crate::folder::TOMBSTONE_GC_INTERVAL_MS as u64);
        let mut gc_tick =
            tokio::time::interval_at(tokio::time::Instant::now() + Duration::from_millis(1), gc);
        gc_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        while !self.ctx.stopping() {
            if self.scan_due && !matches!(self.state, FolderStateKind::Paused(_)) {
                self.run_scan(None).await;
                self.retry_failed(None, true).await;
            }
            let msg = tokio::select! {
                msg = rx.recv() => match msg {
                    Some(FolderMsg::Shutdown) | None => break,
                    other => other,
                },
                _ = pull_tick.tick() => {
                    if self.kept_rules_end.is_some_and(|end| self.wall_now_ms() > end) {
                        self.kept_rules_end = None;
                        self.ctx.push_hints(true, []);
                    }
                    self.resume_returned_root().await;
                    self.drain_hints().await;
                    self.check_resets().await;
                    if self.guard_pause.is_some() && self.wall_now_ms() >= self.guard_retry_at {
                        self.guard_retry_backoff_ms =
                            (self.guard_retry_backoff_ms * 2).min(crate::folder::GUARD_RETRY_BACKOFF_CAP_MS);
                        self.guard_retry_at =
                            self.wall_now_ms() + self.guard_retry_backoff_ms;
                        self.run_scan(None).await;
                    }
                    self.release_unblocked().await;
                    self.release_worktree_holds().await;
                    self.retry_under_new_dirs().await;
                    self.dispatch_due_pulls();
                    self.retry_failed(None, false).await;
                    continue;
                }
                _ = gc_tick.tick() => {
                    let cutoff = self.wall_now_ms() - crate::folder::TOMBSTONE_RETENTION_MS;
                    match self.store.gc_tombstones(self.folder_id(), cutoff).await {
                        Ok(0) => {}
                        Ok(removed) => {
                            tracing::debug!(
                                "folder {} collected {removed} expired tombstones",
                                self.ctx.spec.name
                            );
                        }
                        Err(error) => {
                            tracing::warn!("tombstone gc failed: {error}");
                        }
                    }
                    continue;
                }
                _ = periodic_tick.tick(), if !self.watcher_limit_60s => {
                    if !self.state.paused() {
                        self.run_scan(None).await;
                        self.retry_failed(None, true).await;
                    }
                    continue;
                }
                _ = limit_tick.tick(), if self.watcher_limit_60s => {
                    if !self.state.paused() {
                        self.run_scan(None).await;
                        self.retry_failed(None, true).await;
                    }
                    continue;
                }
            };
            #[cfg(test)]
            let msg = match msg {
                Some(msg) => {
                    let device = self.device;
                    let folder = self.folder_id();
                    let Some(msg) = crate::sim::holds::intercept(device, folder, msg, &self.msgs)
                    else {
                        continue;
                    };
                    Some(msg)
                }
                None => None,
            };
            match msg {
                Some(FolderMsg::Wake) => self.drain_hints().await,
                #[cfg(test)]
                Some(FolderMsg::Quiesce(done)) => {
                    for _ in 0..100 {
                        if !self.ctx.has_hints() || self.state.paused() {
                            break;
                        }
                        self.drain_hints().await;
                    }
                    let _ = done.send(());
                }
                Some(FolderMsg::Rescan) => {
                    if !self.state.paused() {
                        self.run_scan(None).await;
                        self.retry_failed(None, true).await;
                    }
                }
                Some(FolderMsg::RemoteBatch(peer, batch, done)) => {
                    let outcome = self.apply_batch(peer, batch).await;
                    self.dispatch_due_pulls();
                    let _ = done.send(outcome);
                }
                Some(FolderMsg::RecordsStored(replicas)) => {
                    self.handle_records_stored(&replicas).await;
                }
                Some(FolderMsg::PeerReady(peer)) => {
                    self.handle_peer_ready(peer);
                }
                Some(FolderMsg::TrustReset(done)) => {
                    self.perform_reset(super::resets::RESET_TRUST).await;
                    if let Err(e) = self.store.clear_resync_lacks().await {
                        tracing::warn!("could not clear resend marks: {e}");
                    }
                    self.record_reset_revision().await;
                    let _ = done.send(());
                }
                Some(FolderMsg::PullDone { path, staged, from }) => {
                    self.handle_pull_done(path, staged, from).await;
                }
                Some(FolderMsg::PullFailed { path, error }) => {
                    self.handle_pull_failed(path, error);
                }
                Some(FolderMsg::Command(command)) => self.handle_command(command).await,
                Some(FolderMsg::Shutdown) | None => break,
            }
        }
        if let Some(watcher) = self.watcher.take() {
            watcher.stop();
        }
        self.publish_status();
    }

    fn mark_edited_repos(&self, hints: &super::HintBuffer) {
        let paths: Option<Vec<RelativePath>> =
            (!hints.rescan).then(|| hints.paths.iter().cloned().collect());
        let mut cache = super::ignore::ChainCache::new();
        self.ctx.mark_edited(paths.as_deref(), |path| {
            let is_dir = super::sys::lstat(&self.ctx.abs(path)).is_ok_and(|stat| stat.is_dir());
            self.ignore_rules
                .decide(&self.ctx.root, path, is_dir, &mut cache)
                .is_ignored()
        });
    }

    async fn drain_hints(&mut self) {
        if self.ctx.take_watch_limit() {
            tracing::warn!(
                "folder {}: watch limit reached; rescanning every 60s (raise fs.inotify.max_user_watches)",
                self.ctx.spec.name
            );
            self.ctx
                .publish(|status| status.warning = Some("watch limit reached".to_string()));
            self.watcher_limit_60s = true;
        }
        let hints = self.ctx.take_hints();
        if hints.is_empty() {
            return;
        }
        self.mark_edited_repos(&hints);
        if self.state.paused() {
            return;
        }
        if hints.rescan {
            self.run_scan(None).await;
            self.retry_failed(None, true).await;
            return;
        }
        let mut paths: Vec<RelativePath> = hints.paths.into_iter().collect();
        paths.sort();
        let set: HashSet<RelativePath> = paths.iter().cloned().collect();
        self.run_scan(Some(paths)).await;
        self.retry_failed(Some(&set), true).await;
    }

    pub(crate) async fn initialize(&mut self) -> Result<(), String> {
        let row = self
            .store
            .folder_row(self.folder_id())
            .await
            .map_err(|e| e.to_string())?;
        let mut user_paused = false;
        match row {
            Some(row) => {
                user_paused = row.state == format!("paused: {USER_PAUSE_REASON}");
                self.max_seq = row.max_seq;
                self.next_seq = row.max_seq.saturating_add(1);
                self.cached_row_adoption = Some(row.adoption_id);
                self.restore_mode = row.restore_pending;
                self.ctx.publish(|status| status.index_id = row.index_id);
            }
            None => {
                let marker_state =
                    marker::read_via_path(&self.ctx.root).map_err(|e| e.to_string())?;
                let decision = marker::decide(
                    &self.ctx.spec,
                    &self.ctx.root,
                    None,
                    marker_state,
                    marker::root_stat(&self.ctx.root),
                    false,
                    false,
                );
                if let marker::StartDecision::Pause(reason) = decision {
                    self.pause(reason).await;
                    return Ok(());
                }
                self.adopt_folder(1).await?;
            }
        }
        let wall_now = self.wall_now_ms();
        self.needs = self
            .store
            .needs_for_folder(self.folder_id())
            .await
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|row| TrackedNeed::from_row(row).armed(wall_now))
            .collect();
        self.item_errors = self
            .store
            .item_errors_for_folder(self.folder_id())
            .await
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|row| (row.path, row.error))
            .collect();
        if user_paused {
            self.state = FolderStateKind::Paused(USER_PAUSE_REASON.to_string());
            self.ctx.publish(|status| {
                status.state = FolderStateKind::Paused(USER_PAUSE_REASON.to_string());
                status.warning = Some(USER_PAUSE_REASON.to_string());
            });
            self.publish_status();
            return Ok(());
        }
        let Ok(root) = DirHandle::open_root(&self.ctx.root) else {
            self.pause(ROOT_MISSING).await;
            return Ok(());
        };
        match self.guard(&root).await {
            super::scan::GuardResult::Proceed => {}
            super::scan::GuardResult::Paused(reason) => {
                self.pause(reason).await;
                return Ok(());
            }
            super::scan::GuardResult::Failed(error) => return Err(error),
        }
        if matches!(self.state, super::FolderStateKind::Paused(_)) {
            return Ok(());
        }
        self.start_services().await;
        self.run_scan(None).await;
        Ok(())
    }

    async fn resume(&mut self) {
        self.root_returned |= self.state.paused_reason() != Some(USER_PAUSE_REASON);
        self.mark_active();
        self.ctx.bump_epoch();
        let _ = self
            .store
            .set_folder_state_now(self.folder_id(), "active")
            .await;
        if !self.services_started {
            self.start_services().await;
        }
        self.run_scan(None).await;
    }

    pub(crate) async fn resume_returned_root(&mut self) {
        if self.state.paused_reason() != Some(ROOT_MISSING)
            || self.wall_now_ms() < self.root_retry_at
        {
            return;
        }
        self.root_retry_at = self.wall_now_ms() + crate::folder::ROOT_RETRY_INTERVAL_MS;
        let returned = DirHandle::open_root(&self.ctx.root)
            .ok()
            .and_then(|root| marker::read_through(&root).ok())
            .is_some_and(|found| match found {
                marker::MarkerState::Present(marker) => {
                    marker.folder_id() == Some(self.folder_id())
                        && marker.adoption_id() == self.cached_row_adoption
                }
                _ => false,
            });
        let marker = marker::marker_path(&self.ctx.root);
        let copied =
            super::sys::arrived_at(&marker).is_none_or(|at| at + FILE_TIME_LAG >= self.paused_at);
        if !returned || copied {
            return;
        }
        tracing::info!("folder {} is back; resuming", self.ctx.spec.name);
        if let Some(watcher) = self.watcher.take() {
            watcher.stop();
        }
        self.services_started = false;
        self.resume().await;
    }

    async fn start_services(&mut self) {
        self.write_exclude_line().await;
        let parked = self.ctx.parked_dir();
        let tmp = self.ctx.tmp_dir();
        let needs = self.needs.clone();
        let _ = tokio::task::spawn_blocking(move || commit::sweep_tmp(&tmp, &parked, &needs)).await;
        if self.options.start_watcher {
            match watch::start(self.ctx.clone(), self.msgs.clone()) {
                Ok(handle) => {
                    self.watcher = Some(handle);
                    self.services_started = true;
                }
                Err(error) => tracing::warn!(
                    "folder {}: watcher unavailable: {error}",
                    self.ctx.spec.name
                ),
            }
        } else {
            self.services_started = true;
        }
    }

    pub(crate) async fn handle_command(&mut self, command: ApiCommand) {
        match command {
            ApiCommand::Pause => {
                if !self.state.paused() {
                    self.pause(USER_PAUSE_REASON).await;
                }
            }
            ApiCommand::Resume => {
                if self.state.paused() {
                    self.resume().await;
                }
            }
            ApiCommand::Readopt => {
                if let Err(error) = self.adopt_folder(self.store_generation().await + 1).await {
                    tracing::warn!("readopt failed: {error}");
                    return;
                }
                self.mark_active();
                let _ = self
                    .store
                    .set_folder_state_now(self.folder_id(), "active")
                    .await;
                if !self.services_started {
                    self.start_services().await;
                }
                self.run_scan(None).await;
            }
            ApiCommand::ResolveConflict { copy_path, action } => {
                self.resolve_conflict(copy_path, action).await;
            }
        }
    }

    async fn store_generation(&self) -> u64 {
        self.store
            .folder_row(self.folder_id())
            .await
            .ok()
            .flatten()
            .map(|row| row.generation)
            .unwrap_or(0)
    }

    async fn resolve_origin(&self, copy_path: &RelativePath) -> Option<RelativePath> {
        let origin = copy_path.conflict_origin()?;
        if !origin.at_conflict_cut_length() {
            return Some(origin);
        }
        let dir = origin
            .as_str()
            .rfind('/')
            .and_then(|i| RelativePath::from_str(&origin.as_str()[..i]).ok());
        let rows = self
            .store
            .live_files_in_dir(self.folder_id(), dir.as_ref())
            .await
            .ok()?;
        let mut matches = rows.iter().filter(|file| {
            !file.path.is_conflict_file()
                && file.path.conflict_trunc().ok().as_ref() == Some(&origin)
        });
        let first = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        Some(first.path.clone())
    }

    async fn resolve_conflict(&mut self, copy_path: RelativePath, action: ResolveAction) {
        if self.state.paused() {
            return;
        }
        let copy_stored = match self.store.get_file(self.folder_id(), &copy_path).await {
            Ok(Some(row)) if !row.file.deleted => row,
            _ => return,
        };
        let copy_row = copy_stored.file.clone();
        let Some(origin) = self.resolve_origin(&copy_path).await else {
            self.item_errors
                .insert(copy_path, "ambiguous origin".to_string());
            return;
        };
        if !self.can_author().await {
            return;
        }
        let mut bs = BatchState::new();
        let copy_index =
            IndexRow::from_parts(copy_stored.file, copy_stored.local_sig, copy_stored.ignored);
        let Some(copy_sig) = self
            .origin_sig_if_in_sync(&copy_path, Some(copy_index), &mut bs)
            .await
        else {
            self.flush(&mut bs).await;
            self.item_errors.insert(
                copy_path,
                "the copy changed on disk; resolve again".to_string(),
            );
            return;
        };
        let tombstone = match self
            .author_tombstone_of(&copy_row.path, copy_row.kind, &copy_row.version)
            .await
        {
            Ok(tombstone) => tombstone,
            Err(error) => {
                self.flush(&mut bs).await;
                self.item_errors.insert(copy_path, error.to_message());
                return;
            }
        };
        match action {
            ResolveAction::KeepMine => {}
            ResolveAction::KeepTheirs => {
                let origin_stored = self
                    .store
                    .get_file(self.folder_id(), &origin)
                    .await
                    .ok()
                    .flatten();
                let origin_index = origin_stored
                    .map(|row| IndexRow::from_parts(row.file, row.local_sig, row.ignored));
                let Some(origin_sig) = self
                    .origin_sig_if_in_sync(&origin, origin_index.clone(), &mut bs)
                    .await
                else {
                    self.flush(&mut bs).await;
                    self.item_errors.insert(
                        copy_path,
                        "the original changed on disk; resolve again".to_string(),
                    );
                    return;
                };
                if self
                    .install_copy_over_origin(&copy_row, &origin, origin_index, origin_sig, &mut bs)
                    .await
                    .is_none()
                {
                    return;
                }
            }
        }
        if self
            .delete_copy(&copy_row, copy_sig, tombstone, &mut bs)
            .await
            .is_none()
        {
            return;
        }
        self.flush(&mut bs).await;
    }

    async fn origin_sig_if_in_sync(
        &mut self,
        path: &RelativePath,
        row: Option<IndexRow>,
        bs: &mut BatchState,
    ) -> Option<Option<crate::util::hash::FileSignature>> {
        match self.recheck_disk(path, row, bs).await {
            Ok(Recheck::Fresh) => Some(None),
            Ok(Recheck::InSync(sig)) => Some(sig),
            _ => None,
        }
    }

    async fn delete_copy(
        &mut self,
        copy_row: &FileInfo,
        copy_sig: Option<crate::util::hash::FileSignature>,
        tombstone: FileInfo,
        bs: &mut BatchState,
    ) -> Option<()> {
        let outcome = self
            .commit_delete_blocking(&copy_row.path, copy_sig, copy_row.hash, bs)
            .await
            .ok()?;
        if let commit::DeleteOutcome::Changed(held) = outcome {
            self.keep_displaced(&held, &copy_row.path, &copy_row.version, bs)
                .await;
        }
        bs.write_row(IndexRow::from_parts(tombstone, None, false));
        Some(())
    }

    async fn install_copy_over_origin(
        &mut self,
        copy_row: &FileInfo,
        origin: &RelativePath,
        origin_row: Option<IndexRow>,
        origin_sig: Option<crate::util::hash::FileSignature>,
        bs: &mut BatchState,
    ) -> Option<()> {
        let hash = copy_row.hash?;
        let tmp = self.ctx.tmp_dir();
        let staged =
            StagedGuard::new(tmp.join(format!("{}.resolve", commit::path_key(&copy_row.path))));
        let prepared = tokio::task::spawn_blocking({
            let source = self.ctx.abs(&copy_row.path);
            let staged = staged.path.clone();
            move || {
                std::fs::create_dir_all(&tmp).ok()?;
                std::fs::copy(&source, &staged).ok()?;
                compute_hash_blocking(&staged)
                    .ok()
                    .map(|hashed| hashed.hash)
            }
        })
        .await
        .ok()
        .flatten()
            == Some(hash);
        if !prepared {
            return None;
        }
        let base = origin_row
            .as_ref()
            .map(|row| row.file.version.clone())
            .unwrap_or_else(|| copy_row.version.clone());
        let mut new_row = copy_row.clone();
        new_row.path = origin.clone();
        new_row.version = match self.author_version(&base).await {
            Ok(version) => version,
            Err(error @ DrawFail::Full) => {
                self.item_errors.insert(origin.clone(), error.to_message());
                return None;
            }
            Err(_) => return None,
        };
        new_row.modified_by = self.device;
        commit::prepare_staged(&staged.path, &new_row).ok()?;
        let local_hash = origin_row
            .as_ref()
            .filter(|row| !row.file.deleted)
            .and_then(|row| row.file.hash);
        let outcome = match self
            .commit_file_blocking(origin, &staged.path, origin_sig, local_hash, bs)
            .await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                if commit::is_displaced_kept(&error) {
                    staged.disarm();
                }
                return None;
            }
        };
        self.settle_commit(new_row, &outcome, &base, bs).await;
        staged.disarm();
        Some(())
    }

    pub(crate) async fn pause(&mut self, reason: &str) {
        self.guard_pause = None;
        self.paused_at = std::time::SystemTime::now();
        self.state = FolderStateKind::Paused(reason.to_string());
        let state_text = format!("paused: {reason}");
        let _ = self
            .store
            .set_folder_state_now(self.folder_id(), &state_text)
            .await;
        self.ctx.publish(|status| {
            status.state = FolderStateKind::Paused(reason.to_string());
            status.warning = Some(reason.to_string());
        });
        self.ctx.bump_epoch();
        self.publish_status();
    }

    pub(crate) fn mark_active(&mut self) {
        let ended = std::mem::replace(&mut self.state, FolderStateKind::Active);
        self.ctx.publish(|status| {
            status.state = FolderStateKind::Active;
            if status.warning.as_deref() == ended.paused_reason() {
                status.warning = None;
            }
        });
    }

    pub(crate) fn publish_status(&self) {
        self.ctx.publish(|status| {
            status.max_seq = self.max_seq;
            status.epoch = status.epoch.max(1);
        });
    }

    pub(crate) fn publish_max_seq(&self) {
        self.ctx
            .publish(|status: &mut FolderStatus| status.max_seq = self.max_seq);
    }

    pub(crate) async fn draw_author(&self) -> Result<(ReplicaId, u64), DrawError> {
        if self
            .options
            .holdoff
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(DrawError::Holdoff);
        }
        let counter = self
            .store
            .author_counter(self.wall_now_ms())
            .await
            .map_err(DrawError::Store)?;
        let replica = self
            .store
            .replica()
            .await
            .ok_or(DrawError::Store(crate::store::StoreError::BadOwnRecord))?;
        #[cfg(test)]
        crate::sim::holds::issued(replica, counter);
        Ok((replica, counter))
    }

    pub(crate) async fn can_author(&mut self) -> bool {
        if self.cached_draw.is_some() {
            return true;
        }
        matches!(self.draw_author().await, Ok(drawn) if {
            self.cached_draw = Some(drawn);
            true
        })
    }

    pub(crate) async fn try_generation_bump(&mut self) {
        let now = self.wall_now_ms();
        if now - self.last_generation_bump_ms < self.options.generation_bump_interval_ms {
            return;
        }
        let Some(adoption) = self.cached_row_adoption else {
            return;
        };
        let row = match self.store.folder_row(self.folder_id()).await {
            Ok(Some(row)) => row,
            _ => return,
        };
        let generation = row.generation + 1;
        if self
            .write_marker(marker::Marker::new(self.folder_id(), adoption, generation))
            .await
            .is_err()
        {
            return;
        }
        let mut tx = match self.store.begin_folder_tx(self.folder_id()).await {
            Ok(tx) => tx,
            Err(_) => return,
        };
        if tx
            .set_folder_flags(self.restore_mode, None, Some(generation), None)
            .await
            .is_err()
        {
            return;
        }
        if tx.commit().await.is_err() {
            return;
        }
        self.last_generation_bump_ms = now;
    }

    pub(crate) async fn write_marker(&self, marker_file: marker::Marker) -> std::io::Result<()> {
        let root = self.ctx.root.clone();
        commit::run_blocking(move || marker::write(&root, &marker_file)).await
    }

    pub(crate) async fn write_exclude_line(&self) {
        let root = self.ctx.root.clone();
        let git = self.options.git;
        let _ = tokio::task::spawn_blocking(move || marker::write_exclude_line(&root, git)).await;
    }

    pub(crate) async fn adopt_folder(&mut self, generation: u64) -> Result<(), String> {
        let (Some(adoption), Some(index_id)) = (marker::random_u128(), marker::random_u64()) else {
            return Err("the OS random source is unavailable".to_string());
        };
        let marker_file = marker::Marker::new(self.folder_id(), adoption, generation);
        self.write_marker(marker_file)
            .await
            .map_err(|e| e.to_string())?;
        let mut tx = self
            .store
            .begin_folder_tx(self.folder_id())
            .await
            .map_err(|e| e.to_string())?;
        tx.ensure_folder_row(&self.ctx.spec.name)
            .await
            .map_err(|e| e.to_string())?;
        tx.replace_folder_identity(adoption, index_id)
            .await
            .map_err(|e| e.to_string())?;
        tx.set_folder_flags(false, None, Some(generation), None)
            .await
            .map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())?;
        self.cached_row_adoption = Some(adoption);
        self.restore_mode = false;
        self.pending_root_dev_write = true;
        self.needs.clear();
        self.item_errors.clear();
        self.sources.clear();
        self.last_generation_bump_ms = self.wall_now_ms();
        if self.state == FolderStateKind::Active {
            self.state = FolderStateKind::Scanning;
            self.scan_due = true;
        }
        let state = self.state.clone();
        self.ctx.publish(|status| {
            status.index_id = index_id;
            status.state = state;
        });
        self.ctx.bump_epoch();
        self.write_exclude_line().await;
        Ok(())
    }
}

struct StagedGuard {
    path: std::path::PathBuf,
    armed: bool,
}

impl StagedGuard {
    fn new(path: std::path::PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for StagedGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

pub(crate) enum DrawError {
    Holdoff,
    Store(crate::store::StoreError),
}
