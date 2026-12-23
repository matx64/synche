use crate::http::owner::Connection;
use crate::http::{HttpState, api, auth, gui};
use axum::{
    Router,
    extract::{ConnectInfo, Request},
    http::{HeaderName, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use tokio::net::TcpListener;
use tower_http::trace::TraceLayer;

pub const DEFAULT_HTTP_PORT: u16 = 42880;
pub const DEFAULT_HTTP_BIND: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

const VERSION_HEADER: HeaderName = HeaderName::from_static("x-synche-version");
const VERSION_HEADER_VALUE: HeaderValue = HeaderValue::from_static(env!("CARGO_PKG_VERSION"));
const NOSNIFF_HEADER: HeaderName = HeaderName::from_static("x-content-type-options");
const NOSNIFF_HEADER_VALUE: HeaderValue = HeaderValue::from_static("nosniff");
const FRAME_OPTIONS_HEADER: HeaderName = HeaderName::from_static("x-frame-options");
const FRAME_OPTIONS_HEADER_VALUE: HeaderValue = HeaderValue::from_static("DENY");
const CSP_HEADER: HeaderName = HeaderName::from_static("content-security-policy");
const CSP_HEADER_VALUE: HeaderValue = HeaderValue::from_static("frame-ancestors 'none'");

pub fn router(state: Arc<HttpState>) -> Router {
    api::routes(state.clone())
        .merge(gui::router())
        .route("/static/{*path}", get(crate::http::assets::static_handler))
}

pub fn served_router(state: Arc<HttpState>, bind: IpAddr, port: u16) -> Router {
    let guard = Arc::new(RequestGuard::new(bind, port, state.auth.clone()));
    router(state)
        .layer(middleware::from_fn(move |request: Request, next: Next| {
            let guard = Arc::clone(&guard);
            async move { enforce_request_guard(guard, request, next).await }
        }))
        .layer(middleware::from_fn(insert_version_header))
        .layer(TraceLayer::new_for_http())
}

pub async fn bind(bind: IpAddr, port: u16) -> std::io::Result<TcpListener> {
    TcpListener::bind(SocketAddr::new(bind, port)).await
}

pub async fn serve(listener: TcpListener, state: Arc<HttpState>) -> std::io::Result<()> {
    let bound = listener.local_addr()?;
    let app = served_router(state, bound.ip(), bound.port());
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<Connection>(),
    )
    .await
}

async fn enforce_request_guard(guard: Arc<RequestGuard>, request: Request, next: Next) -> Response {
    let host_allowed = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(|authority| guard.host_allowed(authority))
        .unwrap_or(false);
    if !host_allowed {
        return security_headers(StatusCode::FORBIDDEN.into_response());
    }
    let token_ok = request
        .headers()
        .get("x-synche-token")
        .and_then(|value| value.to_str().ok())
        .map(|value| guard.auth.token_matches(value))
        .unwrap_or(false);
    let origin_ok = is_safe_method(request.method())
        || token_ok
        || (is_auth_redeem(&request) && guard.auth_origin_allowed(&request))
        || is_token_exchange(&request)
        || request
            .headers()
            .get(header::ORIGIN)
            .or_else(|| request.headers().get(header::REFERER))
            .and_then(|value| value.to_str().ok())
            .map(|origin| guard.origin_allowed(origin))
            .unwrap_or(false);
    if !origin_ok {
        return security_headers(StatusCode::FORBIDDEN.into_response());
    }
    if let Some(address) = numeric_page(&request) {
        return security_headers(Redirect::temporary(&address).into_response());
    }
    security_headers(next.run(request).await)
}

fn numeric_page(request: &Request) -> Option<String> {
    let ConnectInfo(connection) = request.extensions().get::<ConnectInfo<Connection>>()?;
    let server = connection.server.filter(|addr| addr.ip().is_loopback())?;
    let host = request.headers().get(header::HOST)?.to_str().ok()?;
    let (name, _) = split_host_port(host)?;
    (name == "localhost" && request.uri().path() == "/" && is_safe_method(request.method()))
        .then(|| format!("http://{server}/"))
}

fn is_auth_redeem(request: &Request) -> bool {
    request.method() == Method::POST && request.uri().path() == "/auth"
}

fn is_token_exchange(request: &Request) -> bool {
    request.method() == Method::POST && request.uri().path() == "/api/ticket"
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

struct RequestGuard {
    port: u16,
    allowed_hostnames: std::collections::HashSet<String>,
    allow_any_ip_literal: bool,
    auth: Arc<auth::Auth>,
}

impl RequestGuard {
    fn auth_origin_allowed(&self, request: &Request) -> bool {
        let origin = request
            .headers()
            .get(header::ORIGIN)
            .or_else(|| request.headers().get(header::REFERER));
        let Some(origin) = origin.and_then(|value| value.to_str().ok()) else {
            return true;
        };
        if origin.eq_ignore_ascii_case("null") {
            return true;
        }
        self.origin_allowed(origin)
    }

    fn new(bind: IpAddr, port: u16, auth: Arc<auth::Auth>) -> Self {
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
            auth,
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
        return match tail.strip_prefix(':') {
            Some(port) => Some((host, Some(port.parse().ok()?))),
            None if tail.is_empty() => Some((host, None)),
            None => None,
        };
    }
    match authority.rsplit_once(':') {
        Some((host, port)) => Some((host.to_ascii_lowercase(), Some(port.parse().ok()?))),
        None => Some((authority.to_ascii_lowercase(), None)),
    }
}

async fn insert_version_header(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(VERSION_HEADER, VERSION_HEADER_VALUE);
    response
}
