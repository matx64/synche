use super::link::{BoxRecv, BoxSend, Link, StreamTx};
use async_trait::async_trait;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{Mutex as TokioMutex, OwnedSemaphorePermit, Semaphore, mpsc, watch};

const CHANNEL_CAP: usize = 256;
const JITTER_MS: u64 = 4;
const FRAGMENT_GAP_MS: u64 = 1;

#[derive(Clone, Copy, Default)]
pub struct Sabotage {
    pub drop_every: Option<u32>,
    pub delay_ms: Option<u64>,
    pub kill_after_bytes: Option<u64>,
    pub fragment_after: Option<usize>,
    pub jitter_seed: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Dialer,
    Acceptor,
}

struct SimWire {
    dialer_out: StdMutex<Sabotage>,
    acceptor_out: StdMutex<Sabotage>,
}

impl SimWire {
    fn slot(&self, side: Side) -> &StdMutex<Sabotage> {
        match side {
            Side::Dialer => &self.dialer_out,
            Side::Acceptor => &self.acceptor_out,
        }
    }
}

pub struct SimPair {
    pub dialer: SimLink,
    pub acceptor: SimLink,
}

pub fn pair() -> SimPair {
    let (a_accept_tx, a_accept_rx) = mpsc::channel::<(BoxSend, BoxRecv)>(CHANNEL_CAP);
    let (b_accept_tx, b_accept_rx) = mpsc::channel::<(BoxSend, BoxRecv)>(CHANNEL_CAP);
    let (a_closed_tx, a_closed_rx) = watch::channel(false);
    let (b_closed_tx, b_closed_rx) = watch::channel(false);
    let wire = Arc::new(SimWire {
        dialer_out: StdMutex::new(Sabotage::default()),
        acceptor_out: StdMutex::new(Sabotage::default()),
    });
    let activity = Arc::new(AtomicU64::new(0));
    let dialer = SimLink {
        peer_accept: TokioMutex::new(Some(b_accept_tx.clone())),
        peer_accept_keep: StdMutex::new(Some(b_accept_tx)),
        partitioned: StdMutex::new(false),
        accept: TokioMutex::new(Some(a_accept_rx)),
        streams: Arc::new(StdMutex::new(Vec::new())),
        wire: wire.clone(),
        side: Side::Dialer,
        activity: activity.clone(),
        closed_rx: a_closed_rx,
        closed_tx: a_closed_tx.clone(),
        peer_closed_tx: b_closed_tx.clone(),
    };
    let acceptor = SimLink {
        peer_accept: TokioMutex::new(Some(a_accept_tx.clone())),
        peer_accept_keep: StdMutex::new(Some(a_accept_tx)),
        partitioned: StdMutex::new(false),
        accept: TokioMutex::new(Some(b_accept_rx)),
        streams: Arc::new(StdMutex::new(Vec::new())),
        wire,
        side: Side::Acceptor,
        activity,
        closed_rx: b_closed_rx,
        closed_tx: b_closed_tx,
        peer_closed_tx: a_closed_tx,
    };
    SimPair { dialer, acceptor }
}

enum Chunk {
    Data(Vec<u8>),
    Eof,
    Reset,
}

type DrainedWait = Pin<Box<dyn Future<Output = io::Result<OwnedSemaphorePermit>> + Send>>;

struct ChanTx {
    pipeline: mpsc::Sender<Chunk>,
    finished: bool,
    drained: Arc<Semaphore>,
    parked: Option<DrainedWait>,
    sabotage: Sabotage,
    writes: u32,
    sent_bytes: Arc<AtomicU64>,
    killed: bool,
}

fn notify_drained(drained: &Arc<Semaphore>) {
    if drained.available_permits() < CHANNEL_CAP {
        drained.add_permits(1);
    }
}

impl Drop for ChanTx {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.pipeline.try_send(Chunk::Eof);
        }
    }
}

