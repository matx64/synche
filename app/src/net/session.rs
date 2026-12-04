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
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex as TokioMutex, Semaphore, mpsc, watch};
use tokio::time::{Instant, timeout, timeout_at};

pub const HELLO_DEADLINE: Duration = Duration::from_secs(10);
pub const OUTBOUND_CHANNEL: usize = 4;
const WRITE_CHANNEL: usize = 64;
const MAX_PEER_FOLDERS: usize = 4096;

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
    pub ping_permits: Arc<Semaphore>,
    pub close_signal: CloseSignal,
    pub sender_live: Arc<AtomicUsize>,
    pub send_lock: Arc<TokioMutex<()>>,
    closing_at: OnceLock<Instant>,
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
    async fn forward_batch(&self, peer: &DeviceId, batch: IndexBatch) -> usize;
}

#[derive(Clone)]
struct FrameWriter {
    queue: mpsc::Sender<Vec<u8>>,
    done: watch::Receiver<bool>,
}

fn spawn_writer(tx: BoxSend) -> FrameWriter {
    let (queue, mut rx) = mpsc::channel::<Vec<u8>>(WRITE_CHANNEL);
    let (done_tx, done) = watch::channel(false);
    tokio::spawn(async move {
        let mut tx = tx;
        while let Some(frame) = rx.recv().await {
            if tx.write_all(&frame).await.is_err() || frame.first() == Some(&TAG_CLOSE) {
                break;
            }
        }
        let _ = tx.shutdown().await;
        done_tx.send_replace(true);
    });
    FrameWriter { queue, done }
}

impl FrameWriter {
    async fn send<T: serde::Serialize>(&self, tag: u8, msg: &T) -> Result<(), CodecError> {
        let payload = codec::encode(tag, msg)?;
        self.queue
            .send(codec::encode_frame(tag, &payload))
            .await
            .map_err(|_| {
                CodecError::Io(io::Error::new(
                    io::ErrorKind::ConnectionReset,
                    "control writer stopped",
                ))
            })
    }
}

#[derive(Default)]
struct Control {
    writer: Option<FrameWriter>,
    rx: Option<BoxRecv>,
}

impl Control {
    fn new(tx: BoxSend, rx: BoxRecv) -> Self {
        Self {
            writer: Some(spawn_writer(tx)),
            rx: Some(rx),
        }
    }

    fn writer(&self) -> &FrameWriter {
        self.writer.as_ref().expect("control send side is present")
    }

    fn take_writer(&mut self) -> Option<FrameWriter> {
        self.writer.take()
    }

    fn done_handle(&self) -> watch::Receiver<bool> {
        self.writer().done.clone()
    }

    fn take_rx(&mut self) -> Option<BoxRecv> {
        self.rx.take()
    }

