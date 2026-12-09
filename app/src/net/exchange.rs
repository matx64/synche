use super::codec::{TAG_FOLDERS, TAG_INDEX, TAG_INDEX_UPDATE, TAG_REPLICAS};
use super::messages::{FolderState, Folders, IndexBatch, MAX_RECORDS_PER_FRAME, Replicas};
use super::session::{FolderExchange, FrameWriter};
use crate::identity::TrustStore;
use crate::model::{DeviceId, FolderId};
use crate::store::Store;
use crate::util::sync::MutexExt;
use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::{Mutex as TokioMutex, Notify, watch};

struct Ours {
    entry: FolderState,
    serial: u64,
}

#[derive(Clone)]
struct Theirs {
    entry: FolderState,
    serial: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SenderKey {
    ours: u64,
    theirs: u64,
    index_id: Option<u64>,
}

struct Slot {
    key: SenderKey,
    cancel: watch::Sender<bool>,
    failed: bool,
}

const FAILED_RETRY_BACKOFF_MS: u64 = 1_000;
const FAILED_RETRY_BACKOFF_CAP_MS: u64 = 60_000;

#[derive(Default)]
struct Slots {
    running: HashMap<FolderId, Slot>,
    closed: bool,
}

pub(super) struct Exchange {
    pub(super) remote: DeviceId,
    pub(super) store: Arc<Store>,
    pub(super) trust: Arc<TrustStore>,
    pub(super) folders: Arc<dyn FolderExchange>,
    pub(super) writer: FrameWriter,
    send_lock: TokioMutex<()>,
    ours: TokioMutex<HashMap<FolderId, Ours>>,
    theirs: StdMutex<HashMap<FolderId, Theirs>>,
    slots: StdMutex<Slots>,
    failed_retries: StdMutex<HashMap<FolderId, u64>>,
    wake: Notify,
    peer_updates: watch::Sender<u64>,
    senders_live: Arc<AtomicUsize>,
}

pub(super) struct ExchangeArgs {
    pub(super) remote: DeviceId,
    pub(super) store: Arc<Store>,
    pub(super) trust: Arc<TrustStore>,
    pub(super) folders: Arc<dyn FolderExchange>,
    pub(super) writer: FrameWriter,
    pub(super) advertised: Vec<FolderState>,
    pub(super) senders_live: Arc<AtomicUsize>,
}

struct LiveGuard(Arc<AtomicUsize>);

impl Drop for LiveGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn active(entry: &FolderState) -> bool {
    entry.shared && !entry.paused
}

enum SenderExit {
    Cancelled,
    Stale,
    Failed,
}

impl Exchange {
    pub(super) fn new(args: ExchangeArgs) -> Arc<Self> {
        let ours = args
            .advertised
            .into_iter()
            .map(|entry| (entry.folder_id, Ours { entry, serial: 1 }))
            .collect();
        Arc::new(Self {
            remote: args.remote,
            store: args.store,
            trust: args.trust,
            folders: args.folders,
            writer: args.writer,
            send_lock: TokioMutex::new(()),
            ours: TokioMutex::new(ours),
            theirs: StdMutex::new(HashMap::new()),
            slots: StdMutex::new(Slots::default()),
            failed_retries: StdMutex::new(HashMap::new()),
            wake: Notify::new(),
            peer_updates: watch::channel(0).0,
            senders_live: args.senders_live,
        })
    }

    pub(super) fn peer_entry(&self, entry: FolderState) -> bool {
        let folder = entry.folder_id;
        let mut first = false;
        let displaced = {
            let mut theirs = self.theirs.locked();
            match theirs.get_mut(&folder) {
                None => {
                    first = entry.shared;
                    theirs.insert(folder, Theirs { entry, serial: 1 });
                    false
                }
                Some(known) if entry.restart => {
                    known.serial += 1;
                    known.entry = entry;
                    true
                }
                Some(known) => {
                    known.entry.vouches = entry.vouches;
                    false
                }
            }
        };
        if displaced && let Some(slot) = self.slots.locked().running.remove(&folder) {
            slot.cancel.send_replace(true);
        }
        self.wake.notify_one();
        self.peer_updates.send_modify(|version| *version += 1);
        first
    }

    pub(super) fn peer_updates(&self) -> watch::Receiver<u64> {
        self.peer_updates.subscribe()
    }

    pub(super) fn peer_active(&self, folder: FolderId) -> Option<u64> {
        self.theirs
            .locked()
            .get(&folder)
            .filter(|theirs| active(&theirs.entry))
            .map(|theirs| theirs.serial)
    }

