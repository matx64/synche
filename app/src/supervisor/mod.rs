use crate::config::{self, ConfigError};
use crate::discovery::dialer::{self, DialedLink, DialerDeps};
use crate::discovery::tailscale::{LocalApi, LocalWhois, TailscaleStatus};
use crate::discovery::{feed_static, load_seen, shared_book, tailscale};
use crate::folder::pull_worker::PullWorker;
use crate::folder::serve::{FolderFileServer, LocalFolderExchange, Offers};
use crate::folder::{FolderRegistry, SystemClock, WallClock};
use crate::http::{self, HttpState};
use crate::identity::{
    DeviceKey, KeyError, TrustStore, fresh_instance, load_or_create_api_token, now_unix_ms,
};
use crate::net::endpoint::{DEFAULT_SYNC_PORT, EndpointOptions, NetEndpoint};
use crate::net::messages::Close;
use crate::net::registry::SessionSet;
use crate::net::session_types::CloseSignal;
use crate::store::{Store, StoreError, StoreLimits};
use crate::util::paths::short_id;
use std::collections::{HashMap, HashSet};
use std::io;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use thiserror::Error;
use tokio::sync::{mpsc, watch};

mod fleet;
mod git;
mod links;
mod observer;
pub(crate) mod place;
mod status;
mod tasks;
mod worktrees;

pub use fleet::{
    Fleet, RESTART_BACKOFF_MAX, RESTART_BACKOFF_START, SupCommand, SupDeps, handle_command,
};
use links::{SessionHandleBundle, accept_loop, dial_links_task};
use observer::observe;
pub use observer::{CONFLICT_TICKS, OBSERVER_TICK_MS, folder_state_text};
pub use place::Location;
pub use status::{Status, Tone, TrayView, overall, plural};
pub use tasks::HEALTHY_RUN_MS;
use tasks::{health_task, revoked_task, wanted_task};

pub const SHUTDOWN_SESSION_TIMEOUT: Duration = Duration::from_secs(3);
pub const SHUTDOWN_PULL_TIMEOUT: Duration = Duration::from_secs(1);
pub const RESTART_TICK_MS: u64 = 500;

