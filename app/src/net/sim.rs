use super::link::{BoxRecv, BoxSend, Link};
use async_trait::async_trait;
use std::io;
use std::sync::{Arc, Mutex as StdMutex};
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{Mutex as TokioMutex, mpsc, watch};

const CHANNEL_CAP: usize = 256;

pub struct SimPair {
    pub dialer: SimLink,
    pub acceptor: SimLink,
}

pub fn pair() -> SimPair {
    let (a_accept_tx, a_accept_rx) = mpsc::channel::<(BoxSend, BoxRecv)>(CHANNEL_CAP);
    let (b_accept_tx, b_accept_rx) = mpsc::channel::<(BoxSend, BoxRecv)>(CHANNEL_CAP);
    let (a_closed_tx, a_closed_rx) = watch::channel(false);
    let (b_closed_tx, b_closed_rx) = watch::channel(false);
    let dialer = SimLink {
        peer_accept: TokioMutex::new(Some(b_accept_tx)),
        accept: TokioMutex::new(Some(a_accept_rx)),
        streams: Arc::new(StdMutex::new(Vec::new())),
        closed_rx: a_closed_rx,
        closed_tx: a_closed_tx.clone(),
        peer_closed_tx: b_closed_tx.clone(),
    };
    let acceptor = SimLink {
        peer_accept: TokioMutex::new(Some(a_accept_tx)),
        accept: TokioMutex::new(Some(b_accept_rx)),
        streams: Arc::new(StdMutex::new(Vec::new())),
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

struct ChanTx {
    tx: mpsc::Sender<Chunk>,
    finished: bool,
}

impl Drop for ChanTx {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.tx.try_send(Chunk::Reset);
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
        match me.tx.try_send(Chunk::Data(buf.to_vec())) {
            Ok(()) => Poll::Ready(Ok(buf.len())),
            Err(mpsc::error::TrySendError::Full(_)) => {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
            Err(mpsc::error::TrySendError::Closed(_)) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "peer is gone",
            ))),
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
        let _ = self.tx.try_send(Chunk::Eof);
        Poll::Ready(Ok(()))
    }
}

struct ChanRx {
    rx: mpsc::Receiver<Chunk>,
    buf: Vec<u8>,
    eof: bool,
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
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Some(Chunk::Eof)) => {
                me.eof = true;
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Some(Chunk::Reset)) => Poll::Ready(Err(ChanRx::connection_reset())),
            Poll::Ready(None) => {
                me.eof = true;
                Poll::Ready(Ok(()))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

pub struct SimLink {
    peer_accept: TokioMutex<Option<mpsc::Sender<(BoxSend, BoxRecv)>>>,
    accept: TokioMutex<Option<mpsc::Receiver<(BoxSend, BoxRecv)>>>,
    streams: Arc<StdMutex<Vec<mpsc::Sender<Chunk>>>>,
    closed_rx: watch::Receiver<bool>,
    closed_tx: watch::Sender<bool>,
    peer_closed_tx: watch::Sender<bool>,
}

impl SimLink {
    fn open(&self) -> io::Result<(BoxSend, BoxRecv)> {
        let (a_to_b_tx, a_to_b_rx) = mpsc::channel::<Chunk>(CHANNEL_CAP);
        let (b_to_a_tx, b_to_a_rx) = mpsc::channel::<Chunk>(CHANNEL_CAP);
        self.streams
            .lock()
            .expect("sim streams lock")
            .extend([a_to_b_tx.clone(), b_to_a_tx.clone()]);
        let local_tx = ChanTx {
            tx: a_to_b_tx,
            finished: false,
        };
        let local_rx = ChanRx {
            rx: b_to_a_rx,
            buf: Vec::new(),
            eof: false,
        };
        let remote_pair: (BoxSend, BoxRecv) = (
            Box::new(ChanTx {
                tx: b_to_a_tx,
                finished: false,
            }),
            Box::new(ChanRx {
                rx: a_to_b_rx,
                buf: Vec::new(),
                eof: false,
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
