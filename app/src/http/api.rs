use std::collections::BTreeMap;

use crate::config::RelayChoice;
use crate::discovery::SharedBook;
use crate::folder::activity::{Direction, Transfer};
use crate::folder::links::LinkState;
use crate::folder::{ApiCommand, FolderMsg, ResolveAction};
use crate::http::HttpState;
use crate::http::auth;
use crate::http::owner::{self, Connection};
use crate::http::sign_in;
use crate::http::sse::SseEvent;
use crate::identity::{TrustError, TrustStore};
use crate::model::DeviceId;
use crate::net::registry::SessionSet;
use crate::supervisor::place::{check_home, expand_user, root_of, validate_folder_name};
use crate::supervisor::{self, Location, SupCommand};
use crate::util::paths::{RelativePath, device_id_from_text, device_id_text};
use crate::util::sync::MutexExt;
use axum::{
    Json, Router,
    extract::{ConnectInfo, Path, State},
    http::{HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{delete, get, post, put},
};
use futures::Stream;
use serde::Deserialize;
use serde_json::json;
use std::convert::Infallible;
use std::sync::Arc;

fn ok_json(value: serde_json::Value) -> Response {
    (StatusCode::OK, Json(value)).into_response()
}

fn error(status: StatusCode, code: &str, message: &str) -> Response {
    (status, Json(json!({ "error": code, "message": message }))).into_response()
}

fn bad_request(message: &str) -> Response {
    error(StatusCode::BAD_REQUEST, "bad_request", message)
}

fn not_found(message: &str) -> Response {
    error(StatusCode::NOT_FOUND, "not_found", message)
}

fn unauthorized() -> Response {
    error(
        StatusCode::UNAUTHORIZED,
        "unauthorized",
        "Sign in to run this action.",
    )
}

fn supervisor_down() -> Response {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "supervisor",
        "the supervisor is not running",
    )
}

async fn token_gate(
    state: Arc<HttpState>,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    let connection = request
        .extensions()
        .get::<ConnectInfo<Connection>>()
        .map(|info| info.0);
    if signed_in(&state, request.headers(), connection).await {
        return next.run(request).await;
    }
    unauthorized()
}

async fn signed_in(state: &HttpState, headers: &HeaderMap, connection: Option<Connection>) -> bool {
    token_allowed(state, headers) || owner::request_allowed(state.owner, connection, headers).await
}

fn token_allowed(state: &HttpState, headers: &HeaderMap) -> bool {
    if state.auth.cookie_valid(headers, state.http_port) {
        return true;
    }
    if let Some(token) = headers
        .get("x-synche-token")
        .and_then(|value| value.to_str().ok())
    {
        return state.auth.token_matches(token);
    }
    false
}

pub fn routes(state: Arc<HttpState>) -> Router {
    let ungated = Router::new()
        .route("/api/ticket", post(auth::issue_ticket))
        .route("/auth", get(auth::paste_form).post(auth::redeem))
        .route("/api/info", get(info))
        .route("/api/status", get(status))
        .route("/api/events", get(events))
        .route("/api/devices", get(devices))
        .route("/api/folders", get(folders))
        .route("/api/folders/{id}/rescan", post(rescan_folder))
        .route("/api/folders/{id}/errors", get(folder_errors))
        .route("/api/conflicts", get(conflicts))
        .route("/api/settings", get(settings))
        .with_state(state.clone());
    let gated_state = state.clone();
    let gated = Router::new()
        .route("/api/devices", post(pair_device))
        .route("/api/devices/{id}/accept", post(accept_device))
        .route("/api/devices/{id}/reject", post(reject_device))
        .route("/api/devices/{id}", delete(revoke_device))
        .route("/api/folders", post(create_folder))
        .route("/api/directories", post(directories))
        .route("/api/folders/{id}", delete(delete_folder))
        .route("/api/folders/{id}/share", post(share_folder))
        .route("/api/folders/{id}/unshare", post(unshare_folder))
        .route("/api/folders/{id}/accept", post(accept_offer))
        .route("/api/folders/{id}/adopt", post(adopt_folder))
        .route("/api/folders/{id}/vouches/clear", post(clear_vouches))
        .route("/api/conflicts/resolve", post(resolve_conflict))
        .route("/api/folders/{id}/worktrees/local", put(set_local_worktree))
        .route("/api/ticket/status", post(auth::ticket_status))
        .route("/api/settings", put(update_settings))
        .layer(middleware::from_fn(
            move |request: axum::extract::Request, next: Next| {
                let state = gated_state.clone();
                async move { token_gate(state, request, next).await }
            },
        ))
        .with_state(state);
    ungated.merge(gated)
}

