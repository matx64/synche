use super::codec::{
    self, CodecError, TAG_CLOSE, TAG_FOLDERS, TAG_HELLO, TAG_INDEX, TAG_INDEX_UPDATE, TAG_REPLICAS,
};
use super::link::{BoxRecv, BoxSend, Link};
use super::messages::{
    CAP_GIT, Close, ControlMsg, FOLDERS_SPLIT_BYTES, FolderState, Folders, Hello, IndexBatch,
    MAX_RECORDS_PER_FRAME, PROTOCOL_VERSION, Replicas,
};
pub use super::registry::{Claim, ClaimHandle, DUPLICATED_IDENTITY_ERROR, SessionSet};
pub use super::session_types::{CloseSignal, Violations};
use super::transfer::{DepsForStreams, dispatch_stream};
pub use super::transfer::{
    FileServer, MAX_INBOUND_TRANSFERS, PullError, STREAM_FILE, STREAM_GIT, pull,
};
use crate::identity::{Admission, ConnPath, TrustStore, fresh_instance, now_unix_ms};
use crate::model::{DeviceId, FolderId};
use crate::store::{Store, VerifiedRecord};
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::time::timeout;

pub const HELLO_DEADLINE: Duration = Duration::from_secs(10);
pub const VIOLATION_WINDOW: Duration = Duration::from_secs(60);
pub const MAX_VIOLATIONS: usize = 3;

#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub device_name: String,
    pub app_version: String,
    pub capabilities: u64,
    pub instance: [u8; 16],
    pub path: ConnPath,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            device_name: String::new(),
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            capabilities: 0,
            instance: fresh_instance(),
            path: ConnPath::Unknown,
        }
    }
}

pub struct SessionDeps {
    pub trust: Arc<TrustStore>,
    pub store: Arc<Store>,
    pub folders: Arc<dyn FolderExchange>,
    pub files: Arc<dyn FileServer>,
    pub sessions: Arc<SessionSet>,
    pub close_signal: CloseSignal,
    pub config: SessionConfig,
}

pub struct SessionRuntime {
    pub remote: DeviceId,
    pub violations: Violations,
    pub permits: Arc<Semaphore>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SessionEnd {
    pub sent: Option<Close>,
    pub received: Option<Close>,
    pub problem: Option<String>,
}

#[async_trait]
pub trait FolderExchange: Send + Sync {
    async fn advertise(&self, peer: &DeviceId) -> Vec<FolderState>;
    fn shared(&self, peer: &DeviceId, folder: FolderId) -> bool;
    async fn outbound(
        &self,
        peer: &DeviceId,
        peer_entry: &FolderState,
        incremental: bool,
    ) -> Vec<IndexBatch>;
    async fn forward_batch(&self, peer: &DeviceId, batch: IndexBatch);
}

struct Control {
    tx: BoxSend,
    rx: BoxRecv,
}

impl Control {
    async fn send<T: serde::Serialize>(&mut self, tag: u8, msg: &T) -> Result<(), CodecError> {
        let payload = codec::encode(tag, msg)?;
        codec::write_frame(&mut self.tx, tag, &payload).await
    }

