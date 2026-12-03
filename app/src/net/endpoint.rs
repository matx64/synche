use super::link::IrohLink;
use crate::config::RelayChoice;
use crate::identity::DeviceKey;
use crate::model::DeviceId;
use iroh::endpoint::presets;
use iroh::endpoint::{BindOpts, IdleTimeout, QuicTransportConfig};
use iroh::endpoint_info::UserData;
use iroh_mdns_address_lookup::{DiscoveryEvent, MdnsAddressLookup};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use tokio::sync::Mutex as TokioMutex;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;
use tokio::time::timeout;

pub type LanEvents = Pin<Box<dyn futures::Stream<Item = DiscoveryEvent> + Send>>;

pub const ALPN: &[u8] = b"synche/1";
const MAX_PENDING_HANDSHAKES: usize = 64;
pub const DEFAULT_SYNC_PORT: u16 = 42882;
pub const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Error)]
pub enum EndpointError {
    #[error("the QUIC idle timeout does not fit the varint bound")]
    IdleTimeout,
    #[error("remote id is not a valid endpoint id")]
    BadRemoteId,
    #[error(transparent)]
    Bind(#[from] iroh::endpoint::BindError),
    #[error(transparent)]
    Io(#[from] io::Error),
}

#[derive(Debug, Clone)]
pub struct EndpointOptions {
    pub port: u16,
    pub relays: RelayChoice,
    pub lan_device_name: Option<String>,
}

impl EndpointOptions {
    pub fn new(port: u16) -> Self {
        Self {
            port,
            relays: RelayChoice::Off,
            lan_device_name: None,
        }
    }
}

fn user_data(name: &str) -> Option<UserData> {
    let mut end = name.len().min(UserData::MAX_LENGTH);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    UserData::try_from(name[..end].to_string()).ok()
}

fn relay_mode(choice: &RelayChoice) -> iroh::RelayMode {
    match choice {
        RelayChoice::Off => iroh::RelayMode::Disabled,
        RelayChoice::N0 => iroh::RelayMode::Default,
        RelayChoice::Custom(url) => iroh::RelayMode::custom([url.clone()]),
    }
}

pub fn endpoint_id(id: DeviceId) -> Result<iroh::PublicKey, iroh::KeyParsingError> {
    iroh::PublicKey::from_bytes(id.as_bytes())
}

type Handshake = Result<IrohLink, iroh::endpoint::ConnectingError>;

pub struct NetEndpoint {
    inner: iroh::Endpoint,
    id: DeviceId,
    handshakes: TokioMutex<mpsc::Receiver<Handshake>>,
    handshake_tx: mpsc::Sender<Handshake>,
    handshake_permits: Arc<Semaphore>,
    lan: Option<MdnsAddressLookup>,
    lan_events: TokioMutex<Option<LanEvents>>,
}

impl NetEndpoint {
    pub async fn bind(key: &DeviceKey, port: u16) -> Result<Self, EndpointError> {
        Self::bind_with(key, &EndpointOptions::new(port)).await
    }

    pub async fn bind_with(
        key: &DeviceKey,
        options: &EndpointOptions,
    ) -> Result<Self, EndpointError> {
        let idle = IdleTimeout::try_from(IDLE_TIMEOUT).map_err(|_| EndpointError::IdleTimeout)?;
        let transport = QuicTransportConfig::builder()
            .keep_alive_interval(KEEPALIVE_INTERVAL)
            .max_idle_timeout(Some(idle))
            .build();
        let mut builder = iroh::Endpoint::builder(presets::Minimal)
            .secret_key(key.iroh_secret())
            .alpns(vec![ALPN.to_vec()])
            .relay_mode(relay_mode(&options.relays))
            .transport_config(transport);
        if let Some(data) = options.lan_device_name.as_deref().and_then(user_data) {
            builder = builder.user_data_for_address_lookup(data);
        }
        let inner = builder
            .bind_addr(SocketAddr::new(
                IpAddr::from(Ipv4Addr::UNSPECIFIED),
                options.port,
            ))
            .map_err(|e| io::Error::other(e.to_string()))?
            .bind_addr_with_opts(
                SocketAddr::new(IpAddr::from(Ipv6Addr::UNSPECIFIED), options.port),
                BindOpts::default().set_is_required(false),
            )
            .map_err(|e| io::Error::other(e.to_string()))?
            .bind()
            .await?;
        let (lan, lan_events) = if options.lan_device_name.is_some() {
            match MdnsAddressLookup::builder().build(inner.id()) {
                Ok(lookup) => {
                    match inner.address_lookup() {
                        Ok(services) => services.add(lookup.clone()),
                        Err(e) => {
                            tracing::warn!("address lookup services are unavailable: {e}");
                        }
                    }
                    let events: LanEvents = Box::pin(lookup.subscribe().await);
                    (Some(lookup), Some(events))
                }
                Err(e) => {
                    tracing::warn!("LAN discovery is unavailable: {e}");
                    (None, None)
                }
            }
        } else {
            (None, None)
        };
        let lan_events = TokioMutex::new(lan_events);
        let (handshake_tx, handshakes) = mpsc::channel(16);
        Ok(Self {
            inner,
            id: key.id(),
            handshakes: TokioMutex::new(handshakes),
            handshake_tx,
            handshake_permits: Arc::new(Semaphore::new(MAX_PENDING_HANDSHAKES)),
            lan,
            lan_events,
        })
    }

    pub fn lan_lookup(&self) -> Option<MdnsAddressLookup> {
        self.lan.clone()
    }

    pub async fn take_lan_events(&self) -> Option<LanEvents> {
        self.lan_events.lock().await.take()
    }

    pub fn set_device_name(&self, name: &str) {
        if self.lan.is_some() {
            self.inner.set_user_data_for_address_lookup(user_data(name));
        }
    }

    pub fn local_ports(&self) -> Vec<u16> {
        let mut ports: Vec<u16> = self
            .inner
            .bound_sockets()
            .iter()
            .map(SocketAddr::port)
            .collect();
        ports.sort();
        ports.dedup();
        ports
    }

    pub fn local_socket(&self) -> Option<SocketAddr> {
        self.inner
            .bound_sockets()
            .iter()
            .find(|s| s.is_ipv4())
            .copied()
    }

    pub fn id(&self) -> DeviceId {
        self.id
    }

    pub async fn connect(
        &self,
        remote: DeviceId,
        addresses: &[SocketAddr],
    ) -> Result<IrohLink, EndpointError> {
        let key = endpoint_id(remote).map_err(|_| EndpointError::BadRemoteId)?;
        let mut addr = iroh::EndpointAddr::new(key);
        for address in addresses {
            addr = addr.with_ip_addr(*address);
        }
        let conn = self
            .inner
            .connect(addr, ALPN)
            .await
            .map_err(|e| io::Error::other(e.to_string()))?;
        Ok(IrohLink::new(conn))
    }

    pub async fn next_connection(&self) -> Option<Handshake> {
        loop {
            tokio::select! {
                incoming = self.inner.accept() => {
                    let incoming = incoming?;
                    let Ok(permit) = self.handshake_permits.clone().try_acquire_owned() else {
                        continue;
                    };
                    let tx = self.handshake_tx.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        let handshake = match incoming.await {
                            Ok(conn) => Ok(IrohLink::new(conn)),
                            Err(e) => {
                                tracing::debug!("iroh connection failed during handshake: {e}");
                                Err(e)
                            }
                        };
                        let _ = tx.send(handshake).await;
                    });
                }
                handshake = async {
                    let mut rx = self.handshakes.lock().await;
                    rx.recv().await
                } => {
                    if handshake.is_some() {
                        return handshake;
                    }
                    return None;
                }
            }
        }
    }