    pub(super) fn theirs_entries(&self) -> Vec<(FolderId, FolderState)> {
        self.theirs
            .locked()
            .iter()
            .map(|(folder, theirs)| (*folder, theirs.entry.clone()))
            .collect()
    }

    pub(super) fn peer_shares(&self, folder: FolderId) -> bool {
        self.theirs
            .locked()
            .get(&folder)
            .is_some_and(|theirs| theirs.entry.shared)
    }

    pub(super) fn peer_folder_count(&self) -> usize {
        self.theirs.locked().len()
    }

    pub(super) fn cancel_senders(&self) {
        let mut slots = self.slots.locked();
        slots.closed = true;
        for (_, slot) in slots.running.drain() {
            slot.cancel.send_replace(true);
        }
    }

    async fn announce(&self, folder: FolderId, check_vouches: bool) -> Option<(bool, u64)> {
        let mut ours = self.ours.lock().await;
        if let Some(published) = self.folders.published(&self.remote, folder) {
            match ours.get_mut(&folder) {
                None if published.shared => {
                    let entry = self.folders.entry(&self.remote, folder).await?;
                    self.send_entry(entry.clone()).await?;
                    ours.insert(folder, Ours { entry, serial: 1 });
                }
                None => {}
                Some(last) => {
                    let changed = published.shared != last.entry.shared
                        || published.paused != last.entry.paused
                        || published.epoch != last.entry.epoch;
                    if changed {
                        let mut entry = if published.shared {
                            self.folders.entry(&self.remote, folder).await?
                        } else {
                            FolderState {
                                shared: false,
                                paused: published.paused,
                                epoch: published.epoch,
                                progress: None,
                                vouches: Vec::new(),
                                ..last.entry.clone()
                            }
                        };
                        entry.restart = true;
                        self.send_entry(entry.clone()).await?;
                        if active(&entry) && !active(&last.entry) {
                            last.serial += 1;
                        }
                        last.entry = entry;
                    } else if check_vouches && published.shared {
                        let mut entry = self.folders.entry(&self.remote, folder).await?;
                        if entry.vouches != last.entry.vouches {
                            last.entry.vouches = entry.vouches.clone();
                            entry.restart = false;
                            self.send_entry(entry).await?;
                        }
                    }
                }
            }
        }
        ours.get(&folder)
            .map(|ours| (active(&ours.entry), ours.serial))
    }

    async fn send_entry(&self, entry: FolderState) -> Option<()> {
        let frame = Folders {
            folders: vec![entry],
            more: false,
            partial: true,
        };
        self.writer.send(TAG_FOLDERS, &frame).await.ok()
    }

    pub(super) async fn run(self: Arc<Self>) {
        let mut folder_changes = self.folders.changes();
        let mut trust_changes = self.trust.changes();
        let mut check_vouches = false;
        loop {
            if let Some(changes) = folder_changes.as_mut() {
                changes.borrow_and_update();
            }
            self.reconcile(check_vouches).await;
            check_vouches = false;
            tokio::select! {
                changed = next_change(folder_changes.as_mut()) => {
                    if !changed {
                        folder_changes = None;
                    }
                }
                changed = trust_changes.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    check_vouches = true;
                }
                _ = self.wake.notified() => {}
            }
        }
    }

    async fn reconcile(self: &Arc<Self>, check_vouches: bool) {
        let mut ids: BTreeSet<FolderId> = self
            .folders
            .shared_folders(&self.remote)
            .into_iter()
            .collect();
        ids.extend(self.ours.lock().await.keys().copied());
        for folder in ids {
            let ours = self.announce(folder, check_vouches).await;
            let theirs = self.theirs.locked().get(&folder).cloned();
            let wanted = match (ours, theirs) {
                (Some((true, serial)), Some(theirs))
                    if active(&theirs.entry) && self.folders.shared(&self.remote, folder) =>
                {
                    Some((serial, theirs))
                }
                _ => None,
            };
            let Some((serial, theirs)) = wanted else {
                if let Some(slot) = self.slots.locked().running.remove(&folder) {
                    slot.cancel.send_replace(true);
                }
                continue;
            };
            let mut key = SenderKey {
                ours: serial,
                theirs: theirs.serial,
                index_id: self.published_index(folder),
            };
            if self.is_running(folder, key) {
                continue;
            }
            let Some(index_id) = self.settle_claim(folder, &theirs.entry).await else {
                continue;
            };
            key.index_id = self.published_index(folder);
            self.start_sender(folder, key, index_id, theirs.entry);
        }
    }

    fn published_index(&self, folder: FolderId) -> Option<u64> {
        self.folders
            .published(&self.remote, folder)
            .map(|published| published.index_id)
    }

    fn is_running(&self, folder: FolderId, key: SenderKey) -> bool {
        self.slots
            .locked()
            .running
            .get(&folder)
            .is_some_and(|slot| slot.key == key)
    }