#[derive(Debug, Error)]
pub enum Fatal {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Key(#[from] KeyError),
    #[error("iroh endpoint bind failed: {0}")]
    Endpoint(String),
    #[error(transparent)]
    Io(#[from] io::Error),
}

#[derive(Debug, Clone, Default)]
pub struct CliPorts {
    pub http_port: Option<u16>,
    pub sync_port: Option<u16>,
    pub http_bind: Option<IpAddr>,
}

async fn signal_watcher(close_signal: CloseSignal) {
    use tokio::signal;
    #[cfg(unix)]
    {
        match signal::unix::signal(signal::unix::SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(e) => {
                tracing::warn!("could not watch for SIGTERM: {e}");
                let _ = signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = signal::ctrl_c().await;
    }
    tracing::info!("shutting down");
    close_signal.signal(Close::Shutdown);
}

fn hostname() -> String {
    let mut name = hostname::get()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "synche".to_string());
    name.truncate(name.floor_char_boundary(crate::net::messages::MAX_NAME_BYTES));
    name
}

pub async fn run(
    dirs: crate::util::dirs::SyncheDirs,
    ports: CliPorts,
    tray: watch::Sender<Option<TrayView>>,
    close_signal: CloseSignal,
) -> Result<(), Fatal> {
    let load = config::load(dirs.config_dir()).await?;
    for warning in &load.warnings {
        tracing::warn!("{warning}");
    }
    for name in &load.legacy_folders {
        tracing::warn!("0.0.x directory {name:?} is no longer synced; add folders through the API");
    }
    let config = load.doc.config().clone();
    let tray = config.tray.then_some(tray);
    let git = crate::git::probe().await;
    if let Some(warning) = git.warning() {
        tracing::warn!("{warning}");
    }
    let key = DeviceKey::load_or_create(dirs.data_dir()).await?;
    let token = load_or_create_api_token(dirs.data_dir()).await?;
    let store = Arc::new(
        Store::open(
            dirs.data_dir(),
            key.id(),
            Arc::new(key.clone()),
            now_unix_ms(),
            StoreLimits::default(),
        )
        .await?,
    );
    let device_name = hostname();
    let sync_port = ports
        .sync_port
        .or(config.sync_port)
        .unwrap_or(DEFAULT_SYNC_PORT);
    let book = shared_book(sync_port);
    let whois = Arc::new(LocalWhois {
        book: book.clone(),
        api: LocalApi::default(),
    });
    let trust = TrustStore::new(
        load.doc,
        dirs.config_dir().to_path_buf(),
        key.id(),
        store.clone(),
        whois,
    );
    let sessions = SessionSet::new(key.id());
    let registry = FolderRegistry::new();
    registry.links().load(&store).await?;
    let (command_tx, mut command_rx) = mpsc::channel::<SupCommand>(32);
    let offers = Arc::new(Offers::default());
    let puller = PullWorker::new(store.clone(), registry.clone(), sessions.clone());
    let clock: Arc<dyn WallClock> = Arc::new(SystemClock);
    let exchange = Arc::new(LocalFolderExchange {
        registry: registry.clone(),
        store: store.clone(),
        trust: trust.clone(),
        offers: offers.clone(),
        clock: clock.clone(),
    });
    let files = Arc::new(FolderFileServer {
        store: store.clone(),
        registry: registry.clone(),
    });
    let host = Arc::new(worktrees::FleetHost {
        commands: command_tx.clone(),
        offers: offers.clone(),
    });
    let transport = git::GitTransport::start(&dirs, key.id(), git, &registry, &store, &trust, host);
    let git = transport.capability();
    let lan_name = config.lan_discovery.then_some(device_name.clone());
    let endpoint = Arc::new(
        NetEndpoint::bind_with(
            &key,
            &EndpointOptions {
                port: sync_port,
                relays: config.relays.clone(),
                lan_device_name: lan_name,
            },
        )
        .await
        .map_err(|e| Fatal::Endpoint(e.to_string()))?,
    );
    let sync_ports = endpoint.local_ports();
    let (dialer_handle, dial_commands) = dialer::channel();
    if let Some(lan_events) = endpoint.take_lan_events().await {
        tokio::spawn(crate::discovery::lan::run(
            lan_events,
            key.id(),
            book.clone(),
            dialer_handle.clone(),
        ));
    }
    let static_feed = feed_static(&book, &config.devices);
    for rejected in &static_feed.rejected {
        tracing::warn!("static peer address rejected: {rejected}");
    }
    for over in &static_feed.over_cap {
        tracing::warn!("static peer addresses over the cap: {over}");
    }
    if let Err(e) = load_seen(&book, &store).await {
        tracing::warn!("could not load the seen devices: {e}");
    }
    let (tailscale_tx, tailscale_rx) = watch::channel(TailscaleStatus::Starting);
    tokio::spawn(tailscale::run(
        LocalApi::default(),
        book.clone(),
        dialer_handle.clone(),
        tailscale_tx,
    ));
    let (wanted_tx, wanted_rx) = watch::channel(HashSet::new());
    let (link_tx, link_rx) = mpsc::channel::<DialedLink>(4);
    let dialer_task = tokio::spawn(dialer::run(
        DialerDeps {
            endpoint: endpoint.clone(),
            book: book.clone(),
            sessions: sessions.clone(),
            store: store.clone(),
            wanted: wanted_rx,
            out: link_tx,
        },
        dial_commands,
    ));
    let crashed = Arc::new(StdMutex::new(HashMap::new()));
    let deps = SupDeps {
        device: key.id(),
        device_name: device_name.clone(),
        instance: fresh_instance()?,
        store: store.clone(),
        trust: trust.clone(),
        registry: registry.clone(),
        sessions: sessions.clone(),
        puller: puller.clone(),
        holdoff: Arc::new(AtomicBool::new(store.authoring_hold_off() > 0)),
        git,
        git_peer: transport.peer(),
        clock: clock.clone(),
        start_watcher: true,
        mailbox: 128,
        crashed: crashed.clone(),
        own_dirs: vec![
            dirs.data_dir().to_path_buf(),
            dirs.config_dir().to_path_buf(),
        ],
    };
    health_task(store.clone(), deps.holdoff.clone(), close_signal.clone());
    wanted_task(deps.clone(), wanted_tx, close_signal.clone());
    revoked_task(deps.clone(), close_signal.clone());
    let (events_tx, _events_rx) = http::sse::channel();
    let http_port = ports
        .http_port
        .or(config.http_port)
        .unwrap_or(http::DEFAULT_HTTP_PORT);
    let http_bind = ports
        .http_bind
        .or(config.http_bind)
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let listener = http::server::bind(http_bind, http_port).await?;
    let bound = listener.local_addr()?;
    let state = Arc::new(HttpState {
        device: key.id(),
        device_name: device_name.clone(),
        store: store.clone(),
        trust: trust.clone(),
        registry: registry.clone(),
        sessions: sessions.clone(),
        offers: offers.clone(),
        events: events_tx.clone(),
        control: command_tx,
        auth: http::auth::Auth::new(token),
        tailscale: tailscale_rx,
        book: book.clone(),
        sync_ports,
        http_port: bound.port(),
        clock: clock.clone(),
        crashed: crashed.clone(),
        git,
        owner: http::owner::check_for(bound),
    });
    let mut http_task = tokio::spawn(http::server::serve(listener, state));
    if !bound.ip().is_loopback() {
        tracing::warn!(
            "HTTP server bound to non-loopback {bound}: reads are open to this network; the token still guards mutations"
        );
    }
    let url = format!("http://{}", http::sign_in::browser_addr(bound));
    tracing::info!("Web GUI: {url}");
    tracing::info!("device {} ({})", device_name, short_id(key.id().as_bytes()));

    let mut fleet = Fleet::new();
    fleet.sync(&deps).await;
    let handles = SessionHandleBundle {
        dialer: dialer_handle.clone(),
        sessions: sessions.clone(),
    };
    tokio::spawn(accept_loop(
        endpoint.clone(),
        deps.clone(),
        exchange.clone(),
        files.clone(),
        close_signal.clone(),
        handles,
    ));
    let handles = SessionHandleBundle {
        dialer: dialer_handle.clone(),
        sessions: sessions.clone(),
    };
    tokio::spawn(dial_links_task(
        link_rx,
        deps.clone(),
        exchange.clone(),
        files.clone(),
        close_signal.clone(),
        handles,
    ));
    if let Some(views) = tray {
        tokio::spawn(status::feed_tray(
            deps.clone(),
            offers.clone(),
            url,
            events_tx.subscribe(),
            views,
            close_signal.clone(),
        ));
    }
    tokio::spawn(observe(
        deps.clone(),
        offers.clone(),
        events_tx,
        book.clone(),
        close_signal.clone(),
    ));
    tokio::spawn(signal_watcher(close_signal.clone()));

    let mut folder_changes = registry.changes();
    let mut restart_tick = tokio::time::interval(Duration::from_millis(RESTART_TICK_MS));
    let outcome: Result<(), Fatal> = loop {
        tokio::select! {
            command = command_rx.recv() => {
                match command {
                    Some(command) => handle_command(&deps, &mut fleet, command).await,
                    None => break Err(Fatal::Io(io::Error::other("the HTTP server stopped"))),
                }
            }
            _ = close_signal.wait() => break Ok(()),
            http_done = &mut http_task => {
                match http_done {
                    Ok(Ok(())) => break Err(Fatal::Io(io::Error::other("the HTTP server stopped"))),
                    Ok(Err(e)) => break Err(Fatal::Io(e)),
                    Err(e) => break Err(Fatal::Io(io::Error::other(e.to_string()))),
                }
            }
            _ = folder_changes.changed() => worktrees::follow_parents(&deps).await,
            _ = restart_tick.tick() => fleet.reap_and_restart(&deps).await,
        }
    };
    close_signal.signal(Close::Shutdown);
    drop(command_rx);
    dialer_task.abort();
    let network = async {
        let _ = tokio::time::timeout(SHUTDOWN_SESSION_TIMEOUT, async {
            while !sessions.live_keys().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        endpoint.close().await;
    };
    tokio::join!(network, transport.shutdown(), fleet.shutdown(&registry));
    let _ = tokio::time::timeout(SHUTDOWN_PULL_TIMEOUT, async {
        while puller.pending() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    if let Err(e) = store.shutdown_clean().await {
        tracing::warn!("clean shutdown mark failed: {e}");
    }
    store.close().await;
    outcome
}
