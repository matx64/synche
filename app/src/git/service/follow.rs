use super::command::GitError;
use super::fetch::{self, SyncError};
use super::refs;
use super::state::note_key;
use super::{GitService, RepoKey, remotes, socket, state, until_stopped};
use crate::folder::{FolderCtx, FolderStateKind, GitNote};
use crate::model::{DeviceId, FolderId};
use crate::net::link::Link;
use crate::net::messages::RepoState;
use crate::util::paths::device_id_text;
use crate::util::sync::MutexExt;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Semaphore, watch as signal};
use tokio::time::{Instant, sleep, timeout};

const SCAN_POLL: Duration = Duration::from_secs(1);
const MAX_PEER_REPOS: usize = 1024;

#[derive(Debug, Clone, Copy)]
pub struct Backoff {
    pub first: Duration,
    pub cap: Duration,
    pub blocked_cap: Duration,
}

impl Backoff {
    pub const DEFAULT: Backoff = Backoff {
        first: Duration::from_secs(5),
        cap: Duration::from_secs(15 * 60),
        blocked_cap: Duration::from_secs(60),
    };

    pub(super) fn delay(self, failures: u32, blocked: bool) -> Duration {
        let factor = 1u32
            .checked_shl(failures.saturating_sub(1))
            .unwrap_or(u32::MAX);
        let cap = if blocked { self.blocked_cap } else { self.cap };
        self.first.saturating_mul(factor).min(cap)
    }
}

pub(super) struct Heard {
    pub(super) state: RepoState,
    revision: u64,
    fresh: bool,
    pub(super) done: bool,
    pub(super) running: bool,
    poke: signal::Sender<()>,
}

pub(super) struct Failed {
    count: u32,
    retry_at: Instant,
    state: RepoState,
}

pub(super) struct Peer {
    pub serial: u64,
    pub name: String,
    pub link: Arc<dyn Link>,
    pub outbound: Arc<Semaphore>,
    pub(super) heard: HashMap<RepoKey, Heard>,
}

impl Peer {
    pub(super) fn new(serial: u64, name: String, link: Arc<dyn Link>, outbound: usize) -> Self {
        Self {
            serial,
            name,
            link,
            outbound: Arc::new(Semaphore::new(outbound)),
            heard: HashMap::new(),
        }
    }
}

struct Job {
    state: RepoState,
    name: String,
    revision: u64,
}

enum Next {
    Again,
    Stop,
    Wait(Duration, signal::Receiver<()>),
}

impl GitService {
    pub(super) fn heard(&self, device: &DeviceId, state: RepoState) {
        let key = (state.folder_id, state.repo.clone());
        let (folder, running, serial) = {
            let mut peers = self.peers.locked();
            let Some(peer) = peers.get_mut(device) else {
                return;
            };
            if peer.heard.len() >= MAX_PEER_REPOS && !peer.heard.contains_key(&key) {
                tracing::warn!("ignoring a repository from {device}: too many announced");
                return;
            }
            let heard = peer.heard.entry(key.clone()).or_insert_with(|| Heard {
                state: state.clone(),
                revision: 0,
                fresh: true,
                done: false,
                running: false,
                poke: signal::channel(()).0,
            });
            if heard.state != state {
                heard.state = state;
                heard.revision += 1;
                heard.poke.send_replace(());
            }
            heard.done = false;
            let (folder, running, serial) = (key.0, heard.running, peer.serial);
            if !running {
                heard.running = true;
            }
            (folder, running, serial)
        };
        self.refresh_pending(folder);
        if !running {
            self.start_fetching(*device, serial, key);
        }
    }

    pub(super) fn announced(&self, key: &RepoKey) -> bool {
        self.peers
            .locked()
            .values()
            .any(|peer| peer.heard.contains_key(key))
    }

    pub(super) fn retry_waiting(&self) {
        let mut start = Vec::new();
        for (device, peer) in self.peers.locked().iter_mut() {
            for (key, heard) in &mut peer.heard {
                if !heard.done && !heard.running {
                    heard.running = true;
                    start.push((*device, peer.serial, key.clone()));
                }
            }
        }
        for (device, serial, key) in start {
            self.start_fetching(device, serial, key);
        }
    }

    pub(super) fn poke(&self, key: &RepoKey) {
        for heard in self
            .peers
            .locked()
            .values()
            .filter_map(|peer| peer.heard.get(key))
        {
            heard.poke.send_replace(());
        }
    }

