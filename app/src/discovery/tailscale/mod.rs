mod localapi;
mod parse;
mod view;

pub use localapi::{ApiError, DEFAULT_SOCKET, LocalApi, WATCH_MASK};
pub use parse::{
    Notification, ParseError, PeerPatch, TAILSCALE_STATE_RUNNING, TailnetNode, TailnetSnapshot,
    WhoisNode, parse_notification, parse_status, parse_whois,
};
pub use view::{TailnetView, probe_candidates};

use super::SharedBook;
use super::dialer::DialerHandle;
use crate::identity::{TailscaleNode, TailscaleWhois};
use std::net::SocketAddr;
use std::time::Duration;
use tokio::sync::watch;

pub const WHOIS_TIMEOUT: Duration = Duration::from_secs(5);

pub fn whois_node(body: &[u8]) -> Option<TailscaleNode> {
    let node = parse_whois(body).ok()??;
    if node.stable_id.is_empty() || node.user_id == 0 || node.sharee {
        return None;
    }
    Some(TailscaleNode {
        user_id: node.user_id,
        tags: node.tags,
    })
}

pub struct LocalWhois {
    pub book: SharedBook,
    pub api: LocalApi,
}

#[async_trait::async_trait]
impl TailscaleWhois for LocalWhois {
    async fn local_node(&self) -> Option<TailscaleNode> {
        self.book.lock().expect("address book lock").local_node()
    }

    async fn whois(&self, addr: SocketAddr) -> Option<TailscaleNode> {
        let body = match tokio::time::timeout(WHOIS_TIMEOUT, self.api.whois(addr)).await {
            Ok(Ok(body)) => body,
            _ => return None,
        };
        whois_node(&body)
    }
}

pub const ABSENT_RETRY: Duration = Duration::from_secs(60);
pub const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
const BACKOFF_START: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TailscaleStatus {
    Starting,
    Available,
    Unavailable(String),
}

impl std::fmt::Display for TailscaleStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Starting => f.write_str("tailscale: starting"),
            Self::Available => f.write_str("tailscale: available"),
            Self::Unavailable(reason) => write!(f, "tailscale: unavailable ({reason})"),
        }
    }
}

enum SessionEnd {
    Absent(String),
    Retry(String),
    Ready,
}

pub async fn run(
    api: LocalApi,
    book: SharedBook,
    dialer: DialerHandle,
    status: watch::Sender<TailscaleStatus>,
) {
    let mut backoff = BACKOFF_START;
    loop {
        let end = session(&api, &book, &dialer, &status, &mut backoff).await;
        book.lock().expect("address book lock").clear_tailnet();
        let wait = match end {
            SessionEnd::Absent(reason) => {
                status.send_replace(TailscaleStatus::Unavailable(reason));
                ABSENT_RETRY
            }
            SessionEnd::Retry(reason) => {
                tracing::warn!("tailscale bus ended: {reason}");
                status.send_replace(TailscaleStatus::Unavailable(reason));
                let wait = backoff;
                backoff = (backoff * 2).min(BACKOFF_MAX);
                wait
            }
            SessionEnd::Ready => {
                status.send_replace(TailscaleStatus::Starting);
                Duration::ZERO
            }
        };
        tokio::time::sleep(wait).await;
    }
}

async fn session(
    api: &LocalApi,
    book: &SharedBook,
    dialer: &DialerHandle,
    status: &watch::Sender<TailscaleStatus>,
    backoff: &mut Duration,
) -> SessionEnd {
    let body = match tokio::time::timeout(OPEN_TIMEOUT, api.status()).await {
        Ok(Ok(body)) => body,
        Ok(Err(ApiError::Unavailable(reason))) => return SessionEnd::Absent(reason),
        Ok(Err(e)) => return SessionEnd::Retry(e.to_string()),
        Err(_) => return SessionEnd::Retry("status fetch timed out".to_string()),
    };
    let snapshot = match parse_status(&body) {
        Ok(snapshot) => snapshot,
        Err(e) => return SessionEnd::Retry(e.to_string()),
    };
    if !snapshot.running {
        return SessionEnd::Absent("tailscale is not running a session".to_string());
    }
    book.lock()
        .expect("address book lock")
        .replace_tailnet(snapshot);
    let mut stream = match tokio::time::timeout(OPEN_TIMEOUT, api.watch()).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(ApiError::Unavailable(reason))) => return SessionEnd::Absent(reason),
        Ok(Err(e)) => return SessionEnd::Retry(e.to_string()),
        Err(_) => return SessionEnd::Retry("bus open timed out".to_string()),
    };
    let mut confirmed = false;
    let mut running = true;
    loop {
        let line = match stream.next_line().await {
            Ok(Some(line)) => line,
            Ok(None) => return SessionEnd::Retry("event stream ended".to_string()),
            Err(e) => return SessionEnd::Retry(e.to_string()),
        };
        let update = match parse_notification(&line) {
            Ok(update) => update,
            Err(e) => return SessionEnd::Retry(e.to_string()),
        };
        if update.suspended {
            return SessionEnd::Retry("event stream suspended".to_string());
        }
        if let Some(state) = update.state {
            if state != TAILSCALE_STATE_RUNNING {
                if running {
                    running = false;
                    book.lock().expect("address book lock").clear_tailnet();
                    status.send_replace(TailscaleStatus::Unavailable(
                        "tailscale backend state is not Running".to_string(),
                    ));
                }
                continue;
            }
            if !running {
                return SessionEnd::Ready;
            }
        }
        if !running {
            continue;
        }
        if !confirmed {
            confirmed = true;
            *backoff = BACKOFF_START;
            status.send_replace(TailscaleStatus::Available);
            dialer.wake_all();
        }
        let online = book
            .lock()
            .expect("address book lock")
            .apply_tailnet(update);
        for stable in online {
            dialer.tailnet_online(stable);
        }
    }
}
