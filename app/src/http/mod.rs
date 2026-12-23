pub mod api;
pub mod assets;
pub mod auth;
pub mod gui;
pub mod owner;
pub mod server;
pub mod sign_in;
pub mod sse;

#[cfg(test)]
mod tests;

use crate::discovery::SharedBook;
use crate::discovery::tailscale::TailscaleStatus;
use crate::folder::{FolderRegistry, Offers, WallClock};
use crate::git::GitCapability;
use crate::http::auth::Auth;
use crate::model::DeviceId;
use crate::net::registry::SessionSet;
use crate::store::Store;
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use tokio::sync::{broadcast, mpsc, watch};

pub use sse::RepoDivergence;
pub use sse::RepoPeer;
pub use sse::RepoWorktree;
pub use sse::SseEvent;
pub use sse::channel;

pub const DEFAULT_HTTP_PORT: u16 = 42880;
pub const DEFAULT_HTTP_BIND: Ipv4Addr = Ipv4Addr::LOCALHOST;

pub struct HttpState {
    pub device: DeviceId,
    pub device_name: String,
    pub store: Arc<Store>,
    pub trust: Arc<crate::identity::TrustStore>,
    pub registry: Arc<FolderRegistry>,
    pub sessions: Arc<SessionSet>,
    pub offers: Arc<Offers>,
    pub events: broadcast::Sender<SseEvent>,
    pub control: mpsc::Sender<SupCommand>,
    pub auth: Arc<Auth>,
    pub tailscale: watch::Receiver<TailscaleStatus>,
    pub book: SharedBook,
    pub sync_ports: Vec<u16>,
    pub http_port: u16,
    pub clock: Arc<dyn WallClock>,
    pub crashed: Arc<StdMutex<HashMap<u128, String>>>,
    pub git: GitCapability,
    pub owner: owner::OwnerCheck,
}

pub use crate::supervisor::SupCommand;
