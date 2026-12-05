use super::SupDeps;
use crate::discovery::dialer::{DialedLink, DialerHandle};
use crate::folder::serve::{FolderFileServer, LocalFolderExchange};
use crate::identity::{ConnPath, classify_addr};
use crate::model::DeviceId;
use crate::net::endpoint::NetEndpoint;
use crate::net::link::Link as _;
use crate::net::registry::SessionSet;
use crate::net::session::{SessionConfig, SessionDeps};
use crate::net::session_types::CloseSignal;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::mpsc;

fn session_deps(
    deps: &SupDeps,
    sessions: &Arc<SessionSet>,
    exchange: &Arc<LocalFolderExchange>,
    files: &Arc<FolderFileServer>,
    close_signal: &CloseSignal,
    instance: [u8; 16],
    path: ConnPath,
) -> SessionDeps {
    SessionDeps {
        trust: deps.trust.clone(),
        store: deps.store.clone(),
        folders: exchange.clone(),
        files: files.clone(),
        sessions: sessions.clone(),
        close_signal: close_signal.clone(),
        admitted: None,
        config: SessionConfig {
            device_name: deps.device_name.clone(),
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            capabilities: 0,
            instance,
            path,
        },
    }
}

async fn run_session(
    link: Arc<dyn crate::net::link::Link>,
    remote: DeviceId,
    outbound: bool,
    mut session: SessionDeps,
    dialer: DialerHandle,
    park: Option<(Option<SocketAddr>, DialerHandle)>,
) {
    if let Some((addr, dialer)) = park {
        let (admitted_tx, mut admitted_rx) = tokio::sync::mpsc::channel(1);
        session.admitted = Some(admitted_tx);
        tokio::spawn(async move {
            if admitted_rx.recv().await.is_some() {
                dialer.inbound(remote, addr);
            }
        });
    }
    let end = crate::net::session::run(link, remote, outbound, session).await;
    if let Some(problem) = &end.problem {
        if problem.contains("control stream failed") {
            tracing::debug!("session with {remote} never opened a control stream: {problem}");
        } else {
            tracing::warn!("session with {remote} ended: {problem}");
        }
    }
    if let Some(close) = end.sent {
        tracing::debug!("closed the session with {remote} sending {close:?}");
    }
    if let Some(close) = end.received {
        tracing::debug!("peer {remote} closed the session with {close:?}");
    }
    dialer.session_ended(remote);
}

pub(super) struct SessionHandleBundle {
    pub(super) dialer: DialerHandle,
    pub(super) sessions: Arc<SessionSet>,
}

pub(super) async fn accept_loop(
    endpoint: Arc<NetEndpoint>,
    deps: SupDeps,
    exchange: Arc<LocalFolderExchange>,
    files: Arc<FolderFileServer>,
    close_signal: CloseSignal,
    handles: SessionHandleBundle,
    instance: [u8; 16],
) {
    loop {
        let handshake = tokio::select! {
            incoming = endpoint.next_connection() => incoming,
            _ = close_signal.wait() => return,
        };
        let Some(handshake) = handshake else {
            return;
        };
        let link = match handshake {
            Ok(link) => Arc::new(link),
            Err(e) => {
                tracing::debug!("incoming handshake failed: {e}");
                continue;
            }
        };
        let remote = match link.remote_id() {
            Ok(remote) => remote,
            Err(e) => {
                tracing::debug!("incoming connection without a usable peer id: {e}");
                link.close();
                continue;
            }
        };
        let addr = link.selected_addr();
        let session = session_deps(
            &deps,
            &handles.sessions,
            &exchange,
            &files,
            &close_signal,
            instance,
            addr.map(classify_addr).unwrap_or(ConnPath::Unknown),
        );
        spawn_session(
            &handles,
            link,
            remote,
            false,
            session,
            Some((addr, handles.dialer.clone())),
        );
    }
}

fn spawn_session(
    handles: &SessionHandleBundle,
    link: Arc<dyn crate::net::link::Link>,
    remote: DeviceId,
    outbound: bool,
    session: SessionDeps,
    park: Option<(Option<SocketAddr>, DialerHandle)>,
) {
    tokio::spawn(run_session(
        link,
        remote,
        outbound,
        session,
        handles.dialer.clone(),
        park,
    ));
}

pub(super) async fn dial_links_task(
    mut link_rx: mpsc::Receiver<DialedLink>,
    deps: SupDeps,
    exchange: Arc<LocalFolderExchange>,
    files: Arc<FolderFileServer>,
    close_signal: CloseSignal,
    handles: SessionHandleBundle,
    instance: [u8; 16],
) {
    while let Some(dialed) = link_rx.recv().await {
        let session = session_deps(
            &deps,
            &handles.sessions,
            &exchange,
            &files,
            &close_signal,
            instance,
            dialed.addr.map(classify_addr).unwrap_or(ConnPath::Unknown),
        );
        spawn_session(
            &handles,
            Arc::new(dialed.link),
            dialed.device,
            true,
            session,
            None,
        );
    }
}
