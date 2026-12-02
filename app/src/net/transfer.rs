use super::codec::{self, CodecError, TAG_REQUEST, TAG_RESPONSE};
use super::link::{BoxRecv, BoxSend, Link};
use super::messages::{Close, Request, Response};
use super::session::{CloseSignal, FolderExchange, Violations};
use crate::model::{DeviceId, FolderId};
use crate::util::hash::ContentHash;
use async_trait::async_trait;
use std::io;
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Semaphore;
use tokio::time::timeout;

pub const STREAM_FILE: u8 = 1;
pub const STREAM_GIT: u8 = 2;
pub const STREAM_PING: u8 = 15;
pub const MAX_INBOUND_TRANSFERS: usize = 8;
pub const TRANSFER_CHUNK: usize = 256 * 1024;
pub const TRANSFER_STALL: Duration = Duration::from_secs(60);
pub const PING_TIMEOUT: Duration = Duration::from_secs(10);

pub const PING_PERMITS: usize = 4;

#[derive(Clone)]
pub struct DepsForStreams {
    pub folders: Arc<dyn FolderExchange>,
    pub files: Arc<dyn FileServer>,
    pub close_signal: CloseSignal,
    pub permits: Arc<Semaphore>,
    pub ping_permits: Arc<Semaphore>,
    pub admitted: tokio::sync::watch::Receiver<bool>,
}

#[async_trait]
pub trait FileServer: Send + Sync {
    async fn lookup(&self, folder: FolderId, hash: &ContentHash) -> Option<u64>;
    async fn stream(
        &self,
        folder: FolderId,
        hash: &ContentHash,
        offset: u64,
        tx: &mut BoxSend,
    ) -> io::Result<()>;
}

pub(super) async fn dispatch_stream(
    mut deps: DepsForStreams,
    peer: DeviceId,
    violations: Violations,
    tx: BoxSend,
    mut rx: BoxRecv,
) {
    let mut type_byte = [0u8; 1];
    if rx.read_exact(&mut type_byte).await.is_err() {
        return;
    }
    if type_byte[0] != STREAM_PING && !*deps.admitted.borrow_and_update() {
        let mut tx = tx;
        tx.reset_stream();
        return;
    }
    match type_byte[0] {
        STREAM_FILE => serve_transfer(&deps, peer, violations, tx, rx).await,
        STREAM_PING => {
            let Some(_permit) = deps.ping_permits.acquire().await.ok() else {
                return;
            };
            let mut tx = tx;
            let mut payload = [0u8; 1];
            if timeout(PING_TIMEOUT, rx.read_exact(&mut payload))
                .await
                .is_err()
            {
                return;
            }
            let _ = tx.write_all(&payload).await;
        }
        STREAM_GIT => {
            let mut tx = tx;
            tx.reset_stream();
            tracing::warn!("peer opened a git stream without the git capability");
            if violations.record("git stream without the capability").await {
                deps.close_signal.signal(Close::ProtocolError);
            }
        }
        other => {
            let mut tx = tx;
            tx.reset_stream();
            tracing::warn!("peer opened a stream of unknown type {other}");
            if violations.record("unknown stream type").await {
                deps.close_signal.signal(Close::ProtocolError);
            }
        }
    }
}

async fn serve_transfer(
    deps: &DepsForStreams,
    peer: DeviceId,
    violations: Violations,
    tx: BoxSend,
    mut rx: BoxRecv,
) {
    let folders = &deps.folders;
    let files = &deps.files;
    let close_signal = &deps.close_signal;
    let mut tx = tx;
    let (tag, payload) = match codec::read_frame(&mut rx).await {
        Ok(frame) => frame,
        Err(e) => {
            tracing::warn!("malformed request frame on a transfer stream: {e}");
            return;
        }
    };
    if tag != TAG_REQUEST {
        tracing::warn!("unexpected tag {tag} on a transfer stream");
        return;
    }
    let request: Request = match postcard::from_bytes(&payload) {
        Ok(request) => request,
        Err(e) => {
            tracing::warn!("malformed request payload on a transfer stream: {e}");
            return;
        }
    };
    let Some(_permit) = deps.permits.acquire().await.ok() else {
        let _ = respond(&mut tx, &Response::Busy).await;
        return;
    };
    if !folders.shared(&peer, request.folder_id) {
        let _ = respond(&mut tx, &Response::Unshared).await;
        if violations.record("request for an unshared folder").await {
            close_signal.signal(Close::ProtocolError);
        }
        return;
    }
    let Some(size) = files.lookup(request.folder_id, &request.hash).await else {
        let _ = respond(&mut tx, &Response::NotAvailable).await;
        return;
    };
    if respond(&mut tx, &Response::Ok { size }).await.is_err() {
        return;
    }
    let streamed = tokio::select! {
        result = files.stream(request.folder_id, &request.hash, request.offset, &mut tx) => Some(result),
        _ = close_signal.wait() => None,
    };
    match streamed {
        None => {
            tx.reset_stream();
            return;
        }
        Some(Err(e)) => {
            tracing::warn!("serving content failed: {e}");
            return;
        }
        Some(Ok(())) => {}
    }
    let _ = tx.shutdown().await;
}