    async fn send<T: serde::Serialize>(&mut self, tag: u8, msg: &T) -> Result<(), CodecError> {
        self.writer().send(tag, msg).await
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
    senders: HashMap<FolderId, watch::Sender<bool>>,
    ever_shared: HashSet<FolderId>,
}

impl ExchangeState {
    fn cancel_senders(&mut self) {
        for (_, slot) in self.senders.drain() {
            slot.send_replace(true);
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
    let rt = SessionRuntime {
        remote,
        violations: Violations::default(),
        permits: Arc::new(Semaphore::new(MAX_INBOUND_TRANSFERS)),
        ping_permits: Arc::new(Semaphore::new(super::transfer::PING_PERMITS)),
        close_signal: CloseSignal::default(),
        sender_live: Arc::new(AtomicUsize::new(0)),
        send_lock: Arc::new(TokioMutex::new(())),
        closing_at: OnceLock::new(),
    };
    let (admitted_tx, admitted_rx) = watch::channel(false);
    let acceptor = spawn_stream_acceptor(&link, &deps, &rt, admitted_rx);
    let admit_deadline = Instant::now() + HELLO_DEADLINE;
    let admission = timeout_at(
        admit_deadline,
        handshake(
            &mut control,
            &link,
            &remote,
            outbound,
            &deps,
            admit_deadline,
        ),
    )
    .await;
    let (claim, peer_claim) = match admission {
        Ok(Ok(pair)) => {
            let _ = admitted_tx.send(true);
            pair
        }
        Ok(Err(failed)) => {
            acceptor.abort();
            shutdown_session(control, &link).await;
            return failed;
        }
        Err(_) => {
            acceptor.abort();
            end.problem = Some("hello deadline passed".to_string());
            shutdown_session(control, &link).await;
            return end;
        }
    };
    let done = control.done_handle();
    end = exchange(&mut control, &remote, &deps, claim, peer_claim, &rt).await;
    acceptor.abort();
    drop(control);
    let deadline = *rt.closing_at.get_or_init(|| Instant::now() + CLOSE_DRAIN);
    let _ = timeout_at(deadline, wait_writer_done(&done)).await;
    link.close();
    end
}

fn spawn_stream_acceptor(
    link: &Arc<dyn Link>,
    deps: &SessionDeps,
    rt: &SessionRuntime,
    admitted: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    let stream_deps = DepsForStreams {
        folders: deps.folders.clone(),
        files: deps.files.clone(),
        close_signal: rt.close_signal.clone(),
        permits: rt.permits.clone(),
        ping_permits: rt.ping_permits.clone(),
        admitted,
    };
    let link = link.clone();
    let remote = rt.remote;
    let violations = rt.violations.clone();
    tokio::spawn(async move {
        while let Ok((tx, rx)) = link.accept_bi().await {
            tokio::spawn(dispatch_stream(
                stream_deps.clone(),
                remote,
                violations.clone(),
                tx,
                rx,
            ));
        }
    })
}

async fn shutdown_session(mut control: Control, link: &Arc<dyn Link>) {
    if let Some(done) = control.take_writer().map(|writer| writer.done) {
        let _ = timeout(CLOSE_DRAIN, wait_writer_done(&done)).await;
    }
    link.close();
}

async fn wait_writer_done(done: &watch::Receiver<bool>) {
    let mut done = done.clone();
    while !*done.borrow_and_update() {
        if done.changed().await.is_err() {
            break;
        }
    }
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
    admit_deadline: Instant,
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
        .claim(
            remote,
            peer_hello.instance,
            outbound,
            link.clone(),
            admit_deadline,
        )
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
    match control.writer().send(TAG_CLOSE, &close).await {
        Ok(()) => Some(close),
        Err(_) => None,
    }
}

async fn pre_steady(
    control: &mut Control,
    remote: &DeviceId,
    deps: &SessionDeps,
    peer_claim: Option<(u64, u64)>,
) -> Result<(ExchangeState, Vec<FolderState>), SessionEnd> {
    let mut end = SessionEnd::default();
    if let Err(e) = send_records(control, deps, remote, peer_claim).await {
        note_peer_close(control, &mut end).await;
        if end.received.is_none() {
            end.problem = Some(e);
        }
        return Err(end);
    }
    let our_entries = deps.folders.advertise(remote).await;
    let state = ExchangeState {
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
        return Err(end);
    }
    let mut incoming: Vec<FolderState> = Vec::new();
    loop {
        let msg = match control.recv().await {
            Ok(msg) => msg,
            Err(CodecError::UnexpectedEof) => {
                end.problem = Some("peer closed the control stream".to_string());
                return Err(end);
            }
            Err(e) => {
                end.problem = Some(format!("bad control frame: {e}"));
                return Err(end);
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
                return Err(end);
            }
            other => {
                end.problem = Some(format!(
                    "unexpected control message with tag {}",
                    other.tag()
                ));
                return Err(end);
            }
        }
    }
    Ok((state, incoming))
}

async fn exchange(
    control: &mut Control,
    remote: &DeviceId,
    deps: &SessionDeps,
    claim: ClaimHandle,
    peer_claim: Option<(u64, u64)>,
    rt: &SessionRuntime,
) -> SessionEnd {
    let pre = tokio::select! {
        result = pre_steady(control, remote, deps, peer_claim) => Ok(result),
        close = rt.close_signal.wait() => Err(close),
        close = deps.close_signal.wait() => Err(close),
        eject = claim.ejected() => Err(eject),
    };
    let (mut state, incoming) = match pre {
        Ok(Ok(ready)) => ready,
        Ok(Err(end)) => return end,
        Err(close) => {
            rt.close_signal.signal(close);
            let deadline = *rt.closing_at.get_or_init(|| Instant::now() + CLOSE_DRAIN);
            let sent = match timeout_at(deadline, control.writer().send(TAG_CLOSE, &close)).await {
                Ok(Ok(())) => Some(close),
                _ => None,
            };
            return SessionEnd {
                sent,
                ..SessionEnd::default()
            };
        }
    };
    let Some(writer) = control.take_writer() else {
        return SessionEnd {
            problem: Some("control send side already taken".to_string()),
            ..SessionEnd::default()
        };
    };
    if let Some(close) = apply_folder_entries(
        deps,
        &writer,
        rt,
        remote,
        &mut state,
        Folders {
            folders: incoming,
            more: false,
            partial: false,
        },
    )
    .await
    {
        let end = SessionEnd {
            sent: close_after_cancel(&writer, &mut state, rt, close).await,
            ..SessionEnd::default()
        };
        return end;
    }
    steady_loop(writer, control.take_rx(), deps, rt, claim, state).await
}

async fn steady_loop(
    writer: FrameWriter,
    rx: Option<BoxRecv>,
    deps: &SessionDeps,
    rt: &SessionRuntime,
    claim: ClaimHandle,
    mut state: ExchangeState,
) -> SessionEnd {
    let mut end = SessionEnd::default();
    let remote = rt.remote;
    let Some(rx) = rx else {
        end.problem = Some("control receive side already taken".to_string());
        state.cancel_senders();
        return end;
    };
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
                    ControlMsg::Replicas(frame) => ingest_records(deps, &remote, &frame).await,
                    ControlMsg::Folders(frame) => {
                        if let Some(close) =
                            apply_folder_entries(deps, &writer, rt, &remote, &mut state, frame)
                                .await
                        {
                            end.sent =
                                close_after_cancel(&writer, &mut state, rt, close)
                                    .await;
                            break;
                        }
                    }
                    ControlMsg::Index(batch) | ControlMsg::IndexUpdate(batch) => {
                        let declared_now = state
                            .peer_folders
                            .get(&batch.folder_id)
                            .is_some_and(|entry| entry.shared);
                        if deps.folders.shared(&remote, batch.folder_id) && declared_now {
                            let hostile = tokio::select! {
                                hostile = deps.folders.forward_batch(&remote, batch) => hostile,
                                close = rt.close_signal.wait() => {
                                    end.sent = close_after_cancel(&writer, &mut state, rt, close).await;
                                    break;
                                }
                                close = deps.close_signal.wait() => {
                                    end.sent = close_after_cancel(&writer, &mut state, rt, close).await;
                                    break;
                                }
                                eject = claim.ejected() => {
                                    end.sent = close_after_cancel(&writer, &mut state, rt, eject).await;
                                    break;
                                }
                            };
                            let mut over = false;
                            for _ in 0..hostile {
                                over |= rt.violations.record("hostile index rows").await;
                            }
                            if over {
                                end.sent = close_after_cancel(&writer, &mut state, rt, Close::ProtocolError).await;
                                break;
                            }
                        } else if state.ever_shared.contains(&batch.folder_id) {
                            tracing::debug!("dropped a batch left in flight for folder {}", batch.folder_id);
                        } else if rt.violations.record("batch for an unshared folder").await {
                            end.sent = close_after_cancel(&writer, &mut state, rt, Close::ProtocolError).await;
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
            close = rt.close_signal.wait() => {
                end.sent = close_after_cancel(&writer, &mut state, rt, close).await;
                break;
            }
            close = deps.close_signal.wait() => {
                end.sent = close_after_cancel(&writer, &mut state, rt, close).await;
                break;
            }
            eject = claim.ejected() => {
                end.sent = close_after_cancel(&writer, &mut state, rt, eject).await;
                break;
            }
        }
    }
    state.cancel_senders();
    reader.abort();
    end
}

async fn close_after_cancel(
    writer: &FrameWriter,
    state: &mut ExchangeState,
    rt: &SessionRuntime,
    close: Close,
) -> Option<Close> {
    rt.close_signal.signal(close);
    state.cancel_senders();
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

async fn apply_folder_entries(
    deps: &SessionDeps,
    writer: &FrameWriter,
    rt: &SessionRuntime,
    remote: &DeviceId,
    state: &mut ExchangeState,
    frame: Folders,
) -> Option<Close> {
    for entry in frame.folders {
        let peer_active = entry.shared && !entry.paused;
        if entry.shared && deps.folders.shared(remote, entry.folder_id) {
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
        if state.peer_folders.len() > MAX_PEER_FOLDERS || state.ever_shared.len() > MAX_PEER_FOLDERS
        {
            return Some(Close::ProtocolError);
        }
        let displaced = restart || !peer_active;
        if displaced && let Some(slot) = state.senders.remove(&entry.folder_id) {
            slot.send_replace(true);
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
            let (cancel_tx, cancel_rx) = watch::channel(false);
            rt.sender_live.fetch_add(1, Ordering::SeqCst);
            let guard = SenderGuard {
                live: rt.sender_live.clone(),
            };
            let sender_deps = SenderDeps {
                store: deps.store.clone(),
                folders: deps.folders.clone(),
                send_lock: rt.send_lock.clone(),
            };
            tokio::spawn(run_sender(
                sender_deps,
                writer.clone(),
                cancel_rx,
                guard,
                *remote,
                our.index_id,
                entry.clone(),
            ));
            state.senders.insert(entry.folder_id, cancel_tx);
        }
    }
    None
}

struct SenderGuard {
    live: Arc<AtomicUsize>,
}

impl Drop for SenderGuard {
    fn drop(&mut self) {
        self.live.fetch_sub(1, Ordering::SeqCst);
    }
}

struct SenderDeps {
    store: Arc<Store>,
    folders: Arc<dyn FolderExchange>,
    send_lock: Arc<TokioMutex<()>>,
}

async fn run_sender(
    deps: SenderDeps,
    writer: FrameWriter,
    mut cancel: watch::Receiver<bool>,
    _guard: SenderGuard,
    remote: DeviceId,
    advertised_index_id: u64,
    peer_entry: FolderState,
) {
    let folder = peer_entry.folder_id;
    let our_index_id = deps
        .store
        .folder_index_id(folder)
        .await
        .ok()
        .flatten()
        .unwrap_or(advertised_index_id);
    let mut incremental = peer_entry
        .progress
        .is_some_and(|(index_id, _)| index_id == our_index_id);
    if let Some((peer_index_id, peer_max_seq)) = peer_entry.progress
        && peer_index_id == our_index_id
    {
        let stale = match deps.store.index_sent(folder, &remote).await {
            Ok(Some((sent_index_id, sent_max_seq))) if sent_index_id == our_index_id => {
                peer_max_seq > sent_max_seq
            }
            _ => peer_max_seq > 0,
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
    loop {
        if *cancel.borrow_and_update() {
            return;
        }
        let batch = tokio::select! {
            batch = batches.recv() => match batch {
                Some(batch) => batch,
                None => return,
            },
            changed = cancel.changed() => {
                if changed.is_err() || *cancel.borrow_and_update() {
                    return;
                }
                continue;
            }
        };
        let mut batch = batch;
        batch.epoch = peer_entry.epoch;
        let tag = if incremental {
            TAG_INDEX_UPDATE
        } else {
            TAG_INDEX
        };
        if let Err(e) =
            send_records_then_batch(&writer, &mut cancel, &deps, &remote, folder, tag, batch).await
        {
            tracing::warn!("sending index for folder {folder} failed: {e}");
            return;
        }
    }
}

async fn send_records_then_batch(
    writer: &FrameWriter,
    cancel: &mut watch::Receiver<bool>,
    deps: &SenderDeps,
    remote: &DeviceId,
    folder: FolderId,
    tag: u8,
    batch: IndexBatch,
) -> Result<(), String> {
    let _records_first = deps.send_lock.lock().await;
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
        if *cancel.borrow_and_update() {
            return Ok(());
        }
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
        writer
            .send(TAG_REPLICAS, &frame)
            .await
            .map_err(|e| format!("record frame: {e}"))?;
    }
    if *cancel.borrow_and_update() {
        return Ok(());
    }
    deps.store
        .mark_index_sent(folder, remote, batch.index_id, batch.last_seq)
        .await
        .map_err(|e| format!("failed to record index_sent for folder {folder}: {e}"))?;
    writer
        .send(tag, &batch)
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
                _ => rseq > 0,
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