    pub(super) fn follow_again(&self, key: &RepoKey) {
        for peer in self.peers.locked().values_mut() {
            if let Some(heard) = peer.heard.get_mut(key) {
                heard.done = false;
            }
        }
        self.retry_waiting();
    }

    fn start_fetching(&self, device: DeviceId, serial: u64, key: RepoKey) {
        if let Some(service) = self.me.upgrade() {
            self.spawn(async move { service.fetch_until_current(device, serial, key).await });
        }
    }

    fn job(&self, device: &DeviceId, serial: u64, key: &RepoKey) -> Option<Job> {
        let mut peers = self.peers.locked();
        let peer = peers.get_mut(device).filter(|peer| peer.serial == serial)?;
        let name = peer.name.clone();
        let heard = peer.heard.get_mut(key)?;
        if heard.done || self.stopped() {
            heard.running = false;
            return None;
        }
        Some(Job {
            state: heard.state.clone(),
            name,
            revision: heard.revision,
        })
    }

    fn settle(
        &self,
        device: &DeviceId,
        serial: u64,
        key: &RepoKey,
        revision: u64,
        outcome: &Result<(), SyncError>,
    ) -> Next {
        let mut peers = self.peers.locked();
        let Some(heard) = peers
            .get_mut(device)
            .filter(|peer| peer.serial == serial)
            .and_then(|peer| peer.heard.get_mut(key))
        else {
            return Next::Stop;
        };
        let current = heard.revision == revision;
        let id = (*device, key.clone());
        match outcome {
            Ok(()) => {
                heard.fresh = false;
                heard.done = current;
                self.grudges.locked().remove(&id);
                Next::Again
            }
            Err(SyncError::Skipped(_)) if current => {
                heard.running = false;
                Next::Stop
            }
            Err(SyncError::Skipped(_)) => Next::Again,
            Err(error) => {
                let blocked = matches!(
                    error,
                    SyncError::Git(GitError::Locked { ran: false })
                        | SyncError::RemoteTaken(_)
                        | SyncError::Worktree(_)
                );
                let now = Instant::now();
                let mut grudges = self.grudges.locked();
                grudges.retain(|_, failed| failed.retry_at + self.backoff.cap > now);
                let count = grudges
                    .get(&id)
                    .map_or(1, |failed| failed.count.saturating_add(1));
                let delay = self.backoff.delay(count, blocked);
                grudges.insert(
                    id,
                    Failed {
                        count,
                        retry_at: if current { now + delay } else { now },
                        state: heard.state.clone(),
                    },
                );
                if current {
                    Next::Wait(delay, heard.poke.subscribe())
                } else {
                    Next::Again
                }
            }
        }
    }

    fn remembered(&self, device: &DeviceId, serial: u64, key: &RepoKey) -> Option<Next> {
        let mut peers = self.peers.locked();
        let heard = peers
            .get_mut(device)
            .filter(|peer| peer.serial == serial)?
            .heard
            .get_mut(key)?;
        let grudges = self.grudges.locked();
        let failed = grudges.get(&(*device, key.clone()))?;
        let wait = failed.retry_at.checked_duration_since(Instant::now())?;
        (failed.state == heard.state).then(|| Next::Wait(wait, heard.poke.subscribe()))
    }

    async fn fetch_until_current(&self, device: DeviceId, serial: u64, key: RepoKey) {
        let mut stop = self.stop.subscribe();
        let mut next = self.remembered(&device, serial, &key);
        loop {
            if let Some(Next::Wait(delay, mut poked)) = next.take() {
                tokio::select! {
                    () = sleep(delay) => {}
                    changed = poked.changed() => {
                        if changed.is_err() {
                            return;
                        }
                    }
                    () = until_stopped(&mut stop) => return,
                }
            }
            let Some(job) = self.job(&device, serial, &key) else {
                return;
            };
            let outcome = self.follow(&device, serial, &key, &job).await;
            let next_step = self.settle(&device, serial, &key, job.revision, &outcome);
            self.report(&device, &key, &job.name, &outcome);
            match next_step {
                Next::Again => {}
                Next::Stop => return,
                wait @ Next::Wait(..) => next = Some(wait),
            }
        }
    }

