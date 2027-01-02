use super::{
    CLOSE_DRAIN, FrameWriter, MAX_PEER_FOLDERS, SessionDeps, SessionEnd, SessionRuntime,
    ingest_records,
};
use crate::model::{DeviceId, FolderId};
use crate::net::codec::{self, CodecError, TAG_CLOSE};
use crate::net::exchange::Exchange;
use crate::net::git_port::GitPeer;
use crate::net::link::BoxRecv;
use crate::net::messages::{Close, ControlMsg, FolderState};
use crate::net::registry::ClaimHandle;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, watch};
use tokio::time::{Instant, timeout_at};

pub(super) struct PeerSide {
    pub(super) exchange: Arc<Exchange>,
    pub(super) ever_shared: HashSet<FolderId>,
    pub(super) git: Option<Arc<dyn GitPeer>>,
}

pub(super) struct SteadyWatches {
    pub(super) resyncs: Option<broadcast::Receiver<DeviceId>>,
    pub(super) folder_changes: Option<watch::Receiver<u64>>,
}

pub(super) async fn steady_loop(
    writer: FrameWriter,
    rx: BoxRecv,
    deps: &SessionDeps,
    rt: &SessionRuntime,
    claim: ClaimHandle,
    mut peer: PeerSide,
    mut watches: SteadyWatches,
) -> SessionEnd {
    let mut end = SessionEnd::default();
    let remote = rt.remote;
    let (frame_tx, mut frame_rx) = mpsc::channel::<Result<ControlMsg, CodecError>>(1);
    let reader = tokio::spawn(async move {
        let mut rx = rx;
        loop {
            let frame = match codec::read_frame(&mut rx).await {
                Ok((tag, payload)) => match ControlMsg::decode(tag, &payload) {
                    Ok(msg) => msg,
                    Err(e) => {
                        let _ = frame_tx.send(Err(e)).await;
                        return;
                    }
                },
                Err(e) => {
                    let _ = frame_tx.send(Err(e)).await;
                    return;
                }
            };
            if frame_tx.send(Ok(frame)).await.is_err() {
                return;
            }
        }
    });
    loop {
        tokio::select! {
            frame = frame_rx.recv() => {
                let msg = match frame {
                    Some(Ok(msg)) => msg,
                    Some(Err(CodecError::UnexpectedEof)) => {
                        end.problem = Some("peer closed the control stream".to_string());
                        break;
                    }
                    Some(Err(e)) => {
                        end.problem = Some(format!("bad control frame: {e}"));
                        break;
                    }
                    None => {
                        end.problem = Some("control reader ended".to_string());
                        break;
                    }
                };
                match msg {
                    ControlMsg::Replicas(frame) => {
                        match race_actor_op(rt, deps, &claim, ingest_records(deps, rt, &remote, &frame))
                            .await
                        {
                            Ok(_) => {}
                            Err(close) => {
                                end.sent = close_after_cancel(&writer, &peer, rt, close).await;
                                break;
                            }
                        }
                    }
                    ControlMsg::Folders(frame) => {
                        if let Some(close) =
                            apply_folder_entries(deps, &mut peer, frame.folders, rt, &claim).await
                        {
                            end.sent = close_after_cancel(&writer, &peer, rt, close).await;
                            break;
                        }
                    }
                    ControlMsg::Index(batch) | ControlMsg::IndexUpdate(batch) => {
                        if deps.folders.shared(&remote, batch.folder_id)
                            && peer.exchange.peer_shares(batch.folder_id)
                        {
                            let applied = tokio::select! {
                                applied = deps.folders.forward_batch(&remote, batch) => applied,
                                close = rt.close_signal.wait() => {
                                    end.sent = close_after_cancel(&writer, &peer, rt, close).await;
                                    break;
                                }
                                close = deps.close_signal.wait() => {
                                    end.sent = close_after_cancel(&writer, &peer, rt, close).await;
                                    break;
                                }
                                eject = claim.ejected() => {
                                    end.sent = close_after_cancel(&writer, &peer, rt, eject).await;
                                    break;
                                }
                            };
                            let mut over = false;
                            for _ in 0..applied.violations {
                                over |= rt.violations.record("hostile index rows").await;
                            }
                            if over {
                                end.sent = close_after_cancel(&writer, &peer, rt, Close::ProtocolError).await;
                                break;
                            }
                            if applied.resync {
                                tracing::info!("missing replica records from {remote}; resyncing");
                                end.sent = close_after_cancel(&writer, &peer, rt, Close::Resync).await;
                                break;
                            }
                        } else if peer.ever_shared.contains(&batch.folder_id) {
                            tracing::debug!("dropped a batch left in flight for folder {}", batch.folder_id);
                        } else if rt.violations.record("batch for an unshared folder").await {
                            end.sent = close_after_cancel(&writer, &peer, rt, Close::ProtocolError).await;
                            break;
                        }
                    }
                    ControlMsg::RepoState(state) => {
                        let violation = match &peer.git {
                            None => Some("repo state without the capability"),
                            Some(git) if deps.folders.shared(&remote, state.folder_id) => {
                                git.received(&remote, state);
                                None
                            }
                            Some(_) if peer.ever_shared.contains(&state.folder_id) => None,
                            Some(_) => Some("repo state for an unshared folder"),
                        };
                        if let Some(why) = violation
                            && rt.violations.record(why).await
                        {
                            end.sent = close_after_cancel(&writer, &peer, rt, Close::ProtocolError).await;
                            break;
                        }
                    }
                    ControlMsg::Close(close) => {
                        end.received = Some(close);
                        break;
                    }
                    ControlMsg::Hello(_) => {
                        end.problem = Some("unexpected second Hello".to_string());
                        break;
                    }
                }
            }
            resync = next_resync(watches.resyncs.as_mut(), &remote) => {
                if resync {
                    end.sent = close_after_cancel(&writer, &peer, rt, Close::Resync).await;
                    break;
                }
                watches.resyncs = None;
            }
            change = async {
                match watches.folder_changes.as_mut() {
                    Some(changes) => changes.changed().await,
                    None => std::future::pending().await,
                }
            } => {
                if change.is_ok()
                    && let Some(close) =
                        store_pending_vouches(deps, &mut peer, rt, &claim).await
                {
                    end.sent = close_after_cancel(&writer, &peer, rt, close).await;
                    break;
                }
            }
            close = rt.close_signal.wait() => {
                end.sent = close_after_cancel(&writer, &peer, rt, close).await;
                break;
            }
            close = deps.close_signal.wait() => {
                end.sent = close_after_cancel(&writer, &peer, rt, close).await;
                break;
            }
            eject = claim.ejected() => {
                end.sent = close_after_cancel(&writer, &peer, rt, eject).await;
                break;
            }
        }
    }
    peer.exchange.cancel_senders();
    reader.abort();
    end
}

