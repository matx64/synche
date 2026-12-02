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
    FileServer, MAX_INBOUND_TRANSFERS, PullError, STREAM_FILE, STREAM_GIT, STREAM_PING, pull,
};
use crate::identity::{Admission, ConnPath, TrustStore, fresh_instance, now_unix_ms};
use crate::model::{DeviceId, FolderId};
use crate::store::{Store, VerifiedRecord};
use async_trait::async_trait;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex as TokioMutex, Semaphore, mpsc};
use tokio::time::timeout;

pub const HELLO_DEADLINE: Duration = Duration::from_secs(10);
pub const OUTBOUND_CHANNEL: usize = 4;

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
    pub close_signal: CloseSignal,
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
    fn watch(
        &self,
        peer: &DeviceId,
        folder: FolderId,
    ) -> Option<tokio::sync::watch::Receiver<FolderState>>;
    async fn outbound(
        &self,
        peer: &DeviceId,
        peer_entry: &FolderState,
        incremental: bool,
    ) -> mpsc::Receiver<IndexBatch>;
    async fn forward_batch(&self, peer: &DeviceId, batch: IndexBatch);
}

#[derive(Default)]
struct Control {
    tx: Option<Arc<TokioMutex<BoxSend>>>,
    rx: Option<BoxRecv>,
}

async fn send_frame<T: serde::Serialize>(
    tx: &Arc<TokioMutex<BoxSend>>,
    tag: u8,
    msg: &T,
) -> Result<(), CodecError> {
    let payload = codec::encode(tag, msg)?;
    let mut guard = tx.lock().await;
    let mut framed: &mut BoxSend = &mut guard;
    codec::write_frame(&mut framed, tag, &payload).await
}

impl Control {
    fn new(tx: BoxSend, rx: BoxRecv) -> Self {
        Self {
            tx: Some(Arc::new(TokioMutex::new(tx))),
            rx: Some(rx),
        }
    }

    fn tx_arc(&self) -> Arc<TokioMutex<BoxSend>> {
        self.tx
            .as_ref()
            .expect("control send side is present")
            .clone()
    }

    fn tx_arc_ref(&self) -> &Arc<TokioMutex<BoxSend>> {
        self.tx.as_ref().expect("control send side is present")
    }

    fn take_rx(&mut self) -> Option<BoxRecv> {
        self.rx.take()
    }

    async fn send<T: serde::Serialize>(&mut self, tag: u8, msg: &T) -> Result<(), CodecError> {
        let tx = self.tx_arc();
        send_frame(&tx, tag, msg).await
    }

    async fn recv(&mut self) -> Result<ControlMsg, CodecError> {
        let rx = self
            .rx
            .as_mut()
            .expect("control receive side is still owned");
        let (tag, payload) = codec::read_frame(rx).await?;
        ControlMsg::decode(tag, &payload)
    }
}

struct ExchangeState {
    peer_folders: HashMap<FolderId, FolderState>,
    ours: HashMap<FolderId, FolderState>,
    senders: HashMap<FolderId, tokio::task::JoinHandle<()>>,
    ever_shared: HashSet<FolderId>,
}

impl ExchangeState {
    fn abort_senders(&mut self) {
        for (_, handle) in self.senders.drain() {
            handle.abort();
        }
    }
}

const CLOSE_DRAIN: Duration = Duration::from_secs(1);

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
    let admission = timeout(
        HELLO_DEADLINE,
        handshake(&mut control, &link, &remote, outbound, &deps),
    )
    .await;
    let (claim, peer_claim) = match admission {
        Ok(Ok(pair)) => pair,
        Ok(Err(failed)) => {
            link.close();
            return failed;
        }
        Err(_) => {
            end.problem = Some("hello deadline passed".to_string());
            link.close();
            return end;
        }
    };
    end = exchange(&mut control, &link, &remote, &deps, claim, peer_claim).await;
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
        Ok(Ok((tx, rx))) => Ok(Control::new(tx, rx)),
        Ok(Err(e)) => Err(format!("control stream failed: {e}")),
        Err(_) => Err("peer never opened the control stream".to_string()),
    }
}

type Handshake = (ClaimHandle, Option<(u64, u64)>);

async fn handshake(
    control: &mut Control,
    link: &Arc<dyn Link>,
    remote: &DeviceId,
    outbound: bool,
    deps: &SessionDeps,
) -> Result<Handshake, SessionEnd> {
    let mut failed = SessionEnd::default();
    let hello = Hello {
        protocol: PROTOCOL_VERSION,
        app_version: deps.config.app_version.clone(),
        device_name: deps.config.device_name.clone(),
        capabilities: deps.config.capabilities,
        instance: deps.config.instance,
        replicas_have: deps.store.replicas_have(remote).await.unwrap_or(None),
    };
    control
        .send(TAG_HELLO, &hello)
        .await
        .map_err(|e| failed_with(&mut failed, e.to_string()))?;
    let peer_hello = match control.recv().await {
        Ok(ControlMsg::Hello(hello)) => hello,
        Ok(_) => {
            return Err(failed_with(
                &mut failed,
                "first control frame is not Hello".to_string(),
            ));
        }
        Err(e) => return Err(failed_with(&mut failed, format!("bad control frame: {e}"))),
    };
    if peer_hello.protocol != PROTOCOL_VERSION {
        failed.sent = send_close(control, Close::ProtocolError).await;
        return Err(failed_with(
            &mut failed,
            format!(
                "peer speaks protocol {} but this build speaks {PROTOCOL_VERSION}",
                peer_hello.protocol
            ),
        ));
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
            Ok((handle, peer_hello.replicas_have))
        }
        Claim::Loser(close) => {
            failed.sent = send_close(control, close).await;
            Err(failed)
        }
    }
}