    async fn settle_claim(&self, folder: FolderId, theirs: &FolderState) -> Option<u64> {
        let stored = match self.store.folder_index_id(folder).await {
            Ok(Some(index_id)) => index_id,
            Ok(None) => self.ours.lock().await.get(&folder)?.entry.index_id,
            Err(e) => {
                tracing::warn!("could not read index_id of folder {folder}: {e}");
                return None;
            }
        };
        let Some((claimed_id, claimed_seq)) = theirs.progress else {
            return Some(stored);
        };
        if claimed_id != stored {
            return Some(stored);
        }
        let unsent = match self.store.index_sent(folder, &self.remote).await {
            Ok(Some((sent_id, sent_seq))) if sent_id == stored => claimed_seq > sent_seq,
            Ok(_) => claimed_seq > 0,
            Err(e) => {
                tracing::warn!("could not read index_sent of folder {folder}: {e}");
                return None;
            }
        };
        if !unsent {
            return Some(stored);
        }
        match self.store.rotate_index_id(folder).await {
            Ok(index_id) => {
                self.folders.index_rotated(folder).await;
                Some(index_id)
            }
            Err(e) => {
                tracing::warn!("failed to rotate index_id for folder {folder}: {e}");
                None
            }
        }
    }

    fn start_sender(
        self: &Arc<Self>,
        folder: FolderId,
        key: SenderKey,
        index_id: u64,
        peer_entry: FolderState,
    ) {
        let (cancel, cancelled) = watch::channel(false);
        let mut slots = self.slots.locked();
        if slots.closed {
            return;
        }
        if let Some(old) = slots.running.insert(
            folder,
            Slot {
                key,
                cancel,
                failed: false,
            },
        ) {
            old.cancel.send_replace(true);
        }
        self.senders_live.fetch_add(1, Ordering::SeqCst);
        let guard = LiveGuard(self.senders_live.clone());
        let exchange = self.clone();
        tokio::spawn(async move {
            let _guard = guard;
            let exit = exchange
                .send_index(folder, key, index_id, peer_entry, cancelled.clone())
                .await;
            match exit {
                SenderExit::Stale => {
                    exchange.failed_retries.locked().remove(&folder);
                }
                SenderExit::Failed if !*cancelled.borrow() => {
                    exchange.schedule_failed_retry(folder, key).await;
                }
                _ => {}
            }
        });
    }

    async fn schedule_failed_retry(self: &Arc<Self>, folder: FolderId, key: SenderKey) {
        if let Some(slot) = self
            .slots
            .locked()
            .running
            .get_mut(&folder)
            .filter(|slot| slot.key == key)
        {
            slot.failed = true;
        }
        if self.failed_retries.locked().contains_key(&folder) {
            return;
        }
        self.failed_retries
            .locked()
            .insert(folder, FAILED_RETRY_BACKOFF_MS);
        let exchange = self.clone();
        tokio::spawn(exchange.failed_retry_loop(folder, key));
    }

    async fn failed_retry_loop(self: Arc<Self>, folder: FolderId, key: SenderKey) {
        loop {
            let backoff = match self.failed_retries.locked().get(&folder) {
                Some(backoff) => *backoff,
                None => return,
            };
            tokio::time::sleep(Duration::from_millis(backoff)).await;
            let removed = {
                let mut slots = self.slots.locked();
                match slots.running.get(&folder) {
                    Some(slot) if slot.key == key && slot.failed => {
                        slots.running.remove(&folder);
                        true
                    }
                    _ => false,
                }
            };
            if !removed {
                self.failed_retries.locked().remove(&folder);
                return;
            }
            self.wake.notify_one();
            if let Some(backoff) = self.failed_retries.locked().get_mut(&folder) {
                *backoff = (*backoff * 2).min(FAILED_RETRY_BACKOFF_CAP_MS);
            }
        }
    }

    async fn send_index(
        &self,
        folder: FolderId,
        key: SenderKey,
        index_id: u64,
        peer_entry: FolderState,
        cancelled: watch::Receiver<bool>,
    ) -> SenderExit {
        let exit = self
            .send_index_loop(folder, key, index_id, peer_entry, cancelled.clone())
            .await;
        let removed = {
            let mut slots = self.slots.locked();
            if *cancelled.borrow() || !matches!(exit, SenderExit::Stale) {
                false
            } else {
                match slots.running.get(&folder) {
                    Some(slot) if slot.key == key => slots.running.remove(&folder).is_some(),
                    _ => false,
                }
            }
        };
        if removed {
            self.wake.notify_one();
        }
        exit
    }

