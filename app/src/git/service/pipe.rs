use crate::util::sync::MutexExt;
use std::io;
use std::sync::Mutex;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::{Instant, sleep_until};

const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const CHUNK: usize = 64 * 1024;

enum CopyError {
    Read(io::Error),
    Write(io::Error),
}

pub(super) async fn proxy(
    request_from: impl AsyncRead + Unpin,
    request_to: impl AsyncWrite + Unpin,
    response_from: impl AsyncRead + Unpin,
    mut response_to: impl AsyncWrite + Unpin,
) -> io::Result<()> {
    let active = Mutex::new(Instant::now());
    let request = async {
        match copy(request_from, request_to, &active).await {
            Err(CopyError::Read(error)) => error,
            Ok(()) | Err(CopyError::Write(_)) => std::future::pending().await,
        }
    };
    let response = async {
        match copy(response_from, &mut response_to, &active).await {
            Ok(()) => Ok(()),
            Err(CopyError::Read(error) | CopyError::Write(error)) => Err(error),
        }
    };
    let idle = async {
        loop {
            let deadline = *active.locked() + IDLE_TIMEOUT;
            if Instant::now() >= deadline {
                return;
            }
            sleep_until(deadline).await;
        }
    };
    tokio::select! {
        biased;
        result = response => result,
        error = request => Err(error),
        () = idle => Err(io::ErrorKind::TimedOut.into()),
    }
}

async fn copy(
    mut from: impl AsyncRead + Unpin,
    mut to: impl AsyncWrite + Unpin,
    active: &Mutex<Instant>,
) -> Result<(), CopyError> {
    let mut buffer = vec![0u8; CHUNK];
    loop {
        let read = from.read(&mut buffer).await.map_err(CopyError::Read)?;
        *active.locked() = Instant::now();
        if read == 0 {
            return to.shutdown().await.map_err(CopyError::Write);
        }
        to.write_all(&buffer[..read])
            .await
            .map_err(CopyError::Write)?;
        to.flush().await.map_err(CopyError::Write)?;
        *active.locked() = Instant::now();
    }
}