fn failed_with(failed: &mut SessionEnd, problem: String) -> SessionEnd {
    failed.problem = Some(problem);
    std::mem::take(failed)
}

async fn send_close(control: &mut Control, close: Close) -> Option<Close> {
    match control.send(TAG_CLOSE, &close).await {
        Ok(()) => Some(close),
        Err(_) => None,
    }
}

async fn close_with_timeout(control: &mut Control, close: Close) -> Option<Close> {
    timeout(CLOSE_DRAIN, send_close(control, close))
        .await
        .unwrap_or_default()
}

async fn exchange(
    control: &mut Control,
    link: &Arc<dyn Link>,
    remote: &DeviceId,
    deps: &SessionDeps,
    claim: ClaimHandle,
    peer_claim: Option<(u64, u64)>,
) -> SessionEnd {
    let mut end = SessionEnd::default();
    if let Err(e) = send_records(control, deps, remote, peer_claim).await {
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
        senders: HashMap::new(),
        ever_shared: HashSet::new(),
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
        close_signal: CloseSignal::default(),
    };
    apply_folder_entries(
        deps,
        control.tx_arc_ref(),
        remote,
        &mut state,
        Folders {
            folders: incoming,
            more: false,
            partial: false,
        },
    )
    .await;
    steady_loop(std::mem::take(control), link, deps, &rt, claim, state).await
}