fn local_addr() -> Option<String> {
    let socket = std::net::UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket
        .connect((std::net::Ipv4Addr::new(192, 0, 2, 1), 9))
        .ok()?;
    Some(socket.local_addr().ok()?.ip().to_string())
}

fn home_text(home: &std::path::Path) -> String {
    let relative = dirs::home_dir().and_then(|user| {
        let rest = home.strip_prefix(&user).ok()?;
        let short = std::path::Path::new("~");
        Some(if rest.as_os_str().is_empty() {
            short.to_path_buf()
        } else {
            short.join(rest)
        })
    });
    relative.as_deref().unwrap_or(home).display().to_string()
}

fn activity_rows(state: &HttpState, rows: &[Transfer]) -> Vec<serde_json::Value> {
    rows.iter()
        .map(|row| {
            json!({
                "direction": match row.direction {
                    Direction::Received => "received",
                    Direction::Sent => "sent",
                },
                "path": row.path,
                "device": device_id_text(row.device),
                "name": state.trust.device_name(&row.device),
                "at": row.at_ms,
            })
        })
        .collect()
}

async fn info(
    State(state): State<Arc<HttpState>>,
    connection: Option<axum::Extension<ConnectInfo<Connection>>>,
    headers: HeaderMap,
) -> Response {
    let signed_in = signed_in(&state, &headers, connection.map(|info| info.0.0)).await;
    let settings = state.trust.settings().await;
    let mut warnings = Vec::new();
    let tailscale = state.tailscale.borrow().clone();
    if let crate::discovery::tailscale::TailscaleStatus::Unavailable(reason) = tailscale {
        warnings.push(reason);
    }
    match settings.relays {
        RelayChoice::Off => warnings.push(
            "relays are off; devices behind NAT need LAN, Tailscale or a static address"
                .to_string(),
        ),
        RelayChoice::N0 => {}
        RelayChoice::Custom(_) => warnings.push("a custom relay is configured".to_string()),
    }
    if !settings.lan_discovery {
        warnings.push("LAN discovery is off; peers need static addresses".to_string());
    }
    warnings.extend(state.git.warning());
    ok_json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "device": device_id_text(state.device),
        "device_short": crate::util::paths::short_id(state.device.as_bytes()),
        "device_name": state.device_name,
        "addr": local_addr(),
        "http_port": state.http_port,
        "signed_in": signed_in,
        "sign_in_command": (!signed_in).then(|| sign_in::command_line("open --paste")),
        "sync_ports": state.sync_ports,
        "git": {
            "supported": state.git.supported(),
            "version": state.git.version().map(|version| version.to_string()),
            "reason": state.git.reason(),
        },
        "warnings": warnings,
    }))
}

async fn status(State(state): State<Arc<HttpState>>) -> Response {
    let status = supervisor::overall(
        &state.store,
        &state.trust,
        &state.registry,
        &state.sessions,
        &state.offers,
        &state.crashed,
    )
    .await;
    match status {
        Ok(status) => ok_json(json!(status)),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, "store", &e.to_string()),
    }
}

async fn events(
    State(state): State<Arc<HttpState>>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let rx = state.events.subscribe();
    Sse::new(event_stream(rx)).keep_alive(KeepAlive::default())
}

fn event_stream(
    rx: tokio::sync::broadcast::Receiver<SseEvent>,
) -> impl Stream<Item = Result<Event, Infallible>> {
    futures::stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(event) => {
                    let sse = Event::default().event(event.name()).data(event.json());
                    return Some((Ok(sse), rx));
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
            }
        }
    })
}

fn parse_device(text: &str) -> Option<DeviceId> {
    device_id_from_text(text).map(DeviceId::from_bytes)
}

fn device_error(status: StatusCode, e: TrustError) -> Response {
    match e {
        TrustError::NoRequest(_) => not_found("no pending pairing request for this device"),
        TrustError::NotPaired(_) => not_found("this device is not paired"),
        other => error(status, "trust", &other.to_string()),
    }
}

