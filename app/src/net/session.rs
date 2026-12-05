use super::codec::{self, CodecError, TAG_CLOSE, TAG_FOLDERS, TAG_HELLO, TAG_REPLICAS};
use super::exchange::{Exchange, ExchangeArgs};
use super::link::{BoxRecv, BoxSend, Link};
use super::messages::{
    CAP_GIT, Close, ControlMsg, FOLDERS_SPLIT_BYTES, FolderState, Folders, Hello, IndexBatch,
    MAX_RECORDS_PER_FRAME, PROTOCOL_VERSION, Replicas,
};
pub use super::registry::{Claim, ClaimHandle, DUPLICATED_IDENTITY_ERROR, SessionSet};
pub use super::session_types::{Applied, CloseSignal, Published, Violations};
use super::transfer::{DepsForStreams, dispatch_stream};
pub use super::transfer::{
    FileServer, MAX_INBOUND_TRANSFERS, PullError, STREAM_FILE, STREAM_GIT, STREAM_PING, pull,
};
use crate::identity::{Admission, ConnPath, TrustStore, fresh_instance, now_unix_ms};
use crate::model::{DeviceId, FolderId};
use crate::store::{Store, VerifiedRecord};
use async_trait::async_trait;
use std::collections::HashSet;
use std::io;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::sync::{Notify, Semaphore, broadcast, mpsc, watch};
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
    pub admitted: Option<tokio::sync::mpsc::Sender<()>>,
}

pub struct SessionRuntime {
    pub remote: DeviceId,
    pub violations: Violations,
    pub permits: Arc<Semaphore>,
    pub ping_permits: Arc<Semaphore>,
    pub close_signal: CloseSignal,
    pub sender_live: Arc<AtomicUsize>,
    pub records_pending: Arc<RecordsPending>,
    closing_at: OnceLock<Instant>,
}

pub struct RecordsPending {
    set: Mutex<Vec<crate::model::ReplicaId>>,
    notify: Notify,
}

impl RecordsPending {
    fn new() -> Self {
        Self {
            set: Mutex::new(Vec::new()),
            notify: Notify::new(),
        }
    }

    fn extend(&self, replicas: &[crate::model::ReplicaId]) {
        let mut set = self.set.lock().unwrap();
        for replica in replicas {
            if !set.contains(replica) {
                set.push(*replica);
            }
        }
    }

    fn take(&self) -> Vec<crate::model::ReplicaId> {
        std::mem::take(&mut self.set.lock().unwrap())
    }
}

fn spawn_records_worker(rt: &SessionRuntime, deps: &SessionDeps) {
    let pending = Arc::downgrade(&rt.records_pending);
    let folders = deps.folders.clone();
    tokio::spawn(async move {
        while let Some(state) = pending.upgrade() {
            state.notify.notified().await;
            let batch = state.take();
            if !batch.is_empty() {
                folders.records_stored(&batch).await;
            }
        }
    });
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
    ) -> mpsc::Receiver<IndexBatch>;
    async fn forward_batch(&self, peer: &DeviceId, batch: IndexBatch) -> Applied;
    async fn entry(&self, peer: &DeviceId, folder: FolderId) -> Option<FolderState> {
        let _ = (peer, folder);
        None
    }
    fn published(&self, peer: &DeviceId, folder: FolderId) -> Option<Published> {
        let _ = (peer, folder);
        None
    }
    fn shared_folders(&self, peer: &DeviceId) -> Vec<FolderId> {
        let _ = peer;
        Vec::new()
    }
    fn changes(&self) -> Option<watch::Receiver<u64>> {
        None
    }
    async fn index_rotated(&self, folder: FolderId) {
        let _ = folder;
    }
    async fn records_stored(&self, replicas: &[crate::model::ReplicaId]) {
        let _ = replicas;
    }
    async fn peer_ready(&self, peer: &DeviceId, folder: FolderId) {
        let _ = (peer, folder);
    }
    async fn vouches_changed(&self, peer: &DeviceId, folder: FolderId) -> bool {
        let _ = (peer, folder);
        false
    }

    fn offer(&self, peer: &DeviceId, entry: &FolderState) {
        let _ = (peer, entry);
    }

    fn resync_requests(&self) -> Option<broadcast::Receiver<DeviceId>> {
        None
    }
}

