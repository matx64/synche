use super::SupDeps;
use crate::folder::WorktreeView;
use crate::folder::activity::Direction;
use crate::folder::serve::Offers;
use crate::http::api::{devices_view, path_kind};
use crate::http::{RepoDivergence, RepoPeer, RepoWorktree, SseEvent};
use crate::identity::now_unix_ms;
use crate::model::DeviceId;
use crate::net::session_types::CloseSignal;
use crate::util::paths::{device_id_text, short_id};
use crate::util::sync::MutexExt;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

pub const OBSERVER_TICK_MS: u64 = 1_000;
pub const CONFLICT_TICKS: u32 = 5;
const ACTIVITY_PATHS: usize = 5;

pub(super) async fn observe(
    deps: SupDeps,
    offers: Arc<Offers>,
    events: tokio::sync::broadcast::Sender<SseEvent>,
    book: crate::discovery::SharedBook,
    shutdown: CloseSignal,
) {
    let mut live: HashSet<DeviceId> = HashSet::new();
    let mut errors: HashMap<DeviceId, String> = HashMap::new();
    let mut discovered: HashSet<DeviceId> = HashSet::new();
    let mut devices = serde_json::Value::Null;
    let mut pending: HashSet<DeviceId> = HashSet::new();
    let mut offered: HashSet<u128> = HashSet::new();
    let mut folder_state: HashMap<u128, (String, u64, Option<String>)> = HashMap::new();
    let mut folder_activity: HashMap<u128, (u64, u64)> = HashMap::new();
    let mut folder_errors: HashMap<u128, Vec<String>> = HashMap::new();
    let mut conflicts: HashMap<u128, Vec<String>> = HashMap::new();
    let mut repo_divergences: HashMap<u128, BTreeMap<String, Vec<RepoDivergence>>> = HashMap::new();
    let mut repo_worktrees: HashMap<u128, BTreeMap<String, Vec<RepoWorktree>>> = HashMap::new();
    let mut repo_status: HashMap<u128, BTreeMap<String, RepoSnapshot>> = HashMap::new();
    let mut tick: u32 = 0;
    let git_status = deps.registry.git_status_changes();
    let mut ticks = tokio::time::interval(Duration::from_millis(OBSERVER_TICK_MS));
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticks.reset();
    loop {
        tokio::select! {
            _ = ticks.tick() => {}
            () = git_status.notified() => {
                for ctx in deps.registry.all() {
                    update_repo_events(
                        &deps,
                        ctx.spec.folder_id,
                        ctx.clone(),
                        &mut repo_divergences,
                        &mut repo_worktrees,
                        &mut repo_status,
                        &events,
                    );
                }
                continue;
            }
            _ = shutdown.wait() => return,
        }
        tick = tick.wrapping_add(1);
        let now = now_unix_ms();
        let connected: HashSet<DeviceId> = deps
            .sessions
            .live_keys()
            .into_iter()
            .filter(|device| !deps.sessions.is_awaiting_accept(device))
            .collect();
        for device in connected.difference(&live) {
            let candidates = book.locked().candidates(device, now);
            let _ = events
                .send(SseEvent::DeviceConnected {
                    device: device_id_text(*device),
                    path: path_kind(&candidates),
                })
                .ok();
        }
        for device in live.difference(&connected) {
            let _ = events
                .send(SseEvent::DeviceDisconnected {
                    device: device_id_text(*device),
                })
                .ok();
        }
        live = connected;
        let mut watched: HashSet<DeviceId> =
            deps.trust.devices().into_iter().map(|(id, _)| id).collect();
        watched.extend(live.iter().copied());
        for device in watched {
            let Some(error) = deps.sessions.error(&device) else {
                continue;
            };
            if errors.get(&device).is_some_and(|seen| *seen == error) {
                continue;
            }
            errors.insert(device, error.clone());
            let _ = events
                .send(SseEvent::DeviceError {
                    device: device_id_text(device),
                    error,
                })
                .ok();
        }
        let requested = deps.trust.pending_requests().await;
        let requests: HashSet<DeviceId> = requested.iter().map(|request| request.key).collect();
        for request in requested {
            if pending.contains(&request.key) {
                continue;
            }
            let _ = events
                .send(SseEvent::PairingRequested {
                    device: device_id_text(request.key),
                    name: request.name,
                    short: short_id(request.key.as_bytes()),
                })
                .ok();
        }
        for device in pending.difference(&requests) {
            let _ = events
                .send(SseEvent::PairingResolved {
                    device: device_id_text(*device),
                })
                .ok();
        }
        pending = requests;
        let nearby = book.locked().lan_peers();
        for peer in nearby {
            if !discovered.insert(peer.id)
                || deps.trust.is_trusted(&peer.id)
                || pending.contains(&peer.id)
            {
                continue;
            }
            let _ = events
                .send(SseEvent::DeviceDiscovered {
                    device: device_id_text(peer.id),
                    name: peer.name,
                })
                .ok();
        }
        let devices_now = devices_view(&deps.trust, &deps.sessions, &book, now).await;
        if devices != devices_now {
            devices = devices_now;
            let _ = events.send(SseEvent::DevicesChanged {}).ok();
        }
        let offers_now = offers.list();
        offered.retain(|id| offers_now.iter().any(|offer| offer.folder_id == *id));
        for offer in offers_now {
            if offered.insert(offer.folder_id) {
                let _ = events
                    .send(SseEvent::FolderOffered {
                        folder: format!("{:x}", offer.folder_id),
                        name: offer.name_hint,
                        from: device_id_text(offer.from),
                    })
                    .ok();
            }
        }
        for ctx in deps.registry.all() {
            let id = ctx.spec.folder_id;
            let status = ctx.status();
            let warning = ctx.warning();
            let key = (
                status.state.kind_text().to_string(),
                status.epoch,
                warning.clone(),
            );
            if folder_state.get(&id) != Some(&key) {
                let counts = deps.store.folder_counts(id).await.unwrap_or_default();
                let reason = status.state.paused_reason().map(str::to_string);
                let _ = events
                    .send(SseEvent::FolderStateChanged {
                        folder: format!("{id:x}"),
                        state: key.0.clone(),
                        items: counts.items,
                        needs: counts.needs,
                        errors: counts.errors,
                        reason,
                        warning,
                    })
                    .ok();
                folder_state.insert(id, key);
            }
            if let Ok(counts) = deps.store.folder_counts(id).await {
                let activity = ctx.activity.view();
                let key = (activity.revision, counts.pending);
                if folder_activity.insert(id, key) != Some(key) {
                    let pulls: Vec<String> = activity
                        .active
                        .into_iter()
                        .filter(|transfer| transfer.direction == Direction::Received)
                        .map(|transfer| transfer.path)
                        .collect();
                    let _ = events
                        .send(SseEvent::FolderActivity {
                            folder: format!("{id:x}"),
                            pulls: pulls.len() as u32,
                            paths: pulls.into_iter().take(ACTIVITY_PATHS).collect(),
                            pending: counts.pending,
                        })
                        .ok();
                }
            }
            let errors_now: Vec<String> = deps
                .store
                .item_errors_for_folder(id)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|row| format!("{}: {}", row.path.as_str(), row.error))
                .collect();
            let previous = folder_errors.entry(id).or_default();
            for error in errors_now.iter() {
                if previous.contains(error) {
                    continue;
                }
                let (path, detail) = error.split_once(": ").unwrap_or((error.as_str(), ""));
                let _ = events
                    .send(SseEvent::ItemFailed {
                        folder: format!("{id:x}"),
                        path: path.to_string(),
                        error: detail.to_string(),
                    })
                    .ok();
            }
            *previous = errors_now;
            update_repo_events(
                &deps,
                id,
                ctx.clone(),
                &mut repo_divergences,
                &mut repo_worktrees,
                &mut repo_status,
                &events,
            );
            if tick.is_multiple_of(CONFLICT_TICKS) {
                update_conflict_events(&deps, id, &mut conflicts, &events).await;
            }
        }
    }
}

