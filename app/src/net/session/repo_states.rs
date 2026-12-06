use super::FrameWriter;
use crate::model::{DeviceId, FolderId};
use crate::net::codec::TAG_REPO_STATE;
use crate::net::exchange::Exchange;
use crate::net::git_port::GitPeer;
use crate::net::messages::RepoState;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::watch;
use tokio::task::JoinHandle;

pub(super) fn spawn_repo_states(
    git: Arc<dyn GitPeer>,
    exchange: Arc<Exchange>,
    writer: FrameWriter,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let remote: DeviceId = exchange.remote;
        let mut sent: HashMap<(FolderId, String), (u64, RepoState)> = HashMap::new();
        let mut repos = git.changes();
        let mut peers = exchange.peer_updates();
        let mut folders = exchange.folders.changes();
        loop {
            repos.borrow_and_update();
            peers.borrow_and_update();
            if let Some(folders) = folders.as_mut() {
                folders.borrow_and_update();
            }
            for state in git.states(&remote).await {
                if !exchange.folders.shared(&remote, state.folder_id)
                    || exchange
                        .folders
                        .published(&remote, state.folder_id)
                        .is_some_and(|published| published.paused)
                {
                    continue;
                }
                let Some(serial) = exchange.peer_active(state.folder_id) else {
                    continue;
                };
                let key = (state.folder_id, state.repo.clone());
                let next = (serial, state);
                if sent.get(&key) == Some(&next) {
                    continue;
                }
                if writer.send(TAG_REPO_STATE, &next.1).await.is_err() {
                    return;
                }
                git.offered(&remote, next.1.folder_id, &next.1.repo, &next.1.head)
                    .await;
                sent.insert(key, next);
            }
            let alive = tokio::select! {
                changed = repos.changed() => changed.is_ok(),
                changed = peers.changed() => changed.is_ok(),
                changed = changed(folders.as_mut()) => changed,
            };
            if !alive {
                return;
            }
        }
    })
}

async fn changed(watch: Option<&mut watch::Receiver<u64>>) -> bool {
    match watch {
        Some(watch) => watch.changed().await.is_ok(),
        None => std::future::pending().await,
    }
}