#[derive(Clone)]
pub(super) struct FrameWriter {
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
    pub(super) async fn send<T: serde::Serialize>(
        &self,
        tag: u8,
        msg: &T,
    ) -> Result<(), CodecError> {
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
        records_pending: Arc::new(RecordsPending::new()),
        closing_at: OnceLock::new(),
    };
    spawn_records_worker(&rt, &deps);
    let resyncs = deps.folders.resync_requests();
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
    let (claim, greeting) = match admission {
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
    end = exchange(&mut control, &remote, &deps, claim, greeting, &rt, resyncs).await;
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

#[derive(Clone, Copy)]
struct Greeting {
    our_claim: Option<(u64, u64)>,
    peer_claim: Option<(u64, u64)>,
}

type Handshake = (ClaimHandle, Greeting);

async fn handshake(
    control: &mut Control,
    link: &Arc<dyn Link>,
    remote: &DeviceId,
    outbound: bool,
    deps: &SessionDeps,
    admit_deadline: Instant,
) -> Result<Handshake, SessionEnd> {
    let mut failed = SessionEnd::default();
    let resync_pending = deps.store.has_resync_pending(remote).await.unwrap_or(false);
    let our_claim = if resync_pending {
        None
    } else {
        deps.store.replicas_have(remote).await.unwrap_or(None)
    };
    let hello = Hello {
        protocol: PROTOCOL_VERSION,
        app_version: deps.config.app_version.clone(),
        device_name: deps.config.device_name.clone(),
        capabilities: deps.config.capabilities,
        instance: deps.config.instance,
        replicas_have: our_claim,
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
            if let Some(admitted) = &deps.admitted {
                let _ = admitted.send(()).await;
            }
            if resync_pending && let Err(e) = deps.store.clear_resync_pending(remote).await {
                tracing::warn!("could not clear the resync mark for {remote}: {e}");
            }
            if peer_hello.capabilities & CAP_GIT != 0 {
                tracing::debug!("peer {remote} advertises the git capability");
            }
            let greeting = Greeting {
                our_claim,
                peer_claim: peer_hello.replicas_have,
            };
            Ok((handle, greeting))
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
    rt: &SessionRuntime,
    greeting: Greeting,
) -> Result<(Vec<FolderState>, Vec<FolderState>), SessionEnd> {
    let mut end = SessionEnd::default();
    if let Err(e) = send_records(control, deps, remote, greeting.peer_claim).await {
        note_peer_close(control, &mut end).await;
        if end.received.is_none() {
            end.problem = Some(e);
        }
        return Err(end);
    }
    let advertised = deps.folders.advertise(remote).await;
    if let Err(e) = send_folder_frames(control, advertised.clone()).await {
        note_peer_close(control, &mut end).await;
        if end.received.is_none() {
            end.problem = Some(e);
        }
        return Err(end);
    }
    let mut incoming: Vec<FolderState> = Vec::new();
    let mut resend_keys: Vec<DeviceId> = Vec::new();
    let mut full_resend = greeting.our_claim.is_none();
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
            ControlMsg::Replicas(frame) => {
                full_resend |= greeting
                    .our_claim
                    .is_some_and(|(records_id, _)| records_id != frame.records_id);
                if let Some(keys) = ingest_records(deps, rt, remote, &frame).await {
                    for key in keys {
                        if !resend_keys.contains(&key) {
                            resend_keys.push(key);
                        }
                    }
                }
            }
            ControlMsg::Folders(frame) if !frame.partial => {
                incoming.extend(frame.folders);
                if incoming.len() > MAX_PEER_FOLDERS {
                    end.sent = send_close(control, Close::ProtocolError).await;
                    return Err(end);
                }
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
    if full_resend && let Err(e) = deps.store.complete_resend_from(remote, &resend_keys).await {
        tracing::warn!("could not settle the resend from {remote}: {e}");
    }
    Ok((advertised, incoming))
}

async fn exchange(
    control: &mut Control,
    remote: &DeviceId,
    deps: &SessionDeps,
    claim: ClaimHandle,
    greeting: Greeting,
    rt: &SessionRuntime,
    resyncs: Option<broadcast::Receiver<DeviceId>>,
) -> SessionEnd {
    let pre = tokio::select! {
        result = pre_steady(control, remote, deps, rt, greeting) => Ok(result),
        close = rt.close_signal.wait() => Err(close),
        close = deps.close_signal.wait() => Err(close),
        eject = claim.ejected() => Err(eject),
    };
    let (advertised, incoming) = match pre {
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
    let state = Exchange::new(ExchangeArgs {
        remote: *remote,
        store: deps.store.clone(),
        trust: deps.trust.clone(),
        folders: deps.folders.clone(),
        writer: writer.clone(),
        advertised,
        senders_live: rt.sender_live.clone(),
    });
    let mut peer = PeerSide {
        exchange: state,
        ever_shared: HashSet::new(),
    };
    let folder_changes = deps.folders.changes();
    if let Some(close) = apply_folder_entries(deps, &mut peer, incoming, rt, &claim).await {
        return SessionEnd {
            sent: close_after_cancel(&writer, &peer, rt, close).await,
            ..SessionEnd::default()
        };
    }
    let publisher = tokio::spawn(peer.exchange.clone().run());
    let end = steady_loop(
        writer,
        control.take_rx(),
        deps,
        rt,
        claim,
        peer,
        SteadyWatches {
            resyncs,
            folder_changes,
        },
    )
    .await;
    publisher.abort();
    end
}

struct PeerSide {
    exchange: Arc<Exchange>,
    ever_shared: HashSet<FolderId>,
}

struct SteadyWatches {
    resyncs: Option<broadcast::Receiver<DeviceId>>,
    folder_changes: Option<watch::Receiver<u64>>,
}

async fn steady_loop(
    writer: FrameWriter,
    rx: Option<BoxRecv>,
    deps: &SessionDeps,
    rt: &SessionRuntime,
    claim: ClaimHandle,
    mut peer: PeerSide,
    mut watches: SteadyWatches,
) -> SessionEnd {
    let mut end = SessionEnd::default();
    let remote = rt.remote;
    let Some(rx) = rx else {
        end.problem = Some("control receive side already taken".to_string());
        peer.exchange.cancel_senders();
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

async fn close_after_cancel(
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

async fn apply_folder_entries(
    deps: &SessionDeps,
    peer: &mut PeerSide,
    entries: Vec<FolderState>,
    rt: &SessionRuntime,
    claim: &ClaimHandle,
) -> Option<Close> {
    let remote = peer.exchange.remote;
    for entry in entries {
        let folder = entry.folder_id;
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

async fn ingest_records(
    deps: &SessionDeps,
    rt: &SessionRuntime,
    remote: &DeviceId,
    frame: &Replicas,
) -> Option<Vec<DeviceId>> {
    let mut verified = Vec::with_capacity(frame.records.len());
    for record in &frame.records {
        match VerifiedRecord::verify(*record) {
            Ok(record) => verified.push(record),
            Err(e) => tracing::warn!("dropping replica record from {remote}: {e}"),
        }
    }
    let ingested = match deps
        .store
        .ingest_records(remote, frame.records_id, frame.last_rseq, &verified)
        .await
    {
        Ok(ingested) => ingested,
        Err(e) => {
            tracing::warn!("could not store replica records from {remote}: {e}");
            return None;
        }
    };
    for id in &ingested.collisions {
        tracing::warn!("replica record collision from {remote}: id {id:x}");
    }
    if !ingested.replicas.is_empty()
        && let Err(e) = deps
            .store
            .enforce_untrusted_caps(&deps.trust.accepted_keys(), crate::identity::now_unix_ms())
            .await
    {
        tracing::warn!("untrusted record cap enforcement failed: {e}");
    }
    if !ingested.replicas.is_empty() {
        rt.records_pending.extend(&ingested.replicas);
        rt.records_pending.notify.notify_one();
    }
    (!ingested.keys.is_empty()).then_some(ingested.keys)
}
