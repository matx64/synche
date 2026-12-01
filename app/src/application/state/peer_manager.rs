use super::app_state::{AppState, DEFAULT_TRANSPORT_PORT};
use crate::domain::{EntryInfo, Peer, ServerEvent};
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
};
use tokio::sync::broadcast;
use tracing::info;
use uuid::Uuid;

/// Coordinates the live peer map on `AppState` and emits
/// `ServerEvent`s to the GUI when peers come and go.
pub struct PeerManager {
    state: Arc<AppState>,
    sse_tx: broadcast::Sender<ServerEvent>,
}

impl PeerManager {
    pub fn new(state: Arc<AppState>) -> Arc<Self> {
        Arc::new(Self {
            sse_tx: state.sse_sender(),
            state,
        })
    }

    /// Inserts or refreshes a peer. Emits `PeerConnected` only on the
    /// first appearance for a given `(id, instance_id)` pair, so a
    /// peer restart fires a fresh event while plain re-pings do not.
    #[tracing::instrument(skip_all, fields(peer = %peer.id, endpoint = %peer.endpoint()))]
    pub async fn insert(&self, peer: Peer) {
        if !self.seen(&peer.id, &peer.instance_id).await {
            info!("Peer connected: {}", peer.id);
            self.send_sse_event(ServerEvent::PeerConnected {
                id: peer.id,
                addr: peer.addr,
                hostname: peer.hostname.clone(),
                instance_id: peer.instance_id,
                last_seen: peer
                    .last_seen
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs(),
                sync_dirs: peer.sync_dirs.keys().cloned().collect(),
            })
            .await;
        }

        self.state.peers.write().await.insert(peer.id, peer);
    }

    /// Returns `true` if the manager already knows `id` and its
    /// `instance_id` matches — i.e. the peer has not restarted.
    pub async fn seen(&self, id: &Uuid, instance_id: &Uuid) -> bool {
        matches!(self.state.peers.read().await.get(id), Some(peer) if peer.instance_id == *instance_id)
    }

    #[cfg(test)]
    pub async fn exists(&self, addr: IpAddr) -> bool {
        self.state
            .peers
            .read()
            .await
            .values()
            .any(|peer| peer.addr == addr)
    }

    pub async fn exists_endpoint(&self, endpoint: SocketAddr) -> bool {
        self.state
            .peers
            .read()
            .await
            .values()
            .any(|peer| peer.endpoint() == endpoint)
    }

    pub async fn endpoint_for_peer(&self, id: Uuid, fallback_ip: IpAddr) -> SocketAddr {
        self.state
            .peers
            .read()
            .await
            .get(&id)
            .map(Peer::endpoint)
            .unwrap_or_else(|| SocketAddr::new(fallback_ip, DEFAULT_TRANSPORT_PORT))
    }

    pub async fn list(&self) -> Vec<Peer> {
        self.state.peers.read().await.values().cloned().collect()
    }

    /// Returns the addresses of peers that share the sync directory
    /// containing `entry`, i.e. the recipients of an outbound
    /// metadata broadcast for that entry.
    pub async fn get_peers_to_send_metadata(&self, entry: &EntryInfo) -> Vec<SocketAddr> {
        let root_dir = entry.get_sync_dir();

        self.state
            .peers
            .read()
            .await
            .values()
            .filter(|peer| peer.sync_dirs.contains_key(&root_dir))
            .map(Peer::endpoint)
            .collect()
    }

    #[tracing::instrument(skip_all, fields(peer = %id))]
    pub async fn remove_peer(&self, id: Uuid) {
        if self.state.peers.write().await.remove(&id).is_some() {
            info!("Peer disconnected: {id}");
            self.send_sse_event(ServerEvent::PeerDisconnected(id)).await;
        }
    }

    #[cfg(test)]
    #[tracing::instrument(skip_all, fields(addr = %addr))]
    pub async fn remove_peer_by_addr(&self, addr: IpAddr) {
        let mut peers = self.state.peers.write().await;

        if let Some(peer_id) = peers
            .iter()
            .find_map(|(id, peer)| (peer.addr == addr).then_some(*id))
        {
            peers.remove(&peer_id);
            info!("Peer disconnected: {peer_id}");
            self.send_sse_event(ServerEvent::PeerDisconnected(peer_id))
                .await;
        }
    }

    #[tracing::instrument(skip_all, fields(endpoint = %endpoint))]
    pub async fn remove_peer_by_endpoint(&self, endpoint: SocketAddr) {
        let mut peers = self.state.peers.write().await;

        if let Some(peer_id) = peers
            .iter()
            .find_map(|(id, peer)| (peer.endpoint() == endpoint).then_some(*id))
        {
            peers.remove(&peer_id);
            info!("Peer disconnected: {peer_id}");
            self.send_sse_event(ServerEvent::PeerDisconnected(peer_id))
                .await;
        }
    }

