use super::{SupDeps, folder_state_text};
use crate::folder::activity::Direction;
use crate::folder::links::LinkState;
use crate::folder::{FolderRegistry, Offers};
use crate::identity::TrustStore;
use crate::model::DeviceId;
use crate::net::registry::SessionSet;
use crate::net::session_types::CloseSignal;
use crate::store::{Store, StoreError};
use crate::util::sync::MutexExt;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::broadcast::{self, error::RecvError};
use tokio::sync::watch;

const SETTLE: Duration = Duration::from_millis(200);
const REFRESH: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Tone {
    Sync,
    Muted,
    Danger,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Status {
    pub tone: Tone,
    pub text: String,
    pub requests: usize,
    pub offers: usize,
    pub conflicts: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayView {
    pub url: String,
    pub status: Status,
}

pub fn plural(count: u64, word: &str) -> String {
    let end = if count == 1 { "" } else { "s" };
    format!("{count} {word}{end}")
}

#[derive(Default)]
struct Totals {
    stopped: u64,
    receiving: u64,
    failed: u64,
    waiting: u64,
    sending: u64,
}

impl Totals {
    fn summary(&self, devices: usize, online: usize) -> (Tone, String) {
        if self.stopped > 0 {
            let text = format!("{} stopped", plural(self.stopped, "folder"));
            return (Tone::Danger, text);
        }
        if self.receiving > 0 {
            return (
                Tone::Sync,
                format!("Syncing {}", plural(self.receiving, "file")),
            );
        }
        if self.failed > 0 {
            return (Tone::Danger, plural(self.failed, "failed file"));
        }
        if devices == 0 {
            return (Tone::Muted, "No paired devices".to_string());
        }
        if online == 0 {
            return (Tone::Muted, "Offline".to_string());
        }
        if self.waiting > 0 {
            let text = format!("Waiting for {}", plural(self.waiting, "file"));
            return (Tone::Muted, text);
        }
        if self.sending > 0 {
            return (
                Tone::Sync,
                format!("Sending {}", plural(self.sending, "file")),
            );
        }
        (Tone::Sync, "Up to date".to_string())
    }
}

pub async fn overall(
    store: &Store,
    trust: &TrustStore,
    registry: &FolderRegistry,
    sessions: &SessionSet,
    offers: &Offers,
    crashed: &StdMutex<HashMap<u128, String>>,
) -> Result<Status, StoreError> {
    let devices = trust.devices();
    let online: HashSet<DeviceId> = devices
        .iter()
        .map(|(id, _)| *id)
        .filter(|id| sessions.is_live(id) && !sessions.is_awaiting_accept(id))
        .collect();
    let mut totals = Totals::default();
    let mut conflicts = 0;
    for row in store.all_folders().await? {
        let id = row.folder_id;
        conflicts += store
            .conflict_rows(id)
            .await?
            .iter()
            .filter(|copy| copy.file.path.is_conflict_file())
            .count();
        let link = registry.links().get(id);
        if link.is_some_and(|link| link.state == LinkState::Removed) {
            continue;
        }
        let ctx = registry.get(id);
        let state = ctx
            .as_ref()
            .map_or(row.state, |ctx| folder_state_text(&ctx.status().state));
        let counts = store.folder_counts(id).await?;
        totals.failed += counts.errors;
        totals.waiting += counts.pending;
        if crashed.locked().contains_key(&id)
            || state.starts_with("paused")
            || state.starts_with("error")
        {
            totals.stopped += 1;
            continue;
        }
        let active = ctx
            .map(|ctx| ctx.activity.view().active)
            .unwrap_or_default();
        let (received, sent): (Vec<_>, Vec<_>) = active
            .into_iter()
            .partition(|transfer| transfer.direction == Direction::Received);
        let arriving = counts.pending > 0
            && store
                .shares_for(id)
                .await?
                .iter()
                .any(|device| online.contains(device));
        if !received.is_empty() || arriving {
            totals.receiving += counts.pending.max(received.len() as u64);
        }
        let paths: HashSet<String> = sent.into_iter().map(|transfer| transfer.path).collect();
        totals.sending += paths.len() as u64;
    }
    let (tone, text) = totals.summary(devices.len(), online.len());
    Ok(Status {
        tone,
        text,
        requests: trust.pending_requests().await.len(),
        offers: offers.list().len(),
        conflicts,
    })
}

pub(super) async fn feed_tray(
    deps: SupDeps,
    offers: Arc<Offers>,
    url: String,
    mut events: broadcast::Receiver<crate::http::SseEvent>,
    views: watch::Sender<Option<TrayView>>,
    shutdown: CloseSignal,
) {
    loop {
        let status = overall(
            &deps.store,
            &deps.trust,
            &deps.registry,
            &deps.sessions,
            &offers,
            &deps.crashed,
        )
        .await;
        match status {
            Ok(status) => {
                let view = Some(TrayView {
                    url: url.clone(),
                    status,
                });
                views.send_if_modified(|shown| {
                    let changed = *shown != view;
                    *shown = view;
                    changed
                });
            }
            Err(e) => tracing::warn!("could not read the status for the tray icon: {e}"),
        }
        tokio::select! {
            _ = shutdown.wait() => return,
            _ = views.closed() => return,
            _ = tokio::time::sleep(REFRESH) => {}
            event = events.recv() => {
                if matches!(event, Err(RecvError::Closed)) {
                    return;
                }
                tokio::time::sleep(SETTLE).await;
                events = events.resubscribe();
            }
        }
    }
}
