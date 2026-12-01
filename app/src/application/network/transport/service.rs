use crate::{
    application::{
        AppState, EntryManager, PeerManager,
        network::transport::{
            interface::TransportInterface, receiver::TransportReceiver, sender::TransportSender,
        },
        persistence::interface::PersistenceInterface,
    },
    domain::{MutexChannel, TransportChannelData},
};
use std::sync::Arc;
use tokio::{io, sync::mpsc::Sender};

/// Pairs a `TransportSender` and `TransportReceiver` over the same
/// adapter, running them concurrently.
///
/// `new` returns the service together with the sender side of the
/// outbound channel so other subsystems (file watcher, presence) can
/// enqueue messages without holding a reference to the service.
pub struct TransportService<T: TransportInterface, P: PersistenceInterface> {
    sender: TransportSender<T, P>,
    receiver: TransportReceiver<T, P>,
}

impl<T: TransportInterface, P: PersistenceInterface> TransportService<T, P> {
    pub fn new(
        adapter: T,
        state: Arc<AppState>,
        peer_manager: Arc<PeerManager>,
        entry_manager: Arc<EntryManager<P>>,
    ) -> (Self, Sender<TransportChannelData>) {
        let adapter = Arc::new(adapter);
        let sender_chan = MutexChannel::new(100);

        (
            Self {
                sender: TransportSender::new(
                    adapter.clone(),
                    state.clone(),
                    peer_manager.clone(),
                    entry_manager.clone(),
                    sender_chan.rx,
                ),
                receiver: TransportReceiver::new(
                    adapter,
                    state,
                    peer_manager,
                    entry_manager,
                    sender_chan.tx.clone(),
                ),
            },
            sender_chan.tx,
        )
    }

    pub async fn run(&self) -> io::Result<()> {
        tokio::select!(
            res = self.sender.run() => res,
            res = self.receiver.run() => res
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        application::network::transport::test_support::RecordingTransport,
        domain::{EntryInfo, EntryKind, TransportEvent, TransportMetadata},
        infra::persistence::sqlite::SqliteDb,
    };
    use std::{
        collections::HashMap,
        net::{IpAddr, Ipv4Addr, SocketAddr},
        time::Duration,
    };
    use uuid::Uuid;

    struct Harness {
        _env: crate::utils::test_support::TestEnv,
        service: TransportService<RecordingTransport, SqliteDb>,
        sends: Arc<tokio::sync::Mutex<Vec<(SocketAddr, crate::domain::TransportData)>>>,
        push: tokio::sync::mpsc::UnboundedSender<
            crate::application::network::transport::interface::TransportResult<TransportEvent>,
        >,
    }

    async fn setup() -> Harness {
        let env = crate::utils::test_support::test_env().await;
        let state = env.state.clone();
        let db = SqliteDb::new(":memory:").await.unwrap();
        let entry_manager = EntryManager::new(db, state.clone());
        let peer_manager = PeerManager::new(state.clone());

        let adapter = RecordingTransport::new();
        let sends = adapter.sends.clone();
        let push = adapter.push_handle();

        let (service, _sender_tx) =
            TransportService::new(adapter, state, peer_manager, entry_manager);

        Harness {
            _env: env,
            service,
            sends,
            push,
        }
    }

    fn metadata_event(source_id: Uuid, source_ip: IpAddr, entry: EntryInfo) -> TransportEvent {
        TransportEvent {
            payload: crate::domain::TransportData::Metadata(entry),
            metadata: TransportMetadata {
                source_id,
                source_ip,
            },
            staging: None,
        }
    }

    /// Polls `check` until it returns true or a 2s safety deadline
    /// elapses. The test asserts the post-condition independently, so a
    /// deadline hit just lets the surrounding `select!` lose the race
    /// and produce a normal assertion failure instead of a hang.
    async fn wait_for<F, Fut>(mut check: F)
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if check().await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }



    /// Inbound metadata for an unknown entry routes through `EntryManager`
    /// (yielding `KeepOther`) and then out as a `Request` — verifying the
    /// full receiver-to-application-to-sender wiring inside the service.
    #[tokio::test]
    async fn run_routes_inbound_metadata_to_outbound_request() {
        let h = setup().await;

        let peer_id = Uuid::new_v4();
        let entry = EntryInfo {
            name: "Default Folder/file.txt".into(),
            kind: EntryKind::File,
            hash: Some("h".into()),
            version: HashMap::from([(peer_id, 1)]),
            deleted: false,
        };

        h.push
            .send(Ok(metadata_event(
                peer_id,
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                entry.clone(),
            )))
            .unwrap();

        tokio::select! {
            _ = h.service.run() => unreachable!("service.run() exited"),
            _ = wait_for(|| async { !h.sends.lock().await.is_empty() }) => {}
        }

        let recorded = h.sends.lock().await;
        assert_eq!(recorded.len(), 1);
        assert!(matches!(
            recorded[0].1,
            crate::domain::TransportData::Request(_)
        ));
    }
}