async fn respond(tx: &mut BoxSend, response: &Response) -> Result<(), CodecError> {
    let payload =
        postcard::to_allocvec(response).map_err(|_| CodecError::EncodeTooLarge(TAG_RESPONSE))?;
    codec::write_frame(tx, TAG_RESPONSE, &payload).await
}

#[derive(Debug, Error)]
pub enum PullError {
    #[error("peer does not hold the content")]
    NotAvailable,
    #[error("folder is not shared with the peer")]
    Unshared,
    #[error("peer is busy")]
    Busy,
    #[error("peer sent fewer or more bytes than the remaining size")]
    SizeMismatch,
    #[error("transfer sent more bytes than the advertised size")]
    TooManyBytes,
    #[error("transfer content does not match the requested hash")]
    HashMismatch,
    #[error("transfer stalled or the stream broke")]
    Protocol,
    #[error("local write failed")]
    Io(#[from] io::Error),
}

pub async fn pull<W: AsyncWrite + Unpin>(
    link: &dyn Link,
    folder: FolderId,
    hash: &ContentHash,
    offset: u64,
    expected_size: u64,
    hasher: &mut blake3::Hasher,
    sink: &mut W,
) -> Result<u64, PullError> {
    let (mut tx, mut rx) = link.open_bi().await?;
    let request = Request {
        folder_id: folder,
        hash: *hash,
        offset,
    };
    let payload = postcard::to_allocvec(&request).map_err(|_| PullError::Protocol)?;
    tx.write_all(&[STREAM_FILE]).await?;
    codec::write_frame(&mut tx, TAG_REQUEST, &payload)
        .await
        .map_err(|_| PullError::Protocol)?;
    let response = match timeout(TRANSFER_STALL, codec::read_frame(&mut rx)).await {
        Err(_) => return Err(PullError::Protocol),
        Ok(Err(_)) => return Err(PullError::Protocol),
        Ok(Ok((tag, payload))) => {
            if tag != TAG_RESPONSE {
                return Err(PullError::Protocol);
            }
            postcard::from_bytes::<Response>(&payload).map_err(|_| PullError::Protocol)?
        }
    };
    let size = match response {
        Response::Ok { size } if size == expected_size => size,
        Response::Ok { size } => {
            tracing::warn!("peer advertised {size} bytes but we expected {expected_size}");
            return Err(PullError::SizeMismatch);
        }
        Response::NotAvailable => return Err(PullError::NotAvailable),
        Response::Unshared => return Err(PullError::Unshared),
        Response::Busy => return Err(PullError::Busy),
    };
    let Some(remaining) = size.checked_sub(offset) else {
        return Err(PullError::SizeMismatch);
    };
    let mut received = 0u64;
    let mut buf = vec![0u8; TRANSFER_CHUNK];
    while received < remaining {
        let want = (remaining - received).min(buf.len() as u64) as usize;
        match timeout(TRANSFER_STALL, rx.read_exact(&mut buf[..want])).await {
            Err(_) => return Err(PullError::Protocol),
            Ok(Err(_)) => return Err(PullError::SizeMismatch),
            Ok(Ok(_)) => {}
        }
        hasher.update(&buf[..want]);
        sink.write_all(&buf[..want]).await?;
        received += want as u64;
    }
    sink.flush().await?;
    let mut extra = [0u8; 1];
    match timeout(TRANSFER_STALL, rx.read(&mut extra)).await {
        Err(_) => return Err(PullError::Protocol),
        Ok(Err(_)) => return Err(PullError::Io(io::ErrorKind::ConnectionReset.into())),
        Ok(Ok(0)) => {}
        Ok(Ok(_)) => return Err(PullError::TooManyBytes),
    }
    if hasher.finalize().as_bytes() != hash {
        return Err(PullError::HashMismatch);
    }
    Ok(size)
}