async fn devices(State(state): State<Arc<HttpState>>) -> Response {
    let now = state.clock.now_ms();
    ok_json(devices_view(&state.trust, &state.sessions, &state.book, now).await)
}

pub async fn devices_view(
    trust: &TrustStore,
    sessions: &SessionSet,
    book: &SharedBook,
    now: i64,
) -> serde_json::Value {
    let mut rows = Vec::new();
    for (id, name) in trust.devices() {
        let waiting = sessions.is_awaiting_accept(&id);
        let connected = sessions.is_live(&id) && !waiting;
        let error = sessions.error(&id);
        let (candidates, success) = {
            let book = book.locked();
            (book.candidates(&id, now), book.last_success(&id))
        };
        let addr = candidates
            .first()
            .map(|candidate| candidate.addr)
            .or(success.map(|(addr, _)| addr));
        let last_seen = sessions.ended_at(&id).max(success.map(|(_, at_ms)| at_ms));
        let path = connected.then(|| path_kind(&candidates));
        let git = sessions
            .capabilities(&id)
            .map(|bits| bits & crate::net::messages::CAP_GIT != 0);
        rows.push(json!({
            "id": device_id_text(id),
            "short": crate::util::paths::short_id(id.as_bytes()),
            "name": name,
            "connected": connected,
            "awaiting_accept": waiting,
            "path": path,
            "addr": addr.map(|addr| addr.ip().to_string()),
            "last_seen": last_seen,
            "git": git,
            "error": error,
        }));
    }
    let pending: Vec<serde_json::Value> = trust
        .pending_requests()
        .await
        .into_iter()
        .map(|request| {
            json!({
                "id": device_id_text(request.key),
                "short": crate::util::paths::short_id(request.key.as_bytes()),
                "name": request.name,
                "at": request.at_ms,
            })
        })
        .collect();
    let nearby: Vec<serde_json::Value> = book
        .locked()
        .lan_peers()
        .into_iter()
        .filter(|peer| !trust.is_trusted(&peer.id))
        .map(|peer| {
            json!({
                "id": device_id_text(peer.id),
                "short": crate::util::paths::short_id(peer.id.as_bytes()),
                "name": peer.name,
                "addr": peer.addrs.first().map(|addr| addr.to_string()),
            })
        })
        .collect();
    json!({
        "devices": rows,
        "pending": pending,
        "nearby": nearby,
    })
}

pub fn path_kind(candidates: &[crate::discovery::book::Candidate]) -> String {
    use crate::discovery::book::Source;
    for candidate in candidates {
        match candidate.source {
            Source::Tailscale => return "tailscale".to_string(),
            Source::LanMdns => return "lan".to_string(),
            Source::Static => return "static".to_string(),
            Source::LastSuccess => {}
        }
    }
    "last-success".to_string()
}

#[derive(Deserialize)]
struct PairBody {
    id: String,
    name: Option<String>,
}