async fn next_resync(
    resyncs: Option<&mut broadcast::Receiver<DeviceId>>,
    remote: &DeviceId,
) -> bool {
    let Some(resyncs) = resyncs else {
        return std::future::pending().await;
    };
    loop {
        match resyncs.recv().await {
            Ok(device) if device == *remote => return true,
            Ok(_) => {}
            Err(broadcast::error::RecvError::Lagged(_)) => return true,
            Err(broadcast::error::RecvError::Closed) => return false,
        }
    }
}

pub(super) async fn close_after_cancel(
    writer: &FrameWriter,
    peer: &PeerSide,
    rt: &SessionRuntime,
    close: Close,
) -> Option<Close> {
    rt.close_signal.signal(close);
    peer.exchange.cancel_senders();
    let deadline = *rt.closing_at.get_or_init(|| Instant::now() + CLOSE_DRAIN);
    let _ = timeout_at(deadline, async {
        while rt.sender_live.load(Ordering::SeqCst) > 0 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await;
    match timeout_at(deadline, writer.send(TAG_CLOSE, &close)).await {
        Ok(Ok(())) => Some(close),
        _ => None,
    }
}

async fn race_actor_op<T>(
    rt: &SessionRuntime,
    deps: &SessionDeps,
    claim: &ClaimHandle,
    op: impl std::future::Future<Output = T>,
) -> Result<T, Close> {
    tokio::select! {
        value = op => Ok(value),
        close = rt.close_signal.wait() => Err(close),
        close = deps.close_signal.wait() => Err(close),
        eject = claim.ejected() => Err(eject),
    }
}

async fn store_pending_vouches(
    deps: &SessionDeps,
    peer: &mut PeerSide,
    rt: &SessionRuntime,
    claim: &ClaimHandle,
) -> Option<Close> {
    let remote = peer.exchange.remote;
    for (folder, entry) in peer.exchange.theirs_entries() {
        if peer.ever_shared.contains(&folder)
            || !entry.shared
            || !deps.folders.shared(&remote, folder)
        {
            continue;
        }
        match store_vouches(deps, peer, rt, claim, folder, entry.vouches.clone()).await {
            Ok(true) => return Some(Close::Resync),
            Ok(false) => {}
            Err(close) => return Some(close),
        }
    }
    None
}

async fn store_vouches(
    deps: &SessionDeps,
    peer: &mut PeerSide,
    rt: &SessionRuntime,
    claim: &ClaimHandle,
    folder: crate::model::FolderId,
    vouches: Vec<crate::identity::Vouch>,
) -> Result<bool, Close> {
    let remote = peer.exchange.remote;
    peer.ever_shared.insert(folder);
    let before = deps.trust.revision();
    if let Err(e) = deps.trust.store_vouches(folder, &remote, &vouches).await {
        tracing::warn!("could not store vouches from {remote}: {e}");
    }
    if deps.trust.revision() != before {
        let folders = deps.folders.clone();
        let task = tokio::spawn(async move { folders.vouches_changed(&remote, folder).await });
        match race_actor_op(rt, deps, claim, task).await {
            Ok(Ok(changed)) => return Ok(changed),
            Ok(Err(_)) => {}
            Err(close) => return Err(close),
        }
    }
    Ok(false)
}

pub(super) async fn apply_folder_entries(
    deps: &SessionDeps,
    peer: &mut PeerSide,
    entries: Vec<FolderState>,
    rt: &SessionRuntime,
    claim: &ClaimHandle,
) -> Option<Close> {
    let remote = peer.exchange.remote;
    for mut entry in entries {
        let folder = entry.folder_id;
        if deps.folders.shared(&remote, folder)
            && entry.worktree != deps.folders.is_worktree(folder)
        {
            entry.shared = false;
        }
        let mut resync = false;
        if entry.shared && deps.folders.shared(&remote, folder) {
            match store_vouches(deps, peer, rt, claim, folder, entry.vouches.clone()).await {
                Ok(changed) => resync = changed,
                Err(close) => return Some(close),
            }
        } else if entry.shared {
            deps.folders.offer(&remote, &entry);
        }
        if peer.exchange.peer_entry(entry)
            && deps.folders.shared(&remote, folder)
            && let Err(close) =
                race_actor_op(rt, deps, claim, deps.folders.peer_ready(&remote, folder)).await
        {
            return Some(close);
        }
        if peer.exchange.peer_folder_count() > MAX_PEER_FOLDERS
            || peer.ever_shared.len() > MAX_PEER_FOLDERS
        {
            return Some(Close::ProtocolError);
        }
        if resync {
            return Some(Close::Resync);
        }
    }
    None
}