    pub async fn close(&self) {
        self.inner.close().await;
    }
}

struct CloseOnDrop(iroh::Endpoint);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let endpoint = self.0.clone();
            handle.spawn(async move { endpoint.close().await });
        }
    }
}

pub async fn probe_connect(remote: DeviceId, addr: SocketAddr) -> Result<(), EndpointError> {
    let key = endpoint_id(remote).map_err(|_| EndpointError::BadRemoteId)?;
    let target = iroh::EndpointAddr::new(key).with_ip_addr(addr);
    let endpoint = CloseOnDrop(
        iroh::Endpoint::builder(presets::Minimal)
            .secret_key(iroh::SecretKey::generate())
            .alpns(vec![ALPN.to_vec()])
            .relay_mode(iroh::RelayMode::Disabled)
            .bind()
            .await?,
    );
    match timeout(PROBE_TIMEOUT, endpoint.0.connect(target, ALPN)).await {
        Ok(Ok(conn)) => {
            conn.close(0u32.into(), b"");
            Ok(())
        }
        Ok(Err(e)) => Err(EndpointError::Io(io::Error::other(e.to_string()))),
        Err(_) => Err(EndpointError::Io(io::Error::new(
            io::ErrorKind::TimedOut,
            "probe dial timed out",
        ))),
    }
}
