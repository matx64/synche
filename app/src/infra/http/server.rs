use crate::{
    application::{
        AppState, EntryManager, PeerManager, persistence::interface::PersistenceInterface,
    },
    domain::TransportChannelData,
    infra::http::routes,
};
use axum::{
    Router,
    extract::Request,
    http::{HeaderName, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use minijinja::Environment;
use std::{
    collections::HashSet,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
};
use tokio::net::TcpListener;
use tower_http::trace::TraceLayer;

const VERSION_HEADER: HeaderName = HeaderName::from_static("x-synche-version");
const VERSION_HEADER_VALUE: HeaderValue = HeaderValue::from_static(env!("CARGO_PKG_VERSION"));
const NOSNIFF_HEADER: HeaderName = HeaderName::from_static("x-content-type-options");
const NOSNIFF_HEADER_VALUE: HeaderValue = HeaderValue::from_static("nosniff");
const FRAME_OPTIONS_HEADER: HeaderName = HeaderName::from_static("x-frame-options");
const FRAME_OPTIONS_HEADER_VALUE: HeaderValue = HeaderValue::from_static("DENY");
const CSP_HEADER: HeaderName = HeaderName::from_static("content-security-policy");
const CSP_HEADER_VALUE: HeaderValue = HeaderValue::from_static("frame-ancestors 'none'");

/// Binds the HTTP listener on the configured address and port and serves
/// the GUI and JSON API behind the request guard. Runs until the
/// listener errors or the task is cancelled by the synchronizer's
/// `tokio::select!`.
pub async fn run<P: PersistenceInterface>(
    state: Arc<AppState>,
    peer_manager: Arc<PeerManager>,
    entry_manager: Arc<EntryManager<P>>,
    sender_tx: tokio::sync::mpsc::Sender<TransportChannelData>,
) -> tokio::io::Result<()> {
    let bind = state.http_bind();
    let listener = TcpListener::bind(SocketAddr::new(bind, state.ports().http)).await?;
    let bound = listener.local_addr()?;
    let template_engine = init_template_engine();

    let router = served_router(
        routes::build_router(
            state,
            peer_manager,
            entry_manager,
            template_engine,
            sender_tx,
        ),
        bound.ip(),
        bound.port(),
    );

    if !bound.ip().is_loopback() {
        tracing::warn!("HTTP server bound to non-loopback {bound}: the API has no authentication");
    }
    let url_host = if bound.ip().is_unspecified() {
        "localhost".to_owned()
    } else {
        host_key(bound.ip())
    };
    tracing::info!("Web GUI: http://{url_host}:{}", bound.port());
    axum::serve(listener, router).await
}

/// Applies the request guard (DNS-rebinding + origin checks), the
/// version header, and request tracing to the composed routes. The
/// guard's allowlist is derived from the bound address/port so the same
/// rules apply wherever the server is bound.
fn served_router(router: Router, bind: IpAddr, port: u16) -> Router {
    let guard = Arc::new(RequestGuard::new(bind, port));
    router
        .layer(middleware::from_fn(move |request: Request, next: Next| {
            let guard = Arc::clone(&guard);
            async move { enforce_request_guard(guard, request, next).await }
        }))
        .layer(middleware::from_fn(insert_version_header))
        .layer(TraceLayer::new_for_http())
}

async fn enforce_request_guard(guard: Arc<RequestGuard>, request: Request, next: Next) -> Response {
    let host_allowed = request
        .headers()
        .get(axum::http::header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(|authority| guard.host_allowed(authority))
        .unwrap_or(false);

    let origin_allowed =
        is_safe_method(request.method()) || request_origin_allowed(&guard, &request);

    if !host_allowed || !origin_allowed {
        return security_headers(StatusCode::FORBIDDEN.into_response());
    }

    security_headers(next.run(request).await)
}

fn security_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(NOSNIFF_HEADER, NOSNIFF_HEADER_VALUE);
    headers.insert(FRAME_OPTIONS_HEADER, FRAME_OPTIONS_HEADER_VALUE);
    headers.insert(CSP_HEADER, CSP_HEADER_VALUE);
    response
}

fn is_safe_method(method: &Method) -> bool {
    matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
}

fn request_origin_allowed(guard: &RequestGuard, request: &Request) -> bool {
    let origin = request
        .headers()
        .get(axum::http::header::ORIGIN)
        .or_else(|| request.headers().get(axum::http::header::REFERER));
    origin
        .and_then(|value| value.to_str().ok())
        .map(|value| guard.origin_allowed(value))
        .unwrap_or(false)
}

struct RequestGuard {
    port: u16,
    allowed_hostnames: HashSet<String>,
    allow_any_ip_literal: bool,
}

impl RequestGuard {
    fn new(bind: IpAddr, port: u16) -> Self {
        let mut hostnames = vec![
            "localhost".to_owned(),
            host_key(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            host_key(IpAddr::V6(Ipv6Addr::LOCALHOST)),
        ];
        if !bind.is_unspecified() {
            hostnames.push(host_key(bind));
        }

        Self {
            port,
            allow_any_ip_literal: bind.is_unspecified(),
            allowed_hostnames: hostnames.into_iter().collect(),
        }
    }

    fn host_allowed(&self, authority: &str) -> bool {
        let Some((host, port)) = split_host_port(authority) else {
            return false;
        };
        port.unwrap_or(80) == self.port && self.host_matches(&host)
    }

    fn origin_allowed(&self, origin: &str) -> bool {
        let Some((scheme, rest)) = origin.split_once("://") else {
            return false;
        };
        let scheme = scheme.to_ascii_lowercase();
        if scheme != "http" && scheme != "https" {
            return false;
        }
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        let Some((host, port)) = split_host_port(authority) else {
            return false;
        };
        let port = port.unwrap_or(if scheme == "https" { 443 } else { 80 });
        port == self.port && self.host_matches(&host)
    }

    fn host_matches(&self, host: &str) -> bool {
        self.allowed_hostnames.contains(host) || (self.allow_any_ip_literal && is_ip_literal(host))
    }
}

fn is_ip_literal(host: &str) -> bool {
    if let Some(inner) = host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
    {
        inner.parse::<Ipv6Addr>().is_ok()
    } else {
        host.parse::<Ipv4Addr>().is_ok()
    }
}

fn host_key(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(_) => ip.to_string(),
        IpAddr::V6(_) => format!("[{ip}]"),
    }
}

fn split_host_port(authority: &str) -> Option<(String, Option<u16>)> {
    let authority = authority.trim();
    if authority.is_empty() {
        return None;
    }

    if let Some(rest) = authority.strip_prefix('[') {
        let close = rest.find(']')?;
        let inner = rest[..close].to_ascii_lowercase();
        let host = format!("[{inner}]");
        let tail = &rest[close + 1..];
        match tail.strip_prefix(':') {
            Some(port) => Some((host, Some(port.parse().ok()?))),
            None if tail.is_empty() => Some((host, None)),
            None => None,
        }
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => Some((host.to_ascii_lowercase(), Some(port.parse().ok()?))),
            None => Some((authority.to_ascii_lowercase(), None)),
        }
    }
}

/// Inserts `X-Synche-Version: <CARGO_PKG_VERSION>` on every outgoing
/// response so scripted health checks and curl can read the version
/// without parsing a JSON body.
async fn insert_version_header(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(VERSION_HEADER, VERSION_HEADER_VALUE);
    response
}

/// Builds the minijinja environment with the GUI template embedded at
/// compile time so no runtime template lookup is needed.
pub fn init_template_engine() -> Environment<'static> {
    let mut engine = Environment::new();
    engine
        .add_template("index", include_str!("../../../../gui/index.html"))
        .unwrap();
    engine
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::test_support::{MockPersistence, test_env};
    use axum::{
        body::Body,
        http::{Request, header},
    };
    use std::collections::HashMap;
    use tower::ServiceExt;

    const GUARD_TEST_PORT: u16 = 42880;
    const LOOPBACK_BIND: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
    const UNSPECIFIED_BIND: IpAddr = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
    const NON_LOCAL_IP: &str = "203.0.113.7";

    async fn guarded_routers() -> (crate::utils::test_support::TestEnv, HashMap<IpAddr, Router>) {
        let env = test_env().await;
        let state = env.state.clone();
        let peer_manager = PeerManager::new(state.clone());
        let entry_manager = EntryManager::new(MockPersistence::new(), state.clone());
        let engine = init_template_engine();
        let (sender_tx, _rx) = tokio::sync::mpsc::channel::<TransportChannelData>(8);

        let build = |bind: IpAddr| {
            served_router(
                routes::build_router(
                    state.clone(),
                    peer_manager.clone(),
                    entry_manager.clone(),
                    engine.clone(),
                    sender_tx.clone(),
                ),
                bind,
                GUARD_TEST_PORT,
            )
        };

        let routers = HashMap::from([
            (LOOPBACK_BIND, build(LOOPBACK_BIND)),
            (UNSPECIFIED_BIND, build(UNSPECIFIED_BIND)),
        ]);

        (env, routers)
    }

    #[tokio::test]
    async fn test_request_guard_rejects_foreign_host_and_origin() {
        struct Row {
            name: &'static str,
            method: &'static str,
            uri: &'static str,
            bind: IpAddr,
            host: String,
            origin: Option<String>,
            referer: Option<String>,
            forbidden: bool,
        }

        let rows = [
            Row {
                name: "same-host GET passes",
                method: "GET",
                uri: "/",
                bind: LOOPBACK_BIND,
                host: format!("localhost:{GUARD_TEST_PORT}"),
                origin: None,
                referer: None,
                forbidden: false,
            },
            Row {
                name: "foreign Host is rejected",
                method: "GET",
                uri: "/",
                bind: LOOPBACK_BIND,
                host: "evil.example".to_owned(),
                origin: None,
                referer: None,
                forbidden: true,
            },
            Row {
                name: "IPv6 loopback Host passes",
                method: "GET",
                uri: "/",
                bind: LOOPBACK_BIND,
                host: format!("[::1]:{GUARD_TEST_PORT}"),
                origin: None,
                referer: None,
                forbidden: false,
            },
            Row {
                name: "portless Host is rejected",
                method: "GET",
                uri: "/",
                bind: LOOPBACK_BIND,
                host: "localhost".to_owned(),
                origin: None,
                referer: None,
                forbidden: true,
            },
            Row {
                name: "non-local IP-literal Host passes on unspecified bind",
                method: "GET",
                uri: "/",
                bind: UNSPECIFIED_BIND,
                host: format!("{NON_LOCAL_IP}:{GUARD_TEST_PORT}"),
                origin: None,
                referer: None,
                forbidden: false,
            },
            Row {
                name: "hostname Host is rejected on unspecified bind",
                method: "GET",
                uri: "/",
                bind: UNSPECIFIED_BIND,
                host: format!("evil.example:{GUARD_TEST_PORT}"),
                origin: None,
                referer: None,
                forbidden: true,
            },
            Row {
                name: "state-changing request without Origin is rejected",
                method: "POST",
                uri: "/api/add-sync-dir?name=x",
                bind: LOOPBACK_BIND,
                host: format!("127.0.0.1:{GUARD_TEST_PORT}"),
                origin: None,
                referer: None,
                forbidden: true,
            },
            Row {
                name: "foreign Origin is rejected",
                method: "POST",
                uri: "/api/add-sync-dir?name=x",
                bind: LOOPBACK_BIND,
                host: format!("127.0.0.1:{GUARD_TEST_PORT}"),
                origin: Some("http://evil.example".to_owned()),
                referer: None,
                forbidden: true,
            },
            Row {
                name: "same-host Origin passes",
                method: "POST",
                uri: "/api/add-sync-dir?name=x",
                bind: LOOPBACK_BIND,
                host: format!("127.0.0.1:{GUARD_TEST_PORT}"),
                origin: Some(format!("http://127.0.0.1:{GUARD_TEST_PORT}")),
                referer: None,
                forbidden: false,
            },
            Row {
                name: "IPv6 loopback Origin passes",
                method: "POST",
                uri: "/api/add-sync-dir?name=x",
                bind: LOOPBACK_BIND,
                host: format!("127.0.0.1:{GUARD_TEST_PORT}"),
                origin: Some(format!("http://[::1]:{GUARD_TEST_PORT}")),
                referer: None,
                forbidden: false,
            },
            Row {
                name: "IP-literal Origin passes on unspecified bind",
                method: "POST",
                uri: "/api/add-sync-dir?name=x",
                bind: UNSPECIFIED_BIND,
                host: format!("{NON_LOCAL_IP}:{GUARD_TEST_PORT}"),
                origin: Some(format!("http://{NON_LOCAL_IP}:{GUARD_TEST_PORT}")),
                referer: None,
                forbidden: false,
            },
            Row {
                name: "portless Origin defaults to port 80 and is rejected",
                method: "POST",
                uri: "/api/add-sync-dir?name=x",
                bind: LOOPBACK_BIND,
                host: format!("127.0.0.1:{GUARD_TEST_PORT}"),
                origin: Some("http://localhost".to_owned()),
                referer: None,
                forbidden: true,
            },
            Row {
                name: "null Origin is rejected",
                method: "POST",
                uri: "/api/add-sync-dir?name=x",
                bind: LOOPBACK_BIND,
                host: format!("127.0.0.1:{GUARD_TEST_PORT}"),
                origin: Some("null".to_owned()),
                referer: None,
                forbidden: true,
            },
            Row {
                name: "Origin with spoofed port suffix is rejected",
                method: "POST",
                uri: "/api/add-sync-dir?name=x",
                bind: LOOPBACK_BIND,
                host: format!("127.0.0.1:{GUARD_TEST_PORT}"),
                origin: Some(format!("http://127.0.0.1:{GUARD_TEST_PORT}.evil.com")),
                referer: None,
                forbidden: true,
            },
            Row {
                name: "same-host Referer fallback passes",
                method: "POST",
                uri: "/api/add-sync-dir?name=x",
                bind: LOOPBACK_BIND,
                host: format!("127.0.0.1:{GUARD_TEST_PORT}"),
                origin: None,
                referer: Some(format!("http://127.0.0.1:{GUARD_TEST_PORT}/")),
                forbidden: false,
            },
        ];

        let (_env, routers) = guarded_routers().await;

        for row in rows {
            let builder = Request::builder()
                .method(row.method)
                .uri(row.uri)
                .header(header::HOST, &row.host);
            let builder = match (&row.origin, &row.referer) {
                (Some(origin), _) => builder.header(header::ORIGIN, origin),
                (None, Some(referer)) => builder.header(header::REFERER, referer),
                (None, None) => builder,
            };
            let response = routers[&row.bind]
                .clone()
                .oneshot(builder.body(Body::empty()).unwrap())
                .await
                .unwrap();

            assert_eq!(
                response.status() == StatusCode::FORBIDDEN,
                row.forbidden,
                "row '{}' expected forbidden={} got {}",
                row.name,
                row.forbidden,
                response.status()
            );
        }
    }
}
