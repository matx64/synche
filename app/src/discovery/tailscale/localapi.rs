use http_body_util::{BodyExt, Empty};
use hyper::body::{Bytes, Incoming};
use hyper::{Request, header};
use hyper_util::rt::TokioIo;
use std::path::PathBuf;
use thiserror::Error;

#[cfg(unix)]
pub const DEFAULT_SOCKET: &str = "/var/run/tailscale/tailscaled.sock";
#[cfg(windows)]
pub const DEFAULT_SOCKET: &str = r"\\.\pipe\ProtectedPrefix\Administrators\Tailscale\tailscaled";
pub const WATCH_MASK: u32 = 53250;
pub const MAX_STATUS_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_WHOIS_BYTES: usize = 1024 * 1024;
pub const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
const HOST: &str = "local-tailscaled.sock";

#[derive(Debug, Error)]
pub enum ApiError {
    #[error("tailscaled is not reachable: {0}")]
    Unavailable(String),
    #[error("tailscaled answered with HTTP {0}")]
    Status(u16),
    #[error("tailscaled connection failed: {0}")]
    Transport(String),
    #[error("tailscaled sent an oversized payload")]
    Oversized,
}

#[derive(Debug, Clone)]
pub struct LocalApi {
    socket: PathBuf,
}

impl Default for LocalApi {
    fn default() -> Self {
        Self::new(PathBuf::from(DEFAULT_SOCKET))
    }
}

impl LocalApi {
    pub fn new(socket: PathBuf) -> Self {
        Self { socket }
    }

    pub async fn status(&self) -> Result<Vec<u8>, ApiError> {
        self.read_all("/localapi/v0/status", MAX_STATUS_BYTES).await
    }

    pub async fn whois(&self, addr: std::net::SocketAddr) -> Result<Vec<u8>, ApiError> {
        self.read_all(&format!("/localapi/v0/whois?addr={addr}"), MAX_WHOIS_BYTES)
            .await
    }

    async fn read_all(&self, path: &str, cap: usize) -> Result<Vec<u8>, ApiError> {
        let mut body = self.get(path).await?;
        let mut out = Vec::new();
        while let Some(chunk) = body.next_chunk().await? {
            if out.len() + chunk.len() > cap {
                return Err(ApiError::Oversized);
            }
            out.extend_from_slice(&chunk);
        }
        Ok(out)
    }

    pub async fn watch(&self) -> Result<LineStream, ApiError> {
        let body = self
            .get(&format!("/localapi/v0/watch-ipn-bus?mask={WATCH_MASK}"))
            .await?;
        Ok(LineStream {
            body,
            buf: Vec::new(),
            scan: 0,
            done: false,
        })
    }

    async fn get(&self, path: &str) -> Result<Body, ApiError> {
        imp::get(&self.socket, HOST, path).await
    }
}

pub struct Body {
    inner: Incoming,
}

impl Body {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, ApiError> {
        loop {
            match self.inner.frame().await {
                None => return Ok(None),
                Some(Err(e)) => return Err(ApiError::Transport(e.to_string())),
                Some(Ok(frame)) => {
                    if let Ok(data) = frame.into_data() {
                        return Ok(Some(data.to_vec()));
                    }
                }
            }
        }
    }
}

async fn request<S>(stream: S, host: &str, path: &str) -> Result<Body, ApiError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|e| ApiError::Transport(e.to_string()))?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let request = Request::builder()
        .method("GET")
        .uri(path)
        .header(header::HOST, host)
        .body(Empty::<Bytes>::new())
        .map_err(|e| ApiError::Transport(e.to_string()))?;
    let response = sender
        .send_request(request)
        .await
        .map_err(|e| ApiError::Transport(e.to_string()))?;
    if !response.status().is_success() {
        return Err(ApiError::Status(response.status().as_u16()));
    }
    Ok(Body {
        inner: response.into_body(),
    })
}

pub struct LineStream {
    body: Body,
    buf: Vec<u8>,
    scan: usize,
    done: bool,
}

impl LineStream {
    pub async fn next_line(&mut self) -> Result<Option<Vec<u8>>, ApiError> {
        loop {
            if let Some(pos) = self.buf[self.scan..].iter().position(|b| *b == b'\n') {
                let pos = self.scan + pos;
                let mut line: Vec<u8> = self.buf.drain(..=pos).collect();
                line.pop();
                self.scan = 0;
                if line.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                return Ok(Some(line));
            }
            self.scan = self.buf.len();
            if self.buf.len() > MAX_LINE_BYTES {
                return Err(ApiError::Oversized);
            }
            if self.done {
                return Ok(None);
            }
            match self.body.next_chunk().await? {
                Some(chunk) => self.buf.extend_from_slice(&chunk),
                None => {
                    self.done = true;
                    if self.buf.iter().all(u8::is_ascii_whitespace) {
                        return Ok(None);
                    }
                    self.buf.push(b'\n');
                }
            }
        }
    }
}

#[cfg(unix)]
mod imp {
    use super::{ApiError, Body};
    use std::io::ErrorKind;
    use std::path::Path;
    use tokio::net::UnixStream;

    pub async fn get(socket: &Path, host: &str, path: &str) -> Result<Body, ApiError> {
        let stream = UnixStream::connect(socket)
            .await
            .map_err(|e| match e.kind() {
                ErrorKind::NotFound => ApiError::Unavailable("no tailscaled socket".to_string()),
                ErrorKind::ConnectionRefused => {
                    ApiError::Unavailable("tailscaled is not running".to_string())
                }
                ErrorKind::PermissionDenied => {
                    ApiError::Unavailable("permission denied on the tailscaled socket".to_string())
                }
                other => ApiError::Transport(format!("{other:?}")),
            })?;
        super::request(stream, host, path).await
    }
}

#[cfg(windows)]
mod imp {
    use super::{ApiError, Body};
    use std::io::ErrorKind;
    use std::path::Path;
    use std::time::Duration;
    use tokio::net::windows::named_pipe::ClientOptions;

    const ERROR_PIPE_BUSY: i32 = 231;
    const BUSY_RETRIES: u32 = 20;

    pub async fn get(socket: &Path, host: &str, path: &str) -> Result<Body, ApiError> {
        let mut attempt = 0;
        let pipe = loop {
            match ClientOptions::new().open(socket) {
                Ok(pipe) => break pipe,
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && attempt < BUSY_RETRIES => {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(e) => {
                    return Err(match e.kind() {
                        ErrorKind::NotFound => {
                            ApiError::Unavailable("no tailscaled pipe".to_string())
                        }
                        ErrorKind::PermissionDenied => ApiError::Unavailable(
                            "permission denied on the tailscaled pipe".to_string(),
                        ),
                        other => ApiError::Transport(format!("{other:?}")),
                    });
                }
            }
        };
        super::request(pipe, host, path).await
    }
}