    async fn send_index_loop(
        &self,
        folder: FolderId,
        key: SenderKey,
        index_id: u64,
        mut peer_entry: FolderState,
        mut cancelled: watch::Receiver<bool>,
    ) -> SenderExit {
        let mut changes = self.folders.changes();
        let mut incremental = peer_entry
            .progress
            .is_some_and(|(claimed, _)| claimed == index_id);
        loop {
            if *cancelled.borrow_and_update() {
                return SenderExit::Cancelled;
            }
            if let Some(changes) = changes.as_mut() {
                changes.borrow_and_update();
            }
            let mut batches = self
                .folders
                .outbound(&self.remote, &peer_entry, incremental)
                .await;
            let mut last_sent = None;
            loop {
                let batch = tokio::select! {
                    batch = batches.recv() => batch,
                    _ = cancelled.wait_for(|cancelled| *cancelled) => return SenderExit::Cancelled,
                };
                let Some(mut batch) = batch else {
                    break;
                };
                if self.announce(folder, false).await != Some((true, key.ours))
                    || self.published_index(folder) != key.index_id
                {
                    return SenderExit::Stale;
                }
                batch.epoch = peer_entry.epoch;
                let sent = (batch.index_id, batch.last_seq);
                let tag = if incremental {
                    TAG_INDEX_UPDATE
                } else {
                    TAG_INDEX
                };
                if let Err(e) = self
                    .send_records_then_batch(&mut cancelled, folder, tag, batch)
                    .await
                {
                    tracing::warn!("sending index for folder {folder} failed: {e}");
                    return SenderExit::Failed;
                }
                last_sent = Some(sent);
            }
            if let Some(sent) = last_sent {
                peer_entry.progress = Some(sent);
                incremental = true;
            }
            let Some(changes) = changes.as_mut() else {
                return SenderExit::Failed;
            };
            let mut waited = false;
            loop {
                if *cancelled.borrow_and_update() {
                    return SenderExit::Cancelled;
                }
                let Some(published) = self.folders.published(&self.remote, folder) else {
                    if changes.changed().await.is_err() {
                        return SenderExit::Failed;
                    }
                    waited = true;
                    continue;
                };
                if Some(published.index_id) != key.index_id {
                    return SenderExit::Stale;
                }
                let behind = match (last_sent, peer_entry.progress) {
                    (Some(_), Some((_, seq))) => published.max_seq > seq,
                    _ => waited,
                };
                if !published.paused && published.shared && behind {
                    break;
                }
                tokio::select! {
                    changed = changes.changed() => {
                        if changed.is_err() {
                            return SenderExit::Failed;
                        }
                        waited = true;
                    }
                    _ = cancelled.wait_for(|cancelled| *cancelled) => {
                        return SenderExit::Cancelled;
                    }
                }
            }
        }
    }

    async fn send_records_then_batch(
        &self,
        cancelled: &mut watch::Receiver<bool>,
        folder: FolderId,
        tag: u8,
        batch: IndexBatch,
    ) -> Result<(), String> {
        let _records_first = self.send_lock.lock().await;
        if *cancelled.borrow_and_update() {
            return Ok(());
        }
        let current_id = self.store.records_id();
        let above = match self.store.records_sent(&self.remote).await.unwrap_or(None) {
            Some((records_id, rseq)) if records_id == current_id => rseq,
            _ => 0,
        };
        let records = self
            .store
            .records_for_send(above)
            .await
            .map_err(|e| format!("could not read replica records: {e}"))?;
        for chunk in records.chunks(MAX_RECORDS_PER_FRAME) {
            let last_rseq = chunk.last().map(|(_, rseq)| *rseq).unwrap_or(0);
            let frame = Replicas {
                records_id: current_id,
                records: chunk.iter().map(|(record, _)| *record).collect(),
                last_rseq,
            };
            self.store
                .mark_records_sent(&self.remote, current_id, last_rseq)
                .await
                .map_err(|e| format!("failed to record records_sent: {e}"))?;
            self.writer
                .send(TAG_REPLICAS, &frame)
                .await
                .map_err(|e| format!("record frame: {e}"))?;
        }
        if *cancelled.borrow_and_update() {
            return Ok(());
        }
        self.store
            .mark_index_sent(folder, &self.remote, batch.index_id, batch.last_seq)
            .await
            .map_err(|e| format!("failed to record index_sent: {e}"))?;
        self.writer
            .send(tag, &batch)
            .await
            .map_err(|e| format!("batch frame: {e}"))
    }
}

async fn next_change(changes: Option<&mut watch::Receiver<u64>>) -> bool {
    match changes {
        Some(changes) => changes.changed().await.is_ok(),
        None => std::future::pending().await,
    }
}