    async fn send_sse_event(&self, event: ServerEvent) {
        if let Err(err) = self.sse_tx.send(event) {
            tracing::error!("Send Peer SSE error: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{RelativePath, SyncDirectory};
    use std::collections::HashMap;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::time::SystemTime;
    use tokio::sync::broadcast::error::TryRecvError;

    async fn setup() -> (
        crate::utils::test_support::TestEnv,
        Arc<PeerManager>,
        broadcast::Receiver<ServerEvent>,
    ) {
        let env = crate::utils::test_support::test_env().await;
        let sse_rx = env.state.sse_sender().subscribe();
        let pm = PeerManager::new(env.state.clone());
        (env, pm, sse_rx)
    }

    fn peer(id: Uuid, instance: Uuid, addr: IpAddr, dirs: Vec<&str>) -> Peer {
        Peer {
            id,
            instance_id: instance,
            addr,
            transport_port: 52882,
            hostname: "host".into(),
            last_seen: SystemTime::now(),
            sync_dirs: dirs
                .into_iter()
                .map(|d| {
                    let rel: RelativePath = d.into();
                    (rel.clone(), SyncDirectory { name: rel })
                })
                .collect::<HashMap<_, _>>(),
        }
    }

    fn drain_connect(rx: &mut broadcast::Receiver<ServerEvent>) -> Option<Uuid> {
        loop {
            match rx.try_recv() {
                Ok(ServerEvent::PeerConnected { id, .. }) => return Some(id),
                Ok(_) => continue,
                Err(_) => return None,
            }
        }
    }

    fn drain_disconnect(rx: &mut broadcast::Receiver<ServerEvent>) -> Option<Uuid> {
        loop {
            match rx.try_recv() {
                Ok(ServerEvent::PeerDisconnected(id)) => return Some(id),
                Ok(_) => continue,
                Err(_) => return None,
            }
        }
    }

    #[tokio::test]
    async fn peer_lifecycle_events() {
        let (_env, pm, mut rx) = setup().await;
        let id = Uuid::new_v4();
        let instance = Uuid::new_v4();
        let addr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));

        pm.insert(peer(id, instance, addr, vec![])).await;
        assert_eq!(
            drain_connect(&mut rx),
            Some(id),
            "a new peer emits PeerConnected"
        );
        assert!(pm.exists(addr).await, "the peer is addressable by addr");
        assert!(
            pm.exists_endpoint(SocketAddr::new(addr, 52882)).await,
            "peer endpoint should include the transport port"
        );

        pm.insert(peer(id, instance, addr, vec![])).await;
        assert!(
            matches!(rx.try_recv(), Err(TryRecvError::Empty)),
            "re-insert with the same (id, instance) is a silent refresh"
        );

        assert!(
            pm.seen(&id, &instance).await,
            "seen matches the stored (id, instance)"
        );
        assert!(
            !pm.seen(&id, &Uuid::new_v4()).await,
            "seen rejects a different instance"
        );
        assert!(
            !pm.seen(&Uuid::new_v4(), &instance).await,
            "seen rejects a different id"
        );

        pm.insert(peer(id, Uuid::new_v4(), addr, vec![])).await;
        assert_eq!(
            drain_connect(&mut rx),
            Some(id),
            "same id with a new instance_id (peer restart) emits PeerConnected again"
        );

        pm.remove_peer(id).await;
        assert_eq!(
            drain_disconnect(&mut rx),
            Some(id),
            "removal by id emits PeerDisconnected"
        );
        assert!(!pm.exists(addr).await, "removal by id drops the peer");

        let second = Uuid::new_v4();
        let addr2 = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));
        pm.insert(peer(second, Uuid::new_v4(), addr2, vec![])).await;
        let _ = drain_connect(&mut rx);
        pm.remove_peer_by_addr(addr2).await;
        assert_eq!(
            drain_disconnect(&mut rx),
            Some(second),
            "removal by addr emits PeerDisconnected"
        );
        assert!(!pm.exists(addr2).await, "removal by addr drops the peer");

        let ip = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 3));
        let first = Uuid::new_v4();
        let third = Uuid::new_v4();
        let mut peer_a = peer(first, Uuid::new_v4(), ip, vec![]);
        peer_a.transport_port = 42882;
        let mut peer_b = peer(third, Uuid::new_v4(), ip, vec![]);
        peer_b.transport_port = 52882;
        pm.insert(peer_a).await;
        pm.insert(peer_b).await;
        let _ = drain_connect(&mut rx);
        let _ = drain_connect(&mut rx);

        pm.remove_peer_by_endpoint(SocketAddr::new(ip, 52882)).await;
        assert!(
            pm.exists_endpoint(SocketAddr::new(ip, 42882)).await,
            "removing one endpoint must not remove the same IP on another port"
        );
        assert!(
            !pm.exists_endpoint(SocketAddr::new(ip, 52882)).await,
            "the targeted endpoint is removed"
        );
        assert_eq!(drain_disconnect(&mut rx), Some(third));
    }

    #[tokio::test]
    async fn get_peers_to_send_metadata_filters_by_sync_dir_membership() {
        let (_env, pm, _rx) = setup().await;
        let sharing = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 7));
        let other = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 8));

        pm.insert(peer(
            Uuid::new_v4(),
            Uuid::new_v4(),
            sharing,
            vec!["Shared"],
        ))
        .await;
        pm.insert(peer(Uuid::new_v4(), Uuid::new_v4(), other, vec!["Other"]))
            .await;

        let entry = EntryInfo {
            name: "Shared/file.txt".into(),
            kind: crate::domain::EntryKind::File,
            hash: Some("h".into()),
            version: HashMap::new(),
            deleted: false,
        };

        let recipients = pm.get_peers_to_send_metadata(&entry).await;
        assert_eq!(recipients, vec![SocketAddr::new(sharing, 52882)]);
    }
}
