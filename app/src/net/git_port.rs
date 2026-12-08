use super::link::{BoxRecv, BoxSend, Link};
use super::messages::{GitOpen, GitReply, RepoState};
use super::session_types::CloseSignal;
use crate::model::DeviceId;
use async_trait::async_trait;
use std::sync::Arc;
use tokio::sync::watch;

pub const MAX_INBOUND_GIT: usize = 2;
pub const MAX_OUTBOUND_GIT: usize = 2;

pub type Attachment = Box<dyn Send>;

#[async_trait]
pub trait GitPipe: Send {
    async fn run(self: Box<Self>, tx: BoxSend, rx: BoxRecv, close: CloseSignal);
}

#[async_trait]
pub trait GitPeer: Send + Sync {
    async fn serve(&self, request: &GitOpen) -> Result<Box<dyn GitPipe>, GitReply>;
    async fn states(&self, peer: &DeviceId) -> Vec<RepoState>;
    fn changes(&self) -> watch::Receiver<u64>;
    fn attach(&self, peer: &DeviceId, name: &str, link: Arc<dyn Link>) -> Attachment;
    fn received(&self, peer: &DeviceId, state: RepoState);
    async fn forget_peer(&self, peer: &DeviceId);
}
