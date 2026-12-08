use super::SupDeps;
use crate::model::DeviceId;
use crate::net::session_types::CloseSignal;
use crate::store::Store;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::watch;

pub const HEALTHY_RUN_MS: u64 = 10 * 60_000;

pub(super) fn wanted_task(
    deps: SupDeps,
    wanted: watch::Sender<HashSet<DeviceId>>,
    shutdown: CloseSignal,
) {
    tokio::spawn(async move {
        let mut registry_changes = deps.registry.changes();
        let mut trust_changes = deps.trust.changes();
        loop {
            let mut set: HashSet<DeviceId> = HashSet::new();
            for ctx in deps.registry.all() {
                for peer in ctx.peers() {
                    if deps.trust.is_trusted(&peer) {
                        set.insert(peer);
                    }
                }
            }
            wanted.send_if_modified(|current| {
                if *current == set {
                    false
                } else {
                    *current = set;
                    true
                }
            });
            tokio::select! {
                changed = registry_changes.changed() => if changed.is_err() { return },
                changed = trust_changes.changed() => if changed.is_err() { return },
                _ = shutdown.wait() => return,
            }
        }
    });
}

pub(super) fn revoked_task(deps: SupDeps, shutdown: CloseSignal) {
    tokio::spawn(async move {
        let mut known = deps.trust.revoked_keys();
        for key in &known {
            deps.sessions.note_revoked(key);
        }
        let mut trust_changes = deps.trust.changes();
        loop {
            tokio::select! {
                changed = trust_changes.changed() => if changed.is_err() { return },
                _ = shutdown.wait() => return,
            }
            let revoked = deps.trust.revoked_keys();
            for key in revoked.difference(&known) {
                tracing::info!("revoked {key}; closing its sessions and shares");
                deps.sessions.note_revoked(key);
                for ctx in deps.registry.all() {
                    if ctx.shared(key) {
                        let _ = deps.store.set_share(ctx.spec.folder_id, *key, false).await;
                        ctx.set_shared(*key, false);
                    }
                    ctx.clear_device_git(*key);
                }
                if let Some(git) = &deps.git_peer {
                    git.forget_peer(key).await;
                }
            }
            for key in known.difference(&revoked) {
                deps.sessions.clear_revoked(key);
            }
            known = revoked;
        }
    });
}

pub(super) fn health_task(store: Arc<Store>, holdoff: Arc<AtomicBool>, shutdown: CloseSignal) {
    let holdoff_ms = store.authoring_hold_off().max(0) as u64;
    tokio::spawn(async move {
        let holdoff_wait = if holdoff_ms > 0 {
            tracing::warn!(
                "the last shutdown was unclean; authoring is held off for another {holdoff_ms}ms"
            );
            Duration::from_millis(holdoff_ms)
        } else {
            Duration::ZERO
        };
        tokio::select! {
            _ = tokio::time::sleep(holdoff_wait) => {}
            _ = shutdown.wait() => return,
        }
        holdoff.store(false, Ordering::SeqCst);
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(HEALTHY_RUN_MS)) => {}
            _ = shutdown.wait() => return,
        }
        if let Err(e) = store.mark_healthy().await {
            tracing::warn!("could not mark the run healthy: {e}");
        }
    });
}