    async fn recv(&mut self) -> Result<ControlMsg, CodecError> {
        let (tag, payload) = codec::read_frame(&mut self.rx).await?;
        ControlMsg::decode(tag, &payload)
    }
}

struct ExchangeState {
    peer_folders: HashMap<FolderId, FolderState>,
    ours: HashMap<FolderId, FolderState>,
}

const CLOSE_DRAIN: Duration = Duration::from_secs(1);

/// A failed outbound write usually means the peer answered with `Close` and
/// hung up; read their close instead of reporting a write problem.
async fn note_peer_close(control: &mut Control, end: &mut SessionEnd) {
    if let Ok(Ok(ControlMsg::Close(close))) = timeout(CLOSE_DRAIN, control.recv()).await {
        end.received = Some(close);
        end.problem = None;
    }
}

pub async fn run(
    link: Arc<dyn Link>,
    remote: DeviceId,
    outbound: bool,
    deps: SessionDeps,
) -> SessionEnd {
    let mut end = SessionEnd::default();
    let mut control = match open_control(&*link, outbound).await {
        Ok(control) => control,
        Err(problem) => {
            end.problem = Some(problem);
            link.close();
            return end;
        }
    };
    let claim = match handshake(&mut control, &link, &remote, outbound, &deps).await {
        Ok(claim) => claim,
        Err(failed) => {
            link.close();
            return failed;
        }
    };
    end = exchange(&mut control, &link, &remote, &deps, claim).await;
    link.close();
    end
}

async fn open_control(link: &dyn Link, outbound: bool) -> Result<Control, String> {
    let opened = if outbound {
        timeout(HELLO_DEADLINE, link.open_bi()).await
    } else {
        timeout(HELLO_DEADLINE, link.accept_bi()).await
    };
    match opened {
        Ok(Ok((tx, rx))) => Ok(Control { tx, rx }),
        Ok(Err(e)) => Err(format!("control stream failed: {e}")),
        Err(_) => Err("peer never opened the control stream".to_string()),
    }
}

async fn handshake(
    control: &mut Control,
    link: &Arc<dyn Link>,
    remote: &DeviceId,
    outbound: bool,
    deps: &SessionDeps,
) -> Result<ClaimHandle, SessionEnd> {
    let mut failed = SessionEnd::default();
    let hello = Hello {
        protocol: PROTOCOL_VERSION,
        app_version: deps.config.app_version.clone(),
        device_name: deps.config.device_name.clone(),
        capabilities: deps.config.capabilities,
        instance: deps.config.instance,
        replicas_have: deps.store.replicas_have(remote).await.unwrap_or(None),
    };
    match timeout(HELLO_DEADLINE, control.send(TAG_HELLO, &hello)).await {
        Err(_) => {
            failed.problem = Some("hello deadline passed while sending".to_string());
            return Err(failed);
        }
        Ok(Err(e)) => {
            failed.problem = Some(e.to_string());
            return Err(failed);
        }
        Ok(Ok(())) => {}
    }
    let received = match timeout(HELLO_DEADLINE, control.recv()).await {
        Err(_) => {
            failed.problem = Some("hello deadline passed".to_string());
            return Err(failed);
        }
        Ok(Err(e)) => {
            failed.problem = Some(format!("bad control frame: {e}"));
            return Err(failed);
        }
        Ok(Ok(msg)) => msg,
    };
    let peer_hello = match received {
        ControlMsg::Hello(hello) => hello,
        _ => {
            failed.problem = Some("first control frame is not Hello".to_string());
            return Err(failed);
        }
    };
    if peer_hello.protocol != PROTOCOL_VERSION {
        failed.sent = send_close(control, Close::ProtocolError).await;
        failed.problem = Some(format!(
            "peer speaks protocol {} but this build speaks {PROTOCOL_VERSION}",
            peer_hello.protocol
        ));
        return Err(failed);
    }
    match deps
        .trust
        .admit(
            remote,
            &peer_hello.device_name,
            &deps.config.path,
            now_unix_ms(),
        )
        .await
    {
        Admission::Trusted => {}
        admission => {
            failed.sent = send_close(
                control,
                match admission {
                    Admission::PairingPending => Close::PairingPending,
                    _ => Close::NotTrusted,
                },
            )
            .await;
            return Err(failed);
        }
    }
    match deps
        .sessions
        .claim(remote, peer_hello.instance, outbound, link.clone())
        .await
    {
        Claim::Keeper(handle) => {
            if peer_hello.capabilities & CAP_GIT != 0 {
                tracing::debug!("peer {remote} advertises the git capability");
            }
            Ok(handle)
        }
        Claim::Loser(close) => {
            failed.sent = send_close(control, close).await;
            Err(failed)
        }
    }
}

async fn send_close(control: &mut Control, close: Close) -> Option<Close> {
    match control.send(TAG_CLOSE, &close).await {
        Ok(()) => Some(close),
        Err(_) => None,
    }
}

async fn exchange(
    control: &mut Control,
    link: &Arc<dyn Link>,
    remote: &DeviceId,
    deps: &SessionDeps,
    claim: ClaimHandle,
) -> SessionEnd {
    let mut end = SessionEnd::default();
    if let Err(e) = send_records(control, deps, remote, None).await {
        note_peer_close(control, &mut end).await;
        if end.received.is_none() {
            end.problem = Some(e);
        }
        return end;
    }
    let our_entries = deps.folders.advertise(remote).await;
    let mut state = ExchangeState {
        peer_folders: HashMap::new(),
        ours: our_entries
            .iter()
            .map(|entry| (entry.folder_id, entry.clone()))
            .collect(),
    };
    if let Err(e) = send_folder_frames(control, our_entries).await {
        note_peer_close(control, &mut end).await;
        if end.received.is_none() {
            end.problem = Some(e);
        }
        return end;
    }
    let mut incoming: Vec<FolderState> = Vec::new();
    loop {
        let msg = match control.recv().await {
            Ok(msg) => msg,
            Err(CodecError::UnexpectedEof) => {
                end.problem = Some("peer closed the control stream".to_string());
                return end;
            }
            Err(e) => {
                end.problem = Some(format!("bad control frame: {e}"));
                return end;
            }
        };
        match msg {
            ControlMsg::Replicas(frame) => ingest_records(deps, remote, &frame).await,
            ControlMsg::Folders(frame) if !frame.partial => {
                incoming.extend(frame.folders);
                if !frame.more {
                    break;
                }
            }
            ControlMsg::Close(close) => {
                end.received = Some(close);
                return end;
            }
            other => {
                end.problem = Some(format!(
                    "unexpected control message with tag {}",
                    other.tag()
                ));
                return end;
            }
        }
    }
    let rt = SessionRuntime {
        remote: *remote,
        violations: Violations::default(),
        permits: Arc::new(Semaphore::new(MAX_INBOUND_TRANSFERS)),
    };
    apply_folder_entries(
        control,
        deps,
        remote,
        &mut state,
        Folders {
            folders: incoming,
            more: false,
            partial: false,
        },
        &mut end,
    )
    .await;
    if end.problem.is_some() {
        note_peer_close(control, &mut end).await;
        if end.received.is_none() {
            return end;
        }
    }
    steady_loop(control, link, deps, &rt, claim, state).await
}

async fn steady_loop(
    control: &mut Control,
    link: &Arc<dyn Link>,
    deps: &SessionDeps,
    rt: &SessionRuntime,
    claim: ClaimHandle,
    mut state: ExchangeState,
) -> SessionEnd {
    let mut end = SessionEnd::default();
    let remote = rt.remote;
    loop {
        tokio::select! {
            msg = control.recv() => {
                let msg = match msg {
                    Ok(msg) => msg,
                    Err(CodecError::UnexpectedEof) => {
                        end.problem = Some("peer closed the control stream".to_string());
                        break;
                    }
                    Err(e) => {
                        end.problem = Some(format!("bad control frame: {e}"));
                        break;
                    }
                };
                match msg {
                    ControlMsg::Replicas(frame) => ingest_records(deps, &remote, &frame).await,
                    ControlMsg::Folders(frame) => {
                        apply_folder_entries(control, deps, &remote, &mut state, frame, &mut end).await;
                        if end.problem.is_some() {
                            break;
                        }
                    }
                    ControlMsg::Index(batch) | ControlMsg::IndexUpdate(batch) => {
                        if deps.folders.shared(&remote, batch.folder_id) {
                            deps.folders.forward_batch(&remote, batch).await;
                        } else if rt.violations.record("batch for an unshared folder").await {
                            end.sent = send_close(control, Close::ProtocolError).await;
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
            stream = link.accept_bi() => {
                match stream {
                    Ok((tx, rx)) => {
                        let stream_deps = DepsForStreams {
                            folders: deps.folders.clone(),
                            files: deps.files.clone(),
                            close_signal: deps.close_signal.clone(),
                        };
                        tokio::spawn(dispatch_stream(
                            stream_deps,
                            rt.remote,
                            rt.violations.clone(),
                            rt.permits.clone(),
                            tx,
                            rx,
                        ));
                    }
                    Err(e) => {
                        end.problem = Some(format!("connection closed: {e}"));
                        break;
                    }
                }
            }
            close = deps.close_signal.wait() => {
                end.sent = send_close(control, close).await;
                break;
            }
            eject = claim.ejected() => {
                end.sent = send_close(control, eject).await;
                break;
            }
        }
    }
    end
}

async fn apply_folder_entries(
    control: &mut Control,
    deps: &SessionDeps,
    remote: &DeviceId,
    state: &mut ExchangeState,
    frame: Folders,
    end: &mut SessionEnd,
) {
    for entry in frame.folders {
        let _ = deps
            .trust
            .store_vouches(entry.folder_id, remote, &entry.vouches)
            .await;
        let restart = entry.restart;
        let first_seen = !state.peer_folders.contains_key(&entry.folder_id);
        state.peer_folders.insert(entry.folder_id, entry.clone());
        if (restart || first_seen)
            && deps.folders.shared(remote, entry.folder_id)
            && entry.shared
            && !entry.paused
            && let Err(e) = run_sender(control, deps, remote, &state.ours, &entry).await
        {
            end.problem = Some(e);
            return;
        }
    }
}

async fn run_sender(
    control: &mut Control,
    deps: &SessionDeps,
    remote: &DeviceId,
    ours: &HashMap<FolderId, FolderState>,
    peer_entry: &FolderState,
) -> Result<(), String> {
    if !peer_entry.shared || peer_entry.paused {
        return Ok(());
    }
    let Some(our) = ours.get(&peer_entry.folder_id) else {
        return Ok(());
    };
    send_records(control, deps, remote, None).await?;
    let incremental = peer_entry
        .progress
        .is_some_and(|(index_id, _)| index_id == our.index_id);
    let batches = deps.folders.outbound(remote, peer_entry, incremental).await;
    for mut batch in batches {
        batch.epoch = peer_entry.epoch;
        let tag = if incremental {
            TAG_INDEX_UPDATE
        } else {
            TAG_INDEX
        };
        if let Err(e) = control.send(tag, &batch).await {
            return Err(e.to_string());
        }
        if let Err(e) = deps
            .store
            .mark_index_sent(peer_entry.folder_id, remote, batch.index_id, batch.last_seq)
            .await
        {
            tracing::warn!(
                "failed to record index_sent for folder {}: {e}",
                peer_entry.folder_id
            );
        }
    }
    Ok(())
}

async fn send_records(
    control: &mut Control,
    deps: &SessionDeps,
    remote: &DeviceId,
    peer_claim: Option<(u64, u64)>,
) -> Result<(), String> {
    let current_id = deps.store.records_id();
    if let Some((records_id, rseq)) = peer_claim
        && records_id == current_id
        && let Ok(Some((sent_id, sent_rseq))) = deps.store.records_sent(remote).await
        && sent_id == current_id
        && rseq > sent_rseq
        && let Err(e) = deps.store.rotate_records_id().await
    {
        return Err(format!("records_id rotation failed: {e}"));
    }
    let current_id = deps.store.records_id();
    let above = match peer_claim {
        Some((records_id, rseq)) if records_id == current_id => rseq,
        Some(_) => 0,
        None => match deps.store.records_sent(remote).await.unwrap_or(None) {
            Some((records_id, rseq)) if records_id == current_id => rseq,
            _ => 0,
        },
    };
    let records = match deps.store.records_for_send(above).await {
        Ok(records) => records,
        Err(e) => return Err(format!("could not read replica records: {e}")),
    };
    for chunk in records.chunks(MAX_RECORDS_PER_FRAME) {
        let last_rseq = chunk.last().map(|(_, rseq)| *rseq).unwrap_or(0);
        let frame = Replicas {
            records_id: current_id,
            records: chunk.iter().map(|(record, _)| *record).collect(),
            last_rseq,
        };
        if let Err(e) = control.send(TAG_REPLICAS, &frame).await {
            return Err(e.to_string());
        }
        if let Err(e) = deps
            .store
            .mark_records_sent(remote, current_id, last_rseq)
            .await
        {
            tracing::warn!("failed to record records_sent for {remote}: {e}");
        }
    }
    Ok(())
}

async fn send_folder_frames(
    control: &mut Control,
    entries: Vec<FolderState>,
) -> Result<(), String> {
    let mut frames: Vec<Folders> = Vec::new();
    let mut batch: Vec<FolderState> = Vec::new();
    let mut bytes = 0usize;
    for entry in entries {
        let encoded = postcard::to_allocvec(&entry).unwrap_or_default().len();
        if bytes + encoded > FOLDERS_SPLIT_BYTES && !batch.is_empty() {
            frames.push(Folders {
                folders: std::mem::take(&mut batch),
                more: true,
                partial: false,
            });
            bytes = 0;
        }
        bytes += encoded;
        batch.push(entry);
    }
    frames.push(Folders {
        folders: batch,
        more: false,
        partial: false,
    });
    for frame in frames {
        if let Err(e) = control.send(TAG_FOLDERS, &frame).await {
            return Err(e.to_string());
        }
    }
    Ok(())
}

async fn ingest_records(deps: &SessionDeps, remote: &DeviceId, frame: &Replicas) {
    let mut verified = Vec::with_capacity(frame.records.len());
    for record in &frame.records {
        match VerifiedRecord::verify(*record) {
            Ok(record) => verified.push(record),
            Err(e) => tracing::warn!("dropping replica record from {remote}: {e}"),
        }
    }
    match deps
        .store
        .ingest_records(remote, frame.records_id, frame.last_rseq, &verified)
        .await
    {
        Ok(collisions) => {
            for id in collisions {
                tracing::warn!("replica record collision from {remote}: id {id:x}");
            }
        }
        Err(e) => tracing::warn!("could not store replica records from {remote}: {e}"),
    }
}
