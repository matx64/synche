use crate::folder::FolderRegistry;
use crate::git::GitCapability;
use crate::identity::TrustStore;
use crate::net::git_port::GitPeer;
use crate::store::Store;
use crate::util::dirs::SyncheDirs;
use std::sync::Arc;

pub(super) struct GitTransport {
    #[cfg(unix)]
    service: Option<Arc<crate::git::service::GitService>>,
}

#[cfg(unix)]
impl GitTransport {
    pub(super) fn start(
        dirs: &SyncheDirs,
        device: crate::model::DeviceId,
        capability: GitCapability,
        registry: &Arc<FolderRegistry>,
        store: &Arc<Store>,
        trust: &Arc<TrustStore>,
    ) -> Self {
        use crate::git::service::{Backoff, GitDeps, GitService, socket_path};
        if !capability.supported() {
            return Self { service: None };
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
                grace: crate::git::service::FOLLOW_GRACE,
                needs_poll: crate::git::service::NEEDS_POLL,
                status_interval: crate::git::service::STATUS_INTERVAL,
                lock_retries: crate::git::service::LOCK_RETRY_DELAYS.to_vec(),
            })
        });
        let service = match started {
            Ok(service) => Some(service),
            Err(error) => {
                tracing::warn!("git transport is off: {error}");
                None
            }
        };
        Self { service }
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

#[cfg(unix)]
fn current_binary() -> std::io::Result<std::path::PathBuf> {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    let path = std::env::current_exe()?;
    Ok(
        match path.as_os_str().as_bytes().strip_suffix(b" (deleted)") {
            Some(kept) => std::ffi::OsString::from_vec(kept.to_vec()).into(),
            None => path,
        },
    )
}

#[cfg(not(unix))]
impl GitTransport {
    pub(super) fn start(
        _: &SyncheDirs,
        _: GitCapability,
        _: &Arc<FolderRegistry>,
        _: &Arc<Store>,
        _: &Arc<TrustStore>,
    ) -> Self {
        Self {}
    }

    pub(super) fn peer(&self) -> Option<Arc<dyn GitPeer>> {
        None
    }

    pub(super) async fn shutdown(&self) {}
}
