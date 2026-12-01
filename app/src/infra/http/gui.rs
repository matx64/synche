use crate::{
    application::{
        AppState, EntryManager, PeerManager, persistence::interface::PersistenceInterface,
    },
    infra::http::assets::static_handler,
};
use axum::{Router, extract::State, http::StatusCode, response::Html, routing::get};
use minijinja::{Environment, context, value::Serde};
use serde::Serialize;
use std::sync::Arc;
use uuid::Uuid;

#[derive(Serialize)]
struct PeerView {
    id: Uuid,
    id_short: String,
    addr: std::net::IpAddr,
    hostname: String,
    last_seen: u64,
    sync_dirs: Vec<String>,
}

struct GuiState<P: PersistenceInterface> {
    pub state: Arc<AppState>,
    pub engine: Environment<'static>,
    pub peer_manager: Arc<PeerManager>,
    pub entry_manager: Arc<EntryManager<P>>,
}

/// GUI routes — renders the index template at `/` and serves static
/// assets embedded in the binary under `/static`.
pub fn routes<P: PersistenceInterface>(
    state: Arc<AppState>,
    engine: Environment<'static>,
    peer_manager: Arc<PeerManager>,
    entry_manager: Arc<EntryManager<P>>,
) -> Router {
    let gui_state = Arc::new(GuiState {
        state,
        peer_manager,
        entry_manager,
        engine,
    });

    Router::new()
        .route("/", get(index::<P>))
        .with_state(gui_state)
        .route("/static/{*path}", get(static_handler))
}

async fn index<P: PersistenceInterface>(
    State(state): State<Arc<GuiState<P>>>,
) -> Result<Html<String>, StatusCode> {
    let dirs = state.entry_manager.list_dirs().await;
    let dirs: Vec<_> = dirs.values().cloned().collect();
    let peers = state
        .peer_manager
        .list()
        .await
        .into_iter()
        .map(|peer| PeerView {
            id: peer.id,
            id_short: compact_device_id(&peer.id),
            addr: peer.addr,
            hostname: peer.hostname,
            last_seen: peer
                .last_seen
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            sync_dirs: peer
                .sync_dirs
                .into_keys()
                .map(|dir| dir.to_string())
                .collect(),
        })
        .collect::<Vec<_>>();

    let tmpl = state
        .engine
        .get_template("index")
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    let rendered = tmpl
        .render(context! {
            dirs => Serde(&dirs),
            hostname => state.state.hostname(),
            local_id => Serde(&state.state.local_id()),
            local_id_short => compact_device_id(&state.state.local_id()),
            peers => Serde(&peers),
            local_ip => Serde(&state.state.local_ip().await),
            home_path => state.state.home_path().display().to_string(),
            version => env!("CARGO_PKG_VERSION"),
        })
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    Ok(Html(rendered))
}

fn compact_device_id(id: &impl std::fmt::Display) -> String {
    let value = id.to_string();
    if value.len() <= 13 {
        return value;
    }

    format!("{}...{}", &value[..8], &value[value.len() - 4..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        infra::http::server::init_template_engine,
        utils::test_support::{MockPersistence, TestEnv},
    };
    use std::{
        collections::HashMap,
        net::{IpAddr, Ipv4Addr},
        time::SystemTime,
    };
    use uuid::Uuid;

    async fn create_test_components() -> (
        TestEnv,
        Arc<AppState>,
        Arc<PeerManager>,
        Arc<EntryManager<MockPersistence>>,
        Environment<'static>,
    ) {
        let env = crate::utils::test_support::test_env().await;
        let state = env.state.clone();
        let peer_manager = PeerManager::new(state.clone());
        let mock_db = MockPersistence::new();
        let entry_manager = EntryManager::new(mock_db, state.clone());
        let engine = init_template_engine();

        (env, state, peer_manager, entry_manager, engine)
    }

    fn peer_with_sync_dir() -> crate::domain::Peer {
        let dir = crate::domain::RelativePath::from("Docs");
        crate::domain::Peer {
            id: Uuid::new_v4(),
            addr: IpAddr::V4(Ipv4Addr::new(10, 0, 0, 10)),
            transport_port: 52882,
            hostname: "peer-host".into(),
            instance_id: Uuid::new_v4(),
            last_seen: SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_717_000_000),
            sync_dirs: HashMap::from([(dir.clone(), crate::domain::SyncDirectory { name: dir })]),
        }
    }
    #[tokio::test]
    async fn index_renders_device_and_peer_data() {
        let (_env, state, pm, em, engine) = create_test_components().await;
        let gui_state = Arc::new(GuiState {
            state: state.clone(),
            engine,
            peer_manager: pm.clone(),
            entry_manager: em,
        });

        let result = index(State(gui_state.clone())).await;
        let Html(html) = result.expect("index should render");

        assert!(html.contains(state.hostname().as_str()));
        assert!(html.contains(&state.local_id().to_string()));
        assert!(html.contains(&compact_device_id(&state.local_id())));
        assert!(html.contains(&state.local_ip().await.to_string()));
        assert!(html.contains(env!("CARGO_PKG_VERSION")));

        let peer = peer_with_sync_dir();
        let peer_id = peer.id.to_string();
        let peer_id_short = compact_device_id(&peer.id);
        pm.insert(peer).await;

        let result = index(State(gui_state)).await;
        let Html(html) = result.expect("index should render with peers");

        assert!(html.contains("10.0.0.10"), "peer IP rendered");
        assert!(html.contains(&peer_id), "full peer id rendered");
        assert!(html.contains(&peer_id_short), "compact peer id rendered");
        assert!(
            html.contains("data-ts=\"1717000000\""),
            "serialized last-seen epoch rendered"
        );
        assert!(html.contains("<li>Docs</li>"), "shared sync dirs rendered");
    }
}