impl StreamTx for ChanTx {
    fn reset_stream(&mut self) {
        self.finished = true;
        let _ = self.pipeline.try_send(Chunk::Reset);
    }
}

impl ChanTx {
    fn reset_error() -> io::Error {
        io::Error::new(io::ErrorKind::ConnectionReset, "stream was reset")
    }
}

async fn forward_pipeline(
    mut rx: mpsc::Receiver<Chunk>,
    tx: mpsc::Sender<Chunk>,
    drained: Arc<Semaphore>,
    activity: Arc<AtomicU64>,
    sabotage: Sabotage,
) {
    let mut jitter = sabotage.jitter_seed;
    while let Some(chunk) = rx.recv().await {
        activity.fetch_add(1, Ordering::Relaxed);
        notify_drained(&drained);
        let pieces: Vec<Chunk> = match chunk {
            Chunk::Data(data)
                if sabotage
                    .fragment_after
                    .is_some_and(|after| data.len() > after) =>
            {
                data.chunks(sabotage.fragment_after.unwrap_or(1))
                    .map(|piece| Chunk::Data(piece.to_vec()))
                    .collect()
            }
            other => vec![other],
        };
        for (index, piece) in pieces.into_iter().enumerate() {
            if let Some(ms) = sabotage.delay_ms {
                tokio::time::sleep(Duration::from_millis(ms)).await;
            }
            if let Some(state) = jitter.as_mut() {
                *state ^= *state << 13;
                *state ^= *state >> 7;
                *state ^= *state << 17;
                let ms = *state % JITTER_MS;
                if ms > 0 {
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                }
            }
            if index > 0 {
                tokio::time::sleep(Duration::from_millis(FRAGMENT_GAP_MS)).await;
            }
            if tx.send(piece).await.is_err() {
                return;
            }
            activity.fetch_add(1, Ordering::Relaxed);
            notify_drained(&drained);
        }
    }
}

impl AsyncWrite for ChanTx {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let me = self.get_mut();
        if me.killed {
            return Poll::Ready(Err(ChanTx::reset_error()));
        }
        if let Some(after) = me.sabotage.kill_after_bytes {
            let sent = me.sent_bytes.fetch_add(buf.len() as u64, Ordering::Relaxed);
            if sent + buf.len() as u64 > after {
                me.killed = true;
                let _ = me.pipeline.try_send(Chunk::Reset);
                return Poll::Ready(Err(ChanTx::reset_error()));
            }
        }
        if let Some(every) = me.sabotage.drop_every {
            me.writes += 1;
            if me.writes.is_multiple_of(every) {
                return Poll::Ready(Ok(buf.len()));
            }
        }
        match me.pipeline.try_send(Chunk::Data(buf.to_vec())) {
            Ok(()) => {
                me.parked = None;
                Poll::Ready(Ok(buf.len()))
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                if me.pipeline.capacity() > 0 {
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                if me.parked.is_none() {
                    let drained = me.drained.clone();
                    me.parked = Some(Box::pin(async move {
                        drained
                            .acquire_owned()
                            .await
                            .map_err(|e| io::Error::other(e.to_string()))
                    }));
                }
                match me
                    .parked
                    .as_mut()
                    .expect("drained wait is parked")
                    .as_mut()
                    .poll(cx)
                {
                    Poll::Ready(_) => {
                        me.parked = None;
                        cx.waker().wake_by_ref();
                        Poll::Pending
                    }
                    Poll::Pending => Poll::Pending,
                }
            }
            Err(mpsc::error::TrySendError::Closed(_)) => Poll::Ready(Err(ChanTx::reset_error())),
        }
    }

    fn poll_flush(self: std::pin::Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        self.finished = true;
        let _ = self.pipeline.try_send(Chunk::Eof);
        Poll::Ready(Ok(()))
    }
}

struct ChanRx {
    rx: mpsc::Receiver<Chunk>,
    buf: Vec<u8>,
    eof: bool,
    drained: Arc<Semaphore>,
}