async fn steady_loop(
    mut control: Control,
    link: &Arc<dyn Link>,
    deps: &SessionDeps,
    rt: &SessionRuntime,
    claim: ClaimHandle,
    mut state: ExchangeState,
) -> SessionEnd {
    let mut end = SessionEnd::default();
    let remote = rt.remote;
    let (frame_tx, mut frame_rx) = mpsc::channel::<Result<ControlMsg, CodecError>>(1);
    let Some(rx) = control.take_rx() else {
        end.problem = Some("control receive side already taken".to_string());
        return end;
    };
    tokio::spawn(async move {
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
                    ControlMsg::Replicas(frame) => ingest_records(deps, &remote, &frame).await,
                    ControlMsg::Folders(frame) => {
                        apply_folder_entries(deps, control.tx_arc_ref(), &remote, &mut state, frame).await;
                    }
                    ControlMsg::Index(batch) | ControlMsg::IndexUpdate(batch) => {
                        let declared_now = state
                            .peer_folders
                            .get(&batch.folder_id)
                            .is_some_and(|entry| entry.shared);
                        if deps.folders.shared(&remote, batch.folder_id) && declared_now {
                            deps.folders.forward_batch(&remote, batch).await;
                        } else if state.ever_shared.contains(&batch.folder_id) {
                            tracing::debug!("dropped a batch left in flight for folder {}", batch.folder_id);
                        } else if rt.violations.record("batch for an unshared folder").await {
                            end.sent = close_with_timeout(&mut control, Close::ProtocolError).await;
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
                            close_signal: rt.close_signal.clone(),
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
            close = rt.close_signal.wait() => {
                end.sent = close_with_timeout(&mut control, close).await;
                break;
            }
            close = deps.close_signal.wait() => {
                end.sent = close_with_timeout(&mut control, close).await;
                break;
            }
            eject = claim.ejected() => {
                end.sent = close_with_timeout(&mut control, eject).await;
                break;
            }
        }
    }
    state.abort_senders();
    end
}

async fn apply_folder_entries(
    deps: &SessionDeps,
    tx: &Arc<TokioMutex<BoxSend>>,
    remote: &DeviceId,
    state: &mut ExchangeState,
    frame: Folders,
) {
    for entry in frame.folders {
        let peer_active = entry.shared && !entry.paused;
        if entry.shared {
            state.ever_shared.insert(entry.folder_id);
        }
        if peer_active && deps.folders.shared(remote, entry.folder_id) {
            let _ = deps
                .trust
                .store_vouches(entry.folder_id, remote, &entry.vouches)
                .await;
        }
        let restart = entry.restart;
        let first_seen = !state.peer_folders.contains_key(&entry.folder_id);
        state.peer_folders.insert(entry.folder_id, entry.clone());
        let displaced = restart || !peer_active;
        if displaced && let Some(handle) = state.senders.remove(&entry.folder_id) {
            handle.abort();
        }
        if !peer_active {
            continue;
        }
        if !restart && !first_seen {
            continue;
        }
        let Some(our) = state.ours.get(&entry.folder_id) else {
            continue;
        };
        if our.shared && !our.paused && deps.folders.shared(remote, entry.folder_id) {
            let handle = spawn_sender(deps, tx.clone(), *remote, our.clone(), entry.clone());
            state.senders.insert(entry.folder_id, handle);
        }
    }
}

fn spawn_sender(
    deps: &SessionDeps,
    tx: Arc<TokioMutex<BoxSend>>,
    remote: DeviceId,
    our: FolderState,
    peer_entry: FolderState,
) -> tokio::task::JoinHandle<()> {
    let sender_deps = SenderDeps {
        store: deps.store.clone(),
        folders: deps.folders.clone(),
    };
    tokio::spawn(run_sender(sender_deps, tx, remote, our, peer_entry))
}

struct SenderDeps {
    store: Arc<Store>,
    folders: Arc<dyn FolderExchange>,
}

async fn run_sender(
    deps: SenderDeps,
    tx: Arc<TokioMutex<BoxSend>>,
    remote: DeviceId,
    our: FolderState,
    peer_entry: FolderState,
) {
    let folder = peer_entry.folder_id;
    let mut incremental = peer_entry
        .progress
        .is_some_and(|(index_id, _)| index_id == our.index_id);
    if let Some((peer_index_id, peer_max_seq)) = peer_entry.progress
        && peer_index_id == our.index_id
    {
        let stale = match deps.store.index_sent(folder, &remote).await {
            Ok(Some((sent_index_id, sent_max_seq))) if sent_index_id == our.index_id => {
                peer_max_seq > sent_max_seq
            }
            _ => true,
        };
        if stale {
            if let Err(e) = deps.store.rotate_index_id(folder).await {
                tracing::warn!("failed to rotate index_id for folder {folder}: {e}");
                return;
            }
            incremental = false;
        }
    }
    let mut batches = deps
        .folders
        .outbound(&remote, &peer_entry, incremental)
        .await;
    while let Some(mut batch) = batches.recv().await {
        batch.epoch = peer_entry.epoch;
        let tag = if incremental {
            TAG_INDEX_UPDATE
        } else {
            TAG_INDEX
        };
        if let Err(e) = send_records_then_batch(&tx, &deps, &remote, folder, tag, batch).await {
            tracing::warn!("sending index for folder {folder} failed: {e}");
            return;
        }
    }
}

async fn send_records_then_batch(
    tx: &Arc<TokioMutex<BoxSend>>,
    deps: &SenderDeps,
    remote: &DeviceId,
    folder: FolderId,
    tag: u8,
    batch: IndexBatch,
) -> Result<(), String> {
    let mut guard = tx.lock().await;
    let current_id = deps.store.records_id();
    let above = match deps.store.records_sent(remote).await.unwrap_or(None) {
        Some((records_id, rseq)) if records_id == current_id => rseq,
        _ => 0,
    };
    let records = deps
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
        deps.store
            .mark_records_sent(remote, current_id, last_rseq)
            .await
            .map_err(|e| format!("failed to record records_sent for {remote}: {e}"))?;
        let payload =
            codec::encode(TAG_REPLICAS, &frame).map_err(|e| format!("record frame: {e}"))?;
        let mut framed: &mut BoxSend = &mut guard;
        codec::write_frame(&mut framed, TAG_REPLICAS, &payload)
            .await
            .map_err(|e| format!("record frame: {e}"))?;
    }
    deps.store
        .mark_index_sent(folder, remote, batch.index_id, batch.last_seq)
        .await
        .map_err(|e| format!("failed to record index_sent for folder {folder}: {e}"))?;
    let payload = codec::encode(tag, &batch).map_err(|e| format!("batch frame: {e}"))?;
    let mut framed: &mut BoxSend = &mut guard;
    codec::write_frame(&mut framed, tag, &payload)
        .await
        .map_err(|e| format!("batch frame: {e}"))
}

async fn send_records(
    control: &mut Control,
    deps: &SessionDeps,
    remote: &DeviceId,
    peer_claim: Option<(u64, u64)>,
) -> Result<(), String> {
    let current_id = deps.store.records_id();
    let stale_claim = match peer_claim {
        Some((records_id, rseq)) if records_id == current_id => {
            match deps.store.records_sent(remote).await {
                Ok(Some((sent_id, sent_rseq))) if sent_id == current_id => rseq > sent_rseq,
                _ => true,
            }
        }
        _ => false,
    };
    if stale_claim && let Err(e) = deps.store.rotate_records_id().await {
        return Err(format!("records_id rotation failed: {e}"));
    }
    let current_id = deps.store.records_id();
    let above = match peer_claim {
        Some((records_id, rseq)) if records_id == current_id => rseq,
        _ => 0,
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
        if let Err(e) = deps
            .store
            .mark_records_sent(remote, current_id, last_rseq)
            .await
        {
            return Err(format!("failed to record records_sent for {remote}: {e}"));
        }
        control
            .send(TAG_REPLICAS, &frame)
            .await
            .map_err(|e| e.to_string())?;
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
        control
            .send(TAG_FOLDERS, &frame)
            .await
            .map_err(|e| e.to_string())?;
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
