use super::endpoint::endpoint_id;
use crate::model::DeviceId;
use data_encoding::BASE32_NOPAD;
use futures::StreamExt;
use iroh::Watcher;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::time::Duration;
use swarm_discovery::{Discoverer, DropGuard, IpClass, Peer, SpawnError};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::sleep;

const SERVICE_NAME: &str = "irohv1";
const NAME_ATTRIBUTE: &str = "user-data";
const CADENCE: Duration = Duration::from_millis(700);
const EVENT_QUEUE: usize = 64;
const RESTART_DELAY: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LanEvent {
    Seen {
        device: DeviceId,
        addrs: Vec<SocketAddr>,
        name: Option<String>,
    },
    Gone {
        device: DeviceId,
    },
}

pub type LanEvents = mpsc::Receiver<LanEvent>;

pub struct LanDiscovery {
    task: JoinHandle<()>,
}

impl Drop for LanDiscovery {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl LanDiscovery {
    pub fn start(
        endpoint: &iroh::Endpoint,
        name: String,
    ) -> Result<(Self, LanEvents), Box<SpawnError>> {
        let (tx, rx) = mpsc::channel(EVENT_QUEUE);
        let first = discover(endpoint, tx.clone())?;
        let task = tokio::spawn(keep_running(endpoint.clone(), first, name, tx));
        Ok((Self { task }, rx))
    }
}

struct Running {
    guard: DropGuard,
    stopped: oneshot::Receiver<()>,
}

fn discover(
    endpoint: &iroh::Endpoint,
    tx: mpsc::Sender<LanEvent>,
) -> Result<Running, Box<SpawnError>> {
    let (alive, stopped) = oneshot::channel();
    let guard = Discoverer::new_interactive(
        SERVICE_NAME.to_string(),
        BASE32_NOPAD
            .encode(endpoint.id().as_bytes())
            .to_ascii_lowercase(),
    )
    .with_cadence(CADENCE)
    .with_ip_class(IpClass::Auto)
    .with_callback(reporter(tx, alive))
    .spawn(&tokio::runtime::Handle::current())
    .map_err(Box::new)?;
    Ok(Running { guard, stopped })
}

async fn keep_running(
    endpoint: iroh::Endpoint,
    first: Running,
    name: String,
    tx: mpsc::Sender<LanEvent>,
) {
    let mut next = Ok(first);
    loop {
        match next {
            Ok(Running { guard, stopped }) => {
                tokio::select! {
                    () = follow_addresses(&endpoint, guard, &name) => return,
                    _ = stopped => tracing::warn!("LAN discovery stopped; restarting it"),
                }
            }
            Err(e) => tracing::warn!("LAN discovery could not restart: {e}"),
        }
        sleep(RESTART_DELAY).await;
        next = discover(&endpoint, tx.clone());
    }
}

async fn follow_addresses(endpoint: &iroh::Endpoint, guard: DropGuard, name: &str) {
    let mut interfaces: HashSet<Ipv4Addr> = HashSet::new();
    let mut updates = endpoint.watch_addr().stream();
    while let Some(addr) = updates.next().await {
        let mut by_port: BTreeMap<u16, Vec<IpAddr>> = BTreeMap::new();
        for socket in addr.ip_addrs() {
            by_port.entry(socket.port()).or_default().push(socket.ip());
        }
        let current: HashSet<Ipv4Addr> = by_port
            .values()
            .flatten()
            .filter_map(|ip| match ip {
                IpAddr::V4(ip) if is_local(*ip) => Some(*ip),
                _ => None,
            })
            .collect();
        for gone in interfaces.difference(&current) {
            guard.remove_interface_v4(*gone);
        }
        for new in current.difference(&interfaces) {
            guard.add_interface_v4(*new);
        }
        interfaces = current;
        guard.remove_all();
        for (port, ips) in by_port {
            guard.add(port, ips);
        }
        if let Err(e) = guard.set_txt_attribute(NAME_ATTRIBUTE.to_string(), Some(name.to_string()))
        {
            tracing::warn!("LAN discovery cannot announce the device name: {e}");
        }
    }
}

fn is_local(ip: Ipv4Addr) -> bool {
    !ip.is_loopback() && UdpSocket::bind((ip, 0)).is_ok()
}

fn reporter(
    tx: mpsc::Sender<LanEvent>,
    alive: oneshot::Sender<()>,
) -> impl FnMut(&str, &Peer) + Send + Sync + 'static {
    let mut last: HashMap<DeviceId, LanEvent> = HashMap::new();
    move |id, peer| {
        let _held = &alive;
        let Some(device) = parse_id(id) else {
            tracing::debug!("LAN announcement with a malformed device id");
            return;
        };
        if peer.is_expiry() {
            last.remove(&device);
            if tx.try_send(LanEvent::Gone { device }).is_err() {
                tracing::debug!("LAN event queue is full; dropping an expiry");
            }
            return;
        }
        let mut addrs: Vec<SocketAddr> = peer
            .addrs()
            .iter()
            .map(|(ip, port)| SocketAddr::new(*ip, *port))
            .collect();
        addrs.sort();
        addrs.dedup();
        let event = LanEvent::Seen {
            device,
            addrs,
            name: peer
                .txt_attribute(NAME_ATTRIBUTE)
                .flatten()
                .map(str::to_string),
        };
        if last.get(&device) != Some(&event) && tx.try_send(event.clone()).is_ok() {
            last.insert(device, event);
        }
    }
}

fn parse_id(id: &str) -> Option<DeviceId> {
    let bytes = BASE32_NOPAD
        .decode(id.to_ascii_uppercase().as_bytes())
        .ok()?;
    let device = DeviceId::from_bytes(bytes.try_into().ok()?);
    endpoint_id(device).ok().map(|_| device)
}