async fn update_conflict_events(
    deps: &SupDeps,
    folder: u128,
    conflicts: &mut HashMap<u128, Vec<String>>,
    events: &tokio::sync::broadcast::Sender<SseEvent>,
) {
    let copies: Vec<String> = deps
        .store
        .conflict_rows(folder)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|row| row.file.path.is_conflict_file())
        .map(|row| {
            let origin = row
                .file
                .path
                .conflict_origin()
                .map(|origin| origin.as_str().to_string())
                .unwrap_or_else(|| row.file.path.as_str().to_string());
            format!("{}\u{1}{}", row.file.path.as_str(), origin)
        })
        .collect();
    let known = conflicts.entry(folder).or_default();
    for copy in copies.iter() {
        if known.contains(copy) {
            continue;
        }
        let (copy_path, origin) = copy.split_once('\u{1}').unwrap_or((copy.as_str(), ""));
        let _ = events
            .send(SseEvent::ConflictDetected {
                folder: format!("{folder:x}"),
                copy_path: copy_path.to_string(),
                origin_path: origin.to_string(),
            })
            .ok();
    }
    for copy in known.iter() {
        if copies.contains(copy) {
            continue;
        }
        let (copy_path, origin) = copy.split_once('\u{1}').unwrap_or((copy.as_str(), ""));
        let _ = events
            .send(SseEvent::ConflictResolved {
                folder: format!("{folder:x}"),
                copy_path: copy_path.to_string(),
                origin_path: origin.to_string(),
            })
            .ok();
    }
    *known = copies;
}