impl ChanRx {
    fn connection_reset() -> io::Error {
        io::Error::new(io::ErrorKind::ConnectionReset, "connection closed")
    }
}

impl AsyncRead for ChanRx {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        if me.eof {
            return Poll::Ready(Ok(()));
        }
        if !me.buf.is_empty() {
            let take = me.buf.len().min(out.remaining());
            let data = me.buf.drain(..take).collect::<Vec<u8>>();
            out.put_slice(&data);
            return Poll::Ready(Ok(()));
        }
        match std::pin::Pin::new(&mut me.rx).poll_recv(cx) {
            Poll::Ready(Some(Chunk::Data(data))) => {
                let take = data.len().min(out.remaining());
                out.put_slice(&data[..take]);
                me.buf.extend_from_slice(&data[take..]);
                notify_drained(&me.drained);
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Some(Chunk::Eof)) => {
                me.eof = true;
                notify_drained(&me.drained);
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Some(Chunk::Reset)) => {
                notify_drained(&me.drained);
                Poll::Ready(Err(ChanRx::connection_reset()))
            }
            Poll::Ready(None) => {
                me.eof = true;
                notify_drained(&me.drained);
                Poll::Ready(Ok(()))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

pub struct SimLink {
    peer_accept: TokioMutex<Option<mpsc::Sender<(BoxSend, BoxRecv)>>>,
    peer_accept_keep: StdMutex<Option<mpsc::Sender<(BoxSend, BoxRecv)>>>,
    partitioned: StdMutex<bool>,
    accept: TokioMutex<Option<mpsc::Receiver<(BoxSend, BoxRecv)>>>,
    streams: Arc<StdMutex<Vec<mpsc::Sender<Chunk>>>>,
    wire: Arc<SimWire>,
    side: Side,
    activity: Arc<AtomicU64>,
    closed_rx: watch::Receiver<bool>,
    closed_tx: watch::Sender<bool>,
    peer_closed_tx: watch::Sender<bool>,
}

impl SimLink {
    pub fn wire_activity(&self) -> u64 {
        self.activity.load(Ordering::Relaxed)
    }
    pub fn set_outbound(&self, sabotage: Sabotage) {
        *self.wire.slot(self.side).lock().expect("sim wire lock") = sabotage;
    }

    pub fn partition(&self) {
        if let Ok(mut peer) = self.peer_accept.try_lock() {
            peer.take();
        }
        *self.partitioned.lock().expect("sim partition lock") = true;
    }

    pub fn heal(&self) {
        let mut partitioned = self.partitioned.lock().expect("sim partition lock");
        if !*partitioned {
            return;
        }
        if let Ok(mut peer) = self.peer_accept.try_lock()
            && peer.is_none()
            && let Some(restored) = self
                .peer_accept_keep
                .lock()
                .expect("sim partition lock")
                .clone()
        {
            *peer = Some(restored);
        }
        *partitioned = false;
    }

    fn open(&self) -> io::Result<(BoxSend, BoxRecv)> {
        let (a_to_b_tx, a_to_b_rx) = mpsc::channel::<Chunk>(CHANNEL_CAP);
        let (b_to_a_tx, b_to_a_rx) = mpsc::channel::<Chunk>(CHANNEL_CAP);
        self.streams
            .lock()
            .expect("sim streams lock")
            .extend([a_to_b_tx.clone(), b_to_a_tx.clone()]);
        let local_drained = Arc::new(Semaphore::new(0));
        let remote_drained = Arc::new(Semaphore::new(0));
        let streams = self.streams.lock().expect("sim streams lock").len() as u64;
        let mut local_sabotage = *self.wire.slot(self.side).lock().expect("sim wire lock");
        let peer_side = match self.side {
            Side::Dialer => Side::Acceptor,
            Side::Acceptor => Side::Dialer,
        };
        let mut peer_sabotage = *self.wire.slot(peer_side).lock().expect("sim wire lock");
        for sabotage in [&mut local_sabotage, &mut peer_sabotage] {
            if let Some(seed) = sabotage.jitter_seed.as_mut() {
                *seed = (*seed ^ streams.wrapping_mul(0x9E37_79B9_7F4A_7C15)) | 1;
            }
        }
        let (local_pipeline_tx, local_pipeline_rx) = mpsc::channel::<Chunk>(CHANNEL_CAP);
        let (remote_pipeline_tx, remote_pipeline_rx) = mpsc::channel::<Chunk>(CHANNEL_CAP);
        tokio::spawn(forward_pipeline(
            local_pipeline_rx,
            a_to_b_tx.clone(),
            local_drained.clone(),
            self.activity.clone(),
            local_sabotage,
        ));
        tokio::spawn(forward_pipeline(
            remote_pipeline_rx,
            b_to_a_tx.clone(),
            remote_drained.clone(),
            self.activity.clone(),
            peer_sabotage,
        ));
        let local_tx = ChanTx {
            pipeline: local_pipeline_tx,
            finished: false,
            drained: local_drained.clone(),
            parked: None,
            sabotage: local_sabotage,
            writes: 0,
            sent_bytes: Arc::new(AtomicU64::new(0)),
            killed: false,
        };
        let local_rx = ChanRx {
            rx: b_to_a_rx,
            buf: Vec::new(),
            eof: false,
            drained: remote_drained.clone(),
        };
        let remote_pair: (BoxSend, BoxRecv) = (
            Box::new(ChanTx {
                pipeline: remote_pipeline_tx,
                finished: false,
                drained: remote_drained,
                parked: None,
                sabotage: peer_sabotage,
                writes: 0,
                sent_bytes: Arc::new(AtomicU64::new(0)),
                killed: false,
            }),
            Box::new(ChanRx {
                rx: a_to_b_rx,
                buf: Vec::new(),
                eof: false,
                drained: local_drained,
            }),
        );
        let mut peer = self
            .peer_accept
            .try_lock()
            .map_err(|_| io::Error::new(io::ErrorKind::WouldBlock, "peer busy"))?;
        match peer.as_mut() {
            Some(sender) => sender
                .try_send(remote_pair)
                .map_err(|_| io::Error::new(io::ErrorKind::NotConnected, "peer is closed"))?,
            None => {
                return Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "peer is closed",
                ));
            }
        }
        Ok((Box::new(local_tx), Box::new(local_rx)))
    }

    pub fn close(&self) {
        if let Ok(mut peer) = self.peer_accept.try_lock() {
            peer.take();
        }
        if let Ok(mut keep) = self.peer_accept_keep.lock() {
            keep.take();
        }
        if let Ok(mut streams) = self.streams.lock() {
            for sender in streams.drain(..) {
                let _ = sender.try_send(Chunk::Reset);
            }
        }
        let _ = self.closed_tx.send(true);
        let _ = self.peer_closed_tx.send(true);
    }
}

impl Drop for SimLink {
    fn drop(&mut self) {
        self.close();
    }
}

#[async_trait]
impl Link for SimLink {
    async fn open_bi(&self) -> io::Result<(BoxSend, BoxRecv)> {
        self.open()
    }

    async fn accept_bi(&self) -> io::Result<(BoxSend, BoxRecv)> {
        let mut guard = self.accept.lock().await;
        let Some(receiver) = guard.as_mut() else {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "link is closed",
            ));
        };
        receiver
            .recv()
            .await
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "peer is closed"))
    }

    async fn closed(&self) {
        let mut guard = self.closed_rx.clone();
        loop {
            if *guard.borrow() {
                return;
            }
            if guard.changed().await.is_err() {
                return;
            }
        }
    }

    fn close(&self) {
        SimLink::close(self);
    }
}
