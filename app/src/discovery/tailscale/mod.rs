mod localapi;
mod parse;
mod view;

pub use localapi::{ApiError, DEFAULT_SOCKET, LocalApi, WATCH_MASK};
pub use parse::{
    Notification, ParseError, PeerPatch, TailnetNode, TailnetSnapshot, parse_notification,
    parse_status,
};
pub use view::{TailnetView, probe_candidates};

use super::SharedBook;
use super::dialer::DialerHandle;
use crate::identity::{TailscaleNode, TailscaleWhois};
use std::net::SocketAddr;
use std::time::Duration;
use tokio::sync::watch;

pub struct BookWhois(pub SharedBook);

#[async_trait::async_trait]
impl TailscaleWhois for BookWhois {
    async fn local_node(&self) -> Option<TailscaleNode> {
        self.0.lock().expect("address book lock").local_node()
    }

    async fn whois(&self, addr: SocketAddr) -> Option<TailscaleNode> {
        self.0
            .lock()
            .expect("address book lock")
            .node_for_ip(addr.ip())
    }
}

pub const ABSENT_RETRY: Duration = Duration::from_secs(60);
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
    let body = match api.status().await {
        Ok(body) => body,
        Err(ApiError::Unavailable(reason)) => return SessionEnd::Absent(reason),
        Err(e) => return SessionEnd::Retry(e.to_string()),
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
    let mut stream = match api.watch().await {
        Ok(stream) => stream,
        Err(ApiError::Unavailable(reason)) => return SessionEnd::Absent(reason),
        Err(e) => return SessionEnd::Retry(e.to_string()),
    };
    *backoff = BACKOFF_START;
    status.send_replace(TailscaleStatus::Available);
    dialer.wake_all();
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
        let online = book
            .lock()
            .expect("address book lock")
            .apply_tailnet(update);
        for stable in online {
            dialer.tailnet_online(stable);
        }
    }
}
