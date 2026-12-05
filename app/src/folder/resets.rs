use super::actor::FolderActor;
use super::serve::resync_peer;
use crate::folder::RESET_DEBOUNCE_MS;

pub(crate) const RESET_TRUST: &str = "trust change";
pub(crate) const RESET_RECORDS: &str = "records arrived";
pub(crate) const RESET_IGNORE: &str = "ignore set shrank";

#[derive(Default)]
pub(crate) struct ResetWatch {
    last_trust: Option<u64>,
    last_vouches: Option<u64>,
    pending: Option<(&'static str, tokio::time::Instant)>,
}

impl ResetWatch {
    pub(crate) fn arm(&mut self, reason: &'static str) {
        if self.pending.is_none() {
            self.pending = Some((reason, tokio::time::Instant::now()));
        }
    }

    pub(crate) fn fire_due(&mut self) -> Option<&'static str> {
        let (reason, at) = self.pending?;
        if at.elapsed().as_millis() as u64 >= RESET_DEBOUNCE_MS {
            self.pending = None;
            return Some(reason);
        }
        None
    }
}

impl FolderActor {
    pub(crate) async fn check_resets(&mut self) {
        let trust_rev = self.trust.revision();
        let vouch_ver = self.store.vouches_version().await.unwrap_or(0);
        if self.reset_watch.last_trust == Some(trust_rev)
            && self.reset_watch.last_vouches == Some(vouch_ver)
        {
            self.fire_pending_reset().await;
            return;
        }
        let first_evaluation = self.reset_watch.last_trust.is_none();
        let warranted = self.reset_warranted().await;
        let resync_now = self.log_names_accepted_missing_key().await;
        if !first_evaluation && let Err(e) = self.store.clear_resync_lacks().await {
            tracing::warn!("could not clear resend marks: {e}");
        }
        if resync_now {
            self.perform_reset(RESET_TRUST).await;
            for peer in self.ctx.peers() {
                resync_peer(&self.store, &self.registry, &peer, trust_rev).await;
            }
        } else if warranted {
            self.reset_watch.arm(RESET_TRUST);
        }
        self.reset_watch.last_trust = Some(trust_rev);
        self.reset_watch.last_vouches = Some(vouch_ver);
        self.fire_pending_reset().await;
    }

    async fn log_names_accepted_missing_key(&self) -> bool {
        let Ok(flagged) = self.store.records_missing_keys().await else {
            return false;
        };
        if flagged.is_empty() {
            return false;
        }
        let Ok(log) = self.store.h2_rejections(self.folder_id()).await else {
            return false;
        };
        let mut named = false;
        for (replica, device) in &log {
            if let Some(device) = device {
                if flagged.contains(device) {
                    named = true;
                }
            } else if self.store.record(*replica).await.ok().flatten().is_none() {
                named = true;
            }
        }
        if !named {
            return false;
        }
        for key in &flagged {
            if self.trust.key_accepted(self.folder_id(), key).await {
                return true;
            }
        }
        false
    }

    pub(crate) async fn reset_warranted(&self) -> bool {
        let Ok(row) = self.store.folder_row(self.folder_id()).await else {
            return false;
        };
        let Some(row) = row else {
            return false;
        };
        if row.rejections_overflow {
            return true;
        }
        let Ok(log) = self.store.h2_rejections(self.folder_id()).await else {
            return false;
        };
        if log.is_empty() {
            return false;
        }
        let mut missing_keys = Vec::new();
        for (replica, device) in &log {
            if let Some(device) = device
                && self.trust.key_accepted(self.folder_id(), device).await
            {
                return true;
            }
            if device.is_none() {
                let stored = self.store.record(*replica).await.ok().flatten();
                if stored.is_none() {
                    missing_keys.push(*replica);
                } else {
                    return true;
                }
            }
        }
        if missing_keys.is_empty() {
            return false;
        }
        let Ok(flagged) = self.store.records_missing_keys().await else {
            return false;
        };
        for key in &flagged {
            if self.trust.key_accepted(self.folder_id(), key).await {
                return true;
            }
        }
        false
    }

    async fn fire_pending_reset(&mut self) {
        let Some(reason) = self.reset_watch.fire_due() else {
            return;
        };
        self.perform_reset(reason).await;
    }

    pub(crate) async fn record_reset_revision(&mut self) {
        self.reset_watch.last_trust = Some(self.trust.revision());
        self.reset_watch.last_vouches = Some(self.store.vouches_version().await.unwrap_or(0));
    }

    pub(crate) async fn perform_reset(&mut self, reason: &str) {
        let Ok(mut tx) = self.store.begin_folder_tx(self.folder_id()).await else {
            return;
        };
        if tx.delete_progress().await.is_err() {
            tracing::warn!("folder {} reset transaction failed", self.ctx.spec.name);
            return;
        }
        #[cfg(test)]
        self.hold_at("reset_commit").await;
        if tx.clear_rejections().await.is_err()
            || tx.clear_rejections_overflow().await.is_err()
            || tx.commit().await.is_err()
        {
            tracing::warn!("folder {} reset transaction failed", self.ctx.spec.name);
            return;
        }
        tracing::info!("folder {} reset ({reason})", self.ctx.spec.name);
        self.ctx.bump_epoch();
        self.publish_status();
    }

    pub(crate) async fn handle_records_stored(&mut self, replicas: &[u64]) {
        for replica in replicas {
            let _ = self.store.clear_missing_resync_replica(*replica).await;
        }
        let Ok(log) = self.store.h2_rejections(self.folder_id()).await else {
            return;
        };
        if log.iter().any(|(replica, _)| replicas.contains(replica)) {
            self.reset_watch.arm(RESET_RECORDS);
        }
    }
}
