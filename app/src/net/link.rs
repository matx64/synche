use crate::model::DeviceId;
use async_trait::async_trait;
use std::io;
use tokio::io::{AsyncRead, AsyncWrite};

pub trait StreamTx: AsyncWrite + Unpin + Send {
    fn reset_stream(&mut self);
}

pub type BoxSend = Box<dyn StreamTx>;
pub type BoxRecv = Box<dyn AsyncRead + Send + Unpin>;

#[async_trait]
pub trait Link: Send + Sync + 'static {
    async fn open_bi(&self) -> io::Result<(BoxSend, BoxRecv)>;
    async fn accept_bi(&self) -> io::Result<(BoxSend, BoxRecv)>;
    async fn closed(&self);
    fn close(&self);
}

pub struct IrohLink {
    conn: iroh::endpoint::Connection,
}

impl IrohLink {
    pub fn new(conn: iroh::endpoint::Connection) -> Self {
        Self { conn }
    }

    pub fn selected_addr(&self) -> Option<std::net::SocketAddr> {
        let paths = self.conn.paths();
        let path = paths.iter().find(|p| p.is_selected())?;
        match path.remote_addr() {
            iroh::TransportAddr::Ip(addr) => Some(*addr),
            _ => None,
        }
    }

    pub fn remote_id(&self) -> Result<DeviceId, iroh::KeyParsingError> {
        let id = self.conn.remote_id();
        Ok(DeviceId::from_bytes(*id.as_bytes()))
    }
}

impl StreamTx for iroh::endpoint::SendStream {
    fn reset_stream(&mut self) {
        let _ = self.reset(iroh::endpoint::VarInt::from_u32(0));
    }
}

#[async_trait]
impl Link for IrohLink {
    async fn open_bi(&self) -> io::Result<(BoxSend, BoxRecv)> {
        let (tx, rx) = self
            .conn
            .open_bi()
            .await
            .map_err(|e| io::Error::other(e.to_string()))?;
        Ok((Box::new(tx), Box::new(rx)))
    }

    async fn accept_bi(&self) -> io::Result<(BoxSend, BoxRecv)> {
        let (tx, rx) = self
            .conn
            .accept_bi()
            .await
            .map_err(|e| io::Error::other(e.to_string()))?;
        Ok((Box::new(tx), Box::new(rx)))
    }

    async fn closed(&self) {
        let _ = self.conn.closed().await;
    }

    fn close(&self) {
        self.conn.close(iroh::endpoint::VarInt::from_u32(0), b"");
    }
}
