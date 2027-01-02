use crate::folder::FolderRegistry;
use crate::git::GitCapability;
use crate::git::service::{
    Backoff, FOLLOW_GRACE, GitDeps, GitService, LOCK_RETRY_DELAYS, NEEDS_POLL, WorktreeHost,
    current_binary, socket_path,
};
use crate::identity::TrustStore;
use crate::model::DeviceId;
use crate::net::git_port::GitPeer;
use crate::store::Store;
use crate::util::dirs::SyncheDirs;
use std::sync::Arc;

pub(super) struct GitTransport {
    service: Option<Arc<GitService>>,
    capability: GitCapability,
}

impl GitTransport {
    pub(super) fn start(
        dirs: &SyncheDirs,
        device: DeviceId,
        capability: GitCapability,
        registry: &Arc<FolderRegistry>,
        store: &Arc<Store>,
        trust: &Arc<TrustStore>,
        host: Arc<dyn WorktreeHost>,
    ) -> Self {
        if !capability.supported() {
            return Self {
                service: None,
                capability,
            };
        }
        let started = std::path::absolute(dirs.data_dir()).and_then(|data_dir| {
            GitService::start(GitDeps {
                device,
                registry: registry.clone(),
                store: store.clone(),
                trust: trust.clone(),
                capability,
                bin_dir: data_dir.join("bin"),
                socket: socket_path(&data_dir),
                helper: current_binary()?,
                env: Vec::new(),
                backoff: Backoff::DEFAULT,
                grace: FOLLOW_GRACE,
                needs_poll: NEEDS_POLL,
                lock_retries: LOCK_RETRY_DELAYS.to_vec(),
                host: Some(host),
            })
        });
        match started {
            Ok(service) => Self {
                service: Some(service),
                capability,
            },
            Err(error) => {
                tracing::warn!("git transport is off: {error}");
                Self {
                    service: None,
                    capability: GitCapability::Missing(
                        "the git transport could not start, see the log",
                    ),
                }
            }
        }
    }

    pub(super) fn capability(&self) -> GitCapability {
        self.capability
    }

    pub(super) fn peer(&self) -> Option<Arc<dyn GitPeer>> {
        self.service
            .clone()
            .map(|service| service as Arc<dyn GitPeer>)
    }

    pub(super) async fn shutdown(&self) {
        if let Some(service) = &self.service {
            service.shutdown().await;
        }
    }
}