    async fn scanned(&self, folder_id: FolderId) -> Result<Arc<FolderCtx>, SyncError> {
        loop {
            if self.stopped() {
                return Err(SyncError::Skipped("Synche is shutting down"));
            }
            let ctx = self
                .registry
                .get(folder_id)
                .ok_or(SyncError::Skipped("the folder is gone"))?;
            let mut status = ctx.status_tx.subscribe();
            let state = status.borrow_and_update().state.clone();
            match state {
                FolderStateKind::Active => return Ok(ctx),
                FolderStateKind::Paused(_) => {
                    return Err(SyncError::Skipped("the folder is paused"));
                }
                FolderStateKind::Scanning => {
                    let _ = timeout(SCAN_POLL, status.changed()).await;
                }
            }
        }
    }

    fn job_state(
        &self,
        device: &DeviceId,
        serial: u64,
        key: &RepoKey,
    ) -> Option<(RepoState, u64, bool)> {
        let mut peers = self.peers.locked();
        let peer = peers.get_mut(device).filter(|peer| peer.serial == serial)?;
        let heard = peer.heard.get_mut(key)?;
        Some((heard.state.clone(), heard.revision, heard.fresh))
    }

    async fn follow(
        &self,
        device: &DeviceId,
        serial: u64,
        key: &RepoKey,
        job: &Job,
    ) -> Result<(), SyncError> {
        let ctx = self.scanned(key.0).await?;
        if !ctx.shared(device) {
            return Err(SyncError::Skipped("the folder is not shared with the peer"));
        }
        self.wait_for_files(key).await;
        let lock = self.repo_lock(key);
        let _guard = lock.lock().await;
        let tree = fetch::prepare(
            &ctx,
            &self.registry,
            &self.store,
            &job.state,
            self.capability,
            &self.env,
            &self.lock_retries,
        )
        .await?;
        let name = self
            .trust
            .device_name(device)
            .unwrap_or_else(|| job.name.clone());
        let name = if name.is_empty() {
            device.short()
        } else {
            name
        };
        let remote = remotes::remote_name(&self.store, device, &name).await?;
        let tracked = format!("refs/remotes/{remote}/");
        let Some((state, _, fresh)) = self.job_state(device, serial, key) else {
            return Ok(());
        };
        let stale = fresh || state::refs_digest(&tree, &tracked).await? != state.refs;
        if stale {
            let url = socket::url(device, key.0, &key.1);
            fetch::fetch(&tree, &url, &remote, &self.helper).await?;
        }
        refs::apply(&tree, &ctx, self, *device, &remote, &state).await?;
        self.apply(&tree, &ctx, key, &state, &self.env, &self.lock_retries)
            .await?;
        Ok(())
    }

    async fn wait_for_files(&self, key: &RepoKey) {
        let mut stop = self.stop.subscribe();
        let deadline = Instant::now() + self.grace;
        loop {
            let pending = match self.store.pending_need_under(key.0, &key.1).await {
                Ok(pending) => pending,
                Err(_) => return,
            };
            if !pending || Instant::now() >= deadline {
                return;
            }
            tokio::select! {
                () = sleep(self.needs_poll) => {}
                () = until_stopped(&mut stop) => return,
            }
        }
    }

    fn report(
        &self,
        device: &DeviceId,
        key: &RepoKey,
        name: &str,
        outcome: &Result<(), SyncError>,
    ) {
        let place = if key.1.is_empty() { "." } else { &key.1 };
        let note = match outcome {
            Ok(()) => None,
            Err(SyncError::Skipped(reason)) => {
                tracing::debug!("not fetching {place:?}: {reason}");
                None
            }
            Err(error @ SyncError::Git(GitError::Locked { .. })) => {
                Some(format!("{error} in {place}"))
            }
            Err(error @ SyncError::RemoteTaken(_)) => Some(format!("{error} in {place}")),
            Err(SyncError::Worktree(_)) => {
                tracing::debug!("a worktree of {place:?} is not linked yet; retrying");
                return;
            }
            Err(error) => {
                tracing::warn!("fetch into {place:?} failed: {error}");
                let repeated = self
                    .grudges
                    .locked()
                    .get(&(*device, key.clone()))
                    .is_some_and(|failed| failed.count > 1);
                if !repeated {
                    return;
                }
                let name = self
                    .trust
                    .device_name(device)
                    .unwrap_or_else(|| name.to_string());
                Some(format!(
                    "git sync with {name} keeps failing in {place}: {error}"
                ))
            }
        };
        let peers = self.peers.locked();
        if let Some(ctx) = self.registry.get(key.0) {
            let note = note.filter(|_| peers.contains_key(device));
            let id = note_key(&key.1, &device_id_text(*device));
            ctx.set_git_note(GitNote::Fetch, &id, note);
        }
    }
}