fn place(repo: &str) -> String {
    if repo.is_empty() {
        ".".to_string()
    } else {
        repo.to_string()
    }
}

fn update_repo_events(
    deps: &SupDeps,
    folder: u128,
    ctx: Arc<crate::folder::FolderCtx>,
    divergences: &mut HashMap<u128, BTreeMap<String, Vec<RepoDivergence>>>,
    worktrees: &mut HashMap<u128, BTreeMap<String, Vec<RepoWorktree>>>,
    status: &mut HashMap<u128, BTreeMap<String, RepoSnapshot>>,
    events: &tokio::sync::broadcast::Sender<SseEvent>,
) {
    let mut current: BTreeMap<String, Vec<RepoDivergence>> = BTreeMap::new();
    for (repo, per_device) in ctx.git_divergences() {
        let mut rows: Vec<RepoDivergence> = Vec::new();
        for (device, rows_of) in per_device {
            for row in rows_of {
                rows.push(RepoDivergence {
                    branch: row.branch,
                    device: device_id_text(device),
                    name: deps.trust.device_name(&device),
                    ahead: row.ahead,
                    behind: row.behind,
                });
            }
        }
        rows.sort_by(|a, b| (&a.branch, &a.device).cmp(&(&b.branch, &b.device)));
        current.insert(repo, rows);
    }
    let mut current_worktrees: BTreeMap<String, Vec<RepoWorktree>> = BTreeMap::new();
    for (repo, views) in ctx.git_worktrees() {
        let rows: Vec<RepoWorktree> = views
            .into_iter()
            .map(|view| RepoWorktree::of(&view))
            .collect();
        if !rows.is_empty() {
            current_worktrees.insert(repo, rows);
        }
    }
    let mut current_status: BTreeMap<String, RepoSnapshot> = BTreeMap::new();
    for (repo, snapshot) in ctx.git_status() {
        let peers: Vec<RepoPeer> = snapshot
            .peers
            .iter()
            .map(|peer| RepoPeer {
                device: device_id_text(peer.device),
                name: deps.trust.device_name(&peer.device),
                ahead: peer.ahead,
                behind: peer.behind,
            })
            .collect();
        current_status.insert(
            repo,
            RepoSnapshot {
                head: (!snapshot.head.is_empty()).then_some(snapshot.head),
                dirty: snapshot.dirty,
                peers,
            },
        );
    }
    let known = divergences.entry(folder).or_default();
    let known_worktrees = worktrees.entry(folder).or_default();
    let known_status = status.entry(folder).or_default();
    let touched: std::collections::BTreeSet<&String> = known
        .keys()
        .chain(current.keys())
        .chain(known_worktrees.keys())
        .chain(current_worktrees.keys())
        .chain(known_status.keys())
        .chain(current_status.keys())
        .collect();
    for repo in touched {
        let diverged_unchanged = known.get(repo) == current.get(repo);
        let worktrees_unchanged = known_worktrees.get(repo) == current_worktrees.get(repo);
        let status_unchanged = known_status.get(repo) == current_status.get(repo);
        if diverged_unchanged && worktrees_unchanged && status_unchanged {
            continue;
        }
        let snapshot = current_status.get(repo);
        let _ = events
            .send(SseEvent::RepoStateChanged {
                folder: format!("{folder:x}"),
                repo: place(repo),
                head: snapshot.and_then(|status| status.head.clone()),
                dirty: snapshot.and_then(|status| status.dirty),
                peers: snapshot
                    .map(|status| status.peers.clone())
                    .unwrap_or_default(),
                diverged: current.get(repo).cloned().unwrap_or_default(),
                worktrees: current_worktrees.get(repo).cloned().unwrap_or_default(),
            })
            .ok();
    }
    *known = current;
    *known_worktrees = current_worktrees;
    *known_status = current_status;
}

#[derive(PartialEq, Eq)]
struct RepoSnapshot {
    head: Option<String>,
    dirty: Option<bool>,
    peers: Vec<RepoPeer>,
}

impl RepoWorktree {
    fn of(view: &WorktreeView) -> RepoWorktree {
        RepoWorktree {
            path: view.path.clone(),
            head: view.head.clone(),
            state: view.state.kind_text().to_string(),
            note: view.note.clone(),
        }
    }
}

pub fn folder_state_text(state: &crate::folder::FolderStateKind) -> String {
    let kind = state.kind_text();
    match state {
        crate::folder::FolderStateKind::Paused(reason) => format!("{kind}: {reason}"),
        _ => kind.to_string(),
    }
}