async fn pair_device(State(state): State<Arc<HttpState>>, Json(body): Json<PairBody>) -> Response {
    let Some(device) = parse_device(&body.id) else {
        return bad_request("id is not a valid device key");
    };
    let name = body
        .name
        .clone()
        .unwrap_or_else(|| crate::util::paths::short_id(device.as_bytes()));
    match state.trust.pair(device, &name).await {
        Ok(()) => ok_json(json!({ "id": device_id_text(device), "name": name })),
        Err(e) => device_error(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn accept_device(State(state): State<Arc<HttpState>>, Path(id): Path<String>) -> Response {
    let Some(device) = parse_device(&id) else {
        return bad_request("id is not a valid device key");
    };
    match state.trust.accept(&device).await {
        Ok(request) => ok_json(json!({ "id": device_id_text(device), "name": request.name })),
        Err(e) => device_error(StatusCode::NOT_FOUND, e),
    }
}

async fn reject_device(State(state): State<Arc<HttpState>>, Path(id): Path<String>) -> Response {
    let Some(device) = parse_device(&id) else {
        return bad_request("id is not a valid device key");
    };
    if state.trust.reject(&device).await {
        ok_json(json!({ "id": device_id_text(device) }))
    } else {
        not_found("no pending pairing request for this device")
    }
}

async fn revoke_device(State(state): State<Arc<HttpState>>, Path(id): Path<String>) -> Response {
    let Some(device) = parse_device(&id) else {
        return bad_request("id is not a valid device key");
    };
    match state.trust.revoke(&device).await {
        Ok(()) => ok_json(json!({ "id": device_id_text(device) })),
        Err(TrustError::NotPaired(_)) => not_found("this device is not paired"),
        Err(e) => device_error(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

fn folder_state_view(
    state: &HttpState,
    id: u128,
    name: String,
    state_text: String,
) -> serde_json::Value {
    let crashed = state.crashed.locked().get(&id).cloned();
    let mut view = json!({
        "id": format!("{id:x}"),
        "name": name,
        "state": state_text,
    });
    if let Some(error) = crashed {
        view["state"] = json!(format!("error: {error}"));
    }
    view
}

async fn folders(State(state): State<Arc<HttpState>>) -> Response {
    let rows = match state.store.all_folders().await {
        Ok(rows) => rows,
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, "store", &e.to_string()),
    };
    let home = state.trust.settings().await.home_path;
    let real_home = crate::util::paths::real_path(&home).unwrap_or_else(|_| home.clone());
    let mut out = Vec::new();
    for row in rows {
        let id = row.folder_id;
        let link = state.registry.links().get(id);
        if link
            .as_ref()
            .is_some_and(|link| link.state == LinkState::Removed)
        {
            continue;
        }
        let ctx = state.registry.get(id);
        let status = ctx.as_ref().map(|ctx| ctx.status());
        let state_text = match &status {
            Some(status) => supervisor::folder_state_text(&status.state),
            None => row.state.clone(),
        };
        let mut view = folder_state_view(&state, id, row.name.clone(), state_text);
        let counts = state.store.folder_counts(id).await.unwrap_or_default();
        if let Ok(root) = root_of(&state.store, &home, &row).await {
            view["path"] = json!(home_text(&root));
            view["root"] = json!(match root.strip_prefix(&home) {
                Ok(inner) => real_home.join(inner),
                Err(_) => root,
            });
        }
        view["worktree_of"] = json!(link.map(|link| format!("{:x}", link.parent)));
        view["items"] = json!(counts.items);
        view["needs"] = json!(counts.needs);
        view["pending"] = json!(counts.pending);
        view["errors"] = json!(counts.errors);
        let activity = ctx
            .as_ref()
            .map(|ctx| ctx.activity.view())
            .unwrap_or_default();
        view["activity"] = json!({
            "active": activity_rows(&state, &activity.active),
            "recent": activity_rows(&state, &activity.recent),
        });
        view["warning"] = json!(ctx.as_ref().and_then(|ctx| ctx.warning()));
        let divergences = ctx
            .as_ref()
            .map(|ctx| ctx.git_divergences())
            .unwrap_or_default();
        let worktrees = ctx
            .as_ref()
            .map(|ctx| ctx.git_worktrees())
            .unwrap_or_default();
        let statuses = ctx.as_ref().map(|ctx| ctx.git_status()).unwrap_or_default();
        let mut repos: BTreeMap<String, serde_json::Value> = BTreeMap::new();
        for (repo, per_device) in divergences {
            let path = if repo.is_empty() {
                ".".to_string()
            } else {
                repo
            };
            let diverged: Vec<serde_json::Value> = per_device
                .into_iter()
                .flat_map(|(device, rows)| {
                    let name = state.trust.device_name(&device);
                    rows.into_iter().map(move |entry| {
                        json!({
                            "branch": entry.branch,
                            "device": device_id_text(device),
                            "name": name.clone(),
                            "ahead": entry.ahead,
                            "behind": entry.behind,
                        })
                    })
                })
                .collect();
            repos.insert(
                path.clone(),
                json!({
                    "path": path,
                    "head": null,
                    "dirty": null,
                    "peers": [],
                    "diverged": diverged
                }),
            );
        }
        for (repo, views) in worktrees {
            let path = if repo.is_empty() {
                ".".to_string()
            } else {
                repo
            };
            let entry = repos.entry(path.clone()).or_insert_with(|| {
                json!({
                    "path": path,
                    "head": null,
                    "dirty": null,
                    "peers": [],
                    "diverged": []
                })
            });
            entry["worktrees"] = json!(
                views
                    .iter()
                    .map(|view| {
                        let mut row = json!({
                            "path": view.path,
                            "state": view.state.kind_text(),
                        });
                        if let Some(head) = &view.head {
                            row["head"] = json!(head);
                        }
                        if let Some(note) = &view.note {
                            row["note"] = json!(note);
                        }
                        row
                    })
                    .collect::<Vec<_>>()
            );
        }
        for (repo, status) in statuses {
            let path = if repo.is_empty() {
                ".".to_string()
            } else {
                repo
            };
            let entry = repos
                .entry(path.clone())
                .or_insert_with(|| json!({ "path": path, "diverged": [] }));
            entry["head"] = json!(status.head);
            entry["dirty"] = json!(status.dirty);
            entry["peers"] = json!(
                status
                    .peers
                    .iter()
                    .map(|peer| {
                        json!({
                            "device": device_id_text(peer.device),
                            "name": state.trust.device_name(&peer.device),
                            "ahead": peer.ahead,
                            "behind": peer.behind,
                        })
                    })
                    .collect::<Vec<_>>()
            );
        }
        view["repos"] = json!(repos.into_values().collect::<Vec<_>>());
        view["shares"] = json!(
            state
                .store
                .shares_for(id)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|device| {
                    json!({
                        "id": device_id_text(device),
                        "short": crate::util::paths::short_id(device.as_bytes()),
                        "name": state.trust.device_name(&device),
                    })
                })
                .collect::<Vec<_>>()
        );
        out.push(view);
    }
    let offers: Vec<serde_json::Value> = state
        .offers
        .list()
        .into_iter()
        .map(|offer| {
            json!({
                "id": format!("{:x}", offer.folder_id),
                "name": offer.name_hint,
                "path": validate_folder_name(&offer.name_hint)
                    .ok()
                    .map(|name| home_text(&home.join(name))),
                "from": device_id_text(offer.from),
            })
        })
        .collect();
    ok_json(json!({ "folders": out, "offers": offers }))
}

#[derive(Deserialize)]
struct PlaceBody {
    name: Option<String>,
    path: Option<String>,
    merge_existing: Option<bool>,
}

impl PlaceBody {
    fn location(&self) -> Option<Location> {
        match (&self.path, &self.name) {
            (Some(path), _) => Some(Location::At(path.into())),
            (None, Some(name)) => Some(Location::InHome(name.clone())),
            (None, None) => None,
        }
    }
}

const MAX_DIRECTORIES: usize = 50;

#[derive(Deserialize)]
struct DirectoriesQuery {
    path: String,
}

async fn directories(Json(query): Json<DirectoriesQuery>) -> Response {
    let found = tokio::task::spawn_blocking(move || matching_directories(&query.path)).await;
    ok_json(json!({ "directories": found.unwrap_or_default() }))
}

fn matching_directories(typed: &str) -> Vec<String> {
    let Some(split) = typed.rfind(std::path::is_separator) else {
        return Vec::new();
    };
    let (base, prefix) = typed.split_at(split + 1);
    let parent = expand_user(std::path::Path::new(base));
    if !parent.is_absolute() {
        return Vec::new();
    }
    let prefix = prefix.to_lowercase();
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.to_lowercase().starts_with(&prefix))
        .filter(|name| prefix.starts_with('.') || !name.starts_with('.'))
        .collect();
    names.sort_unstable();
    names.truncate(MAX_DIRECTORIES);
    names.iter().map(|name| format!("{base}{name}")).collect()
}

async fn create_folder(
    State(state): State<Arc<HttpState>>,
    Json(body): Json<PlaceBody>,
) -> Response {
    let Some(location) = body.location() else {
        return bad_request("give a name or a path");
    };
    let (done, answer) = tokio::sync::oneshot::channel();
    if state
        .control
        .send(SupCommand::CreateFolder { location, done })
        .await
        .is_err()
    {
        return supervisor_down();
    }
    match answer.await {
        Ok(Ok(id)) => (
            StatusCode::CREATED,
            Json(json!({ "id": format!("{id:x}") })),
        )
            .into_response(),
        Ok(Err(message)) => bad_request(&message),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "supervisor",
            "the supervisor dropped the command",
        ),
    }
}

fn parse_folder_id(text: &str) -> Option<u128> {
    u128::from_str_radix(text, 16).ok()
}

async fn delete_folder(State(state): State<Arc<HttpState>>, Path(id): Path<String>) -> Response {
    let Some(folder) = parse_folder_id(&id) else {
        return bad_request("id is not a folder id");
    };
    let (done, answer) = tokio::sync::oneshot::channel();
    if state
        .control
        .send(SupCommand::DeleteFolder { folder, done })
        .await
        .is_err()
    {
        return supervisor_down();
    }
    match answer.await {
        Ok(Ok(())) => {
            state.offers.remove(folder);
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(Err(message)) if message == "folder not found" => not_found(&message),
        Ok(Err(message)) => bad_request(&message),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "supervisor",
            "the supervisor dropped the command",
        ),
    }
}

#[derive(Deserialize)]
struct DeviceBody {
    device: String,
}

async fn share_unshare(state: Arc<HttpState>, id: &str, body: DeviceBody, on: bool) -> Response {
    let Some(folder) = parse_folder_id(id) else {
        return bad_request("id is not a folder id");
    };
    let Some(device) = parse_device(&body.device) else {
        return bad_request("device is not a valid device key");
    };
    if !state.trust.is_trusted(&device) {
        return bad_request("device is not paired");
    }
    let Some(ctx) = state.registry.get(folder) else {
        return not_found("folder not found");
    };
    if let Err(e) = state.store.set_share(folder, device, on).await {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "store", &e.to_string());
    }
    ctx.set_shared(device, on);
    if !on {
        ctx.clear_device_git(device);
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn share_folder(
    State(state): State<Arc<HttpState>>,
    Path(id): Path<String>,
    Json(body): Json<DeviceBody>,
) -> Response {
    share_unshare(state, &id, body, true).await
}

async fn unshare_folder(
    State(state): State<Arc<HttpState>>,
    Path(id): Path<String>,
    Json(body): Json<DeviceBody>,
) -> Response {
    share_unshare(state, &id, body, false).await
}

#[derive(Deserialize)]
struct LocalWorktreeBody {
    path: String,
    local: bool,
}

async fn set_local_worktree(
    State(state): State<Arc<HttpState>>,
    Path(id): Path<String>,
    Json(body): Json<LocalWorktreeBody>,
) -> Response {
    let Some(folder) = parse_folder_id(&id) else {
        return bad_request("id is not a folder id");
    };
    let (done, answer) = tokio::sync::oneshot::channel();
    if state
        .control
        .send(SupCommand::SetLocalWorktree {
            folder,
            path: body.path,
            local: body.local,
            done,
        })
        .await
        .is_err()
    {
        return supervisor_down();
    }
    match answer.await {
        Ok(Ok(())) => ok_json(json!({ "folder": format!("{folder:x}"), "local": body.local })),
        Ok(Err(message)) if message == "folder not found" => not_found(&message),
        Ok(Err(message)) => bad_request(&message),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "supervisor",
            "the supervisor dropped the command",
        ),
    }
}

async fn accept_offer(
    State(state): State<Arc<HttpState>>,
    Path(id): Path<String>,
    Json(body): Json<PlaceBody>,
) -> Response {
    let Some(location) = body.location() else {
        return bad_request("give a name or a path");
    };
    let Some(folder) = parse_folder_id(&id) else {
        return bad_request("id is not a folder id");
    };
    let from = state
        .offers
        .list()
        .into_iter()
        .find(|offer| offer.folder_id == folder)
        .map(|offer| offer.from);
    let (done, answer) = tokio::sync::oneshot::channel();
    if state
        .control
        .send(SupCommand::AcceptOffer {
            folder,
            location,
            merge_existing: body.merge_existing.unwrap_or(false),
            from,
            done,
        })
        .await
        .is_err()
    {
        return supervisor_down();
    }
    match answer.await {
        Ok(Ok(())) => {
            state.offers.remove(folder);
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(Err(message)) if message == "confirm_merge" => error(
            StatusCode::CONFLICT,
            "confirm_merge",
            "the target directory exists; resend with merge_existing: true to merge into it",
        ),
        Ok(Err(message)) => bad_request(&message),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "supervisor",
            "the supervisor dropped the command",
        ),
    }
}

fn folder_id_or_404(state: &HttpState, id: &str) -> Result<u128, FolderLookupFail> {
    let Some(folder) = parse_folder_id(id) else {
        return Err(FolderLookupFail::BadId);
    };
    if state.registry.get(folder).is_none() {
        return Err(FolderLookupFail::Missing);
    }
    Ok(folder)
}

#[derive(Clone, Copy)]
enum FolderLookupFail {
    BadId,
    Missing,
}

impl FolderLookupFail {
    fn response(self) -> Response {
        match self {
            FolderLookupFail::BadId => bad_request("id is not a folder id"),
            FolderLookupFail::Missing => not_found("folder not found"),
        }
    }
}

async fn rescan_folder(State(state): State<Arc<HttpState>>, Path(id): Path<String>) -> Response {
    let folder = match folder_id_or_404(&state, &id) {
        Ok(folder) => folder,
        Err(fail) => return fail.response(),
    };
    let Some(sender) = state.registry.sender(folder) else {
        return error(
            StatusCode::CONFLICT,
            "folder_down",
            "the folder actor is not running",
        );
    };
    let _ = sender.send(FolderMsg::Rescan).await;
    StatusCode::NO_CONTENT.into_response()
}

async fn adopt_folder(State(state): State<Arc<HttpState>>, Path(id): Path<String>) -> Response {
    let folder = match folder_id_or_404(&state, &id) {
        Ok(folder) => folder,
        Err(fail) => return fail.response(),
    };
    let Some(sender) = state.registry.sender(folder) else {
        return error(
            StatusCode::CONFLICT,
            "folder_down",
            "the folder actor is not running",
        );
    };
    let _ = sender.send(FolderMsg::Command(ApiCommand::Readopt)).await;
    StatusCode::NO_CONTENT.into_response()
}

async fn clear_vouches(State(state): State<Arc<HttpState>>, Path(id): Path<String>) -> Response {
    let Some(folder) = parse_folder_id(&id) else {
        return bad_request("id is not a folder id");
    };
    if state
        .store
        .folder_row(folder)
        .await
        .ok()
        .flatten()
        .is_none()
    {
        return not_found("folder not found");
    }
    match state.trust.clear_vouches(folder).await {
        Ok(removed) => ok_json(json!({ "removed": removed })),
        Err(e) => device_error(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn folder_errors(State(state): State<Arc<HttpState>>, Path(id): Path<String>) -> Response {
    let folder = match folder_id_or_404(&state, &id) {
        Ok(folder) => folder,
        Err(fail) => return fail.response(),
    };
    let items: Vec<serde_json::Value> = state
        .store
        .item_errors_for_folder(folder)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|row| json!({ "path": row.path.as_str(), "error": row.error }))
        .collect();
    let failed: Vec<serde_json::Value> = state
        .store
        .failed_needs(folder)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|need| {
            json!({
                "path": need.path.as_str(),
                "error": need.last_error.unwrap_or_else(|| "failed".to_string()),
                "attempts": need.attempts,
            })
        })
        .collect();
    ok_json(json!({ "items": items, "failed_needs": failed }))
}

async fn conflicts(State(state): State<Arc<HttpState>>) -> Response {
    let rows = match state.store.all_folders().await {
        Ok(rows) => rows,
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, "store", &e.to_string()),
    };
    let mut out = Vec::new();
    for row in rows {
        let copies = state
            .store
            .conflict_rows(row.folder_id)
            .await
            .unwrap_or_default();
        for copy in copies {
            if !copy.file.path.is_conflict_file() {
                continue;
            }
            let origin = copy
                .file
                .path
                .conflict_origin()
                .map(|origin| origin.as_str().to_string())
                .unwrap_or_else(|| copy.file.path.as_str().to_string());
            out.push(json!({
                "folder_id": format!("{:x}", row.folder_id),
                "folder": row.name,
                "copy_path": copy.file.path.as_str(),
                "origin_path": origin,
            }));
        }
    }
    ok_json(json!({ "conflicts": out }))
}

#[derive(Deserialize)]
struct ResolveBody {
    folder_id: String,
    copy_path: String,
    action: String,
}

async fn resolve_conflict(
    State(state): State<Arc<HttpState>>,
    Json(body): Json<ResolveBody>,
) -> Response {
    let Some(folder) = parse_folder_id(&body.folder_id) else {
        return bad_request("folder_id is not a folder id");
    };
    let action = match body.action.as_str() {
        "keep-mine" => ResolveAction::KeepMine,
        "keep-theirs" => ResolveAction::KeepTheirs,
        _ => return bad_request("action must be keep-mine or keep-theirs"),
    };
    let Ok(copy_path) = RelativePath::try_new(&body.copy_path) else {
        return bad_request("copy_path is not a valid relative path");
    };
    let Some(sender) = state.registry.sender(folder) else {
        return not_found("folder not found");
    };
    let row = state
        .store
        .get_file(folder, &copy_path)
        .await
        .ok()
        .flatten();
    match row {
        Some(row) if !row.file.deleted => {}
        _ => return not_found("this conflict has already been resolved"),
    }
    let _ = sender
        .send(FolderMsg::Command(ApiCommand::ResolveConflict {
            copy_path,
            action,
        }))
        .await;
    StatusCode::NO_CONTENT.into_response()
}

async fn restore_settings(
    state: &Arc<HttpState>,
    previous: &crate::identity::Settings,
    changed: &[String],
) {
    let _ = state
        .trust
        .modify_config(|doc| {
            for key in changed {
                match key.as_str() {
                    "home_path" => doc.set_home_path(&previous.home_path),
                    "relays" => doc.set_relays(previous.relays.clone()),
                    "lan_discovery" => doc.set_lan_discovery(previous.lan_discovery),
                    "tailscale_auto_approve" => {
                        doc.set_auto_approve(previous.tailscale_auto_approve)
                    }
                    _ => {}
                }
            }
        })
        .await;
    if changed.iter().any(|key| key == "tailscale_auto_approve") {
        state
            .trust
            .set_auto_approve(previous.tailscale_auto_approve);
    }
}

async fn settings(State(state): State<Arc<HttpState>>) -> Response {
    let settings = state.trust.settings().await;
    ok_json(json!({
        "home_path": settings.home_path.display().to_string(),
        "home_text": home_text(&settings.home_path),
        "relays": settings.relays.as_text(),
        "lan_discovery": settings.lan_discovery,
        "tailscale_auto_approve": settings.tailscale_auto_approve,
    }))
}

#[derive(Deserialize)]
struct SettingsBody {
    home_path: Option<String>,
    relays: Option<String>,
    lan_discovery: Option<bool>,
    tailscale_auto_approve: Option<bool>,
}

async fn update_settings(
    State(state): State<Arc<HttpState>>,
    Json(body): Json<SettingsBody>,
) -> Response {
    let Ok(relays) = body.relays.as_deref().map(RelayChoice::parse).transpose() else {
        return bad_request("relays must be \"off\", \"n0\" or a relay URL");
    };
    let home_path = body
        .home_path
        .as_deref()
        .map(|typed| expand_user(std::path::Path::new(typed)));
    if let Some(home_path) = &home_path {
        if !home_path.is_dir() {
            return bad_request(&format!("{} is not a directory", home_path.display()));
        }
        if let Err(message) = check_home(&state.store, home_path).await {
            return bad_request(&message);
        }
    }
    let mut changed: Vec<String> = Vec::new();
    let apply = |doc: &mut crate::config::ConfigDoc| {
        if let Some(home_path) = &home_path {
            doc.set_home_path(home_path);
            changed.push("home_path".to_string());
        }
        if let Some(choice) = relays {
            doc.set_relays(choice);
            changed.push("relays".to_string());
        }
        if let Some(lan) = body.lan_discovery {
            doc.set_lan_discovery(lan);
            changed.push("lan_discovery".to_string());
        }
        if let Some(auto) = body.tailscale_auto_approve {
            doc.set_auto_approve(auto);
            changed.push("tailscale_auto_approve".to_string());
        }
    };
    let previous = state.trust.settings().await;
    if let Err(e) = state.trust.modify_config(apply).await {
        return device_error(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    if let Some(auto) = body.tailscale_auto_approve {
        state.trust.set_auto_approve(auto);
    }
    if let Some(home_path) = &home_path {
        let (done, answer) = tokio::sync::oneshot::channel();
        if state
            .control
            .send(SupCommand::ReloadHome {
                path: home_path.clone(),
                done,
            })
            .await
            .is_err()
        {
            restore_settings(&state, &previous, &changed).await;
            return supervisor_down();
        }
        let outcome = answer.await;
        if !matches!(outcome, Ok(Ok(()))) {
            restore_settings(&state, &previous, &changed).await;
            let message = match outcome {
                Ok(Err(message)) => message,
                _ => "the supervisor dropped the command".to_string(),
            };
            return bad_request(&message);
        }
    }
    let restart_required = body.relays.is_some() || body.lan_discovery.is_some();
    let _ = state
        .events
        .send(SseEvent::SettingsChanged { keys: changed });
    ok_json(json!({ "restart_required": restart_required }))
}
