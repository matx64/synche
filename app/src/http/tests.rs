use crate::config;
use crate::discovery::{SharedBook, shared_book};
use crate::folder::pull_worker::PullWorker;
use crate::folder::serve::Offers;
use crate::folder::{FolderRegistry, WallClock};
use crate::http::owner::{self, Connection};
use crate::http::sse;
use crate::http::sse::SseEvent;
use crate::http::{HttpState, server};
use crate::identity::{DeviceKey, NoWhois, TrustStore, now_unix_ms};
use crate::net::registry::SessionSet;
use crate::store::{Store, StoreLimits};
use crate::supervisor::{SupCommand, SupDeps};
use crate::util::paths::RelativePath;
use axum::{
    body::Body,
    extract::ConnectInfo,
    http::{Request, StatusCode, header},
};
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicI64, Ordering};
use tower::ServiceExt;
use tower_http::trace::TraceLayer;

struct TickClock(AtomicI64);

impl WallClock for TickClock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

impl TickClock {
    fn advance(&self, ms: i64) {
        self.0.fetch_add(ms, Ordering::SeqCst);
    }
}

const TOKEN: [u8; 32] = [7; 32];
const OWNER_PORT: u16 = 9;

struct TestHttp {
    _dir: tempfile::TempDir,
    state: Arc<HttpState>,
    router: axum::Router,
    clock: Arc<TickClock>,
}

async fn test_http() -> TestHttp {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path().to_path_buf();
    let data = root.join("data");
    let config_dir = root.join("config");
    let home = root.join("home");
    std::fs::create_dir_all(&data).expect("data dir");
    std::fs::create_dir_all(&home).expect("home dir");
    let key = DeviceKey::generate().expect("device key");
    let device = key.id();
    let store = Arc::new(
        Store::open(
            &data,
            device,
            Arc::new(key),
            now_unix_ms(),
            StoreLimits::default(),
        )
        .await
        .expect("store"),
    );
    let doc = default_doc(&config_dir, &home).await;
    let clock = Arc::new(TickClock(AtomicI64::new(now_unix_ms())));
    let trust = TrustStore::new(doc, config_dir, device, store.clone(), Arc::new(NoWhois));
    let sessions = SessionSet::new(device);
    let registry = FolderRegistry::new();
    let offers = Arc::new(Offers::default());
    let puller = PullWorker::new(store.clone(), registry.clone(), sessions.clone());
    let (events, _events_rx) = sse::channel();
    let (control, command_rx) = tokio::sync::mpsc::channel::<SupCommand>(16);
    let book: SharedBook = shared_book(0);
    let deps = SupDeps {
        device,
        device_name: "test-node".to_string(),
        instance: [1; 16],
        store: store.clone(),
        trust: trust.clone(),
        registry: registry.clone(),
        sessions: sessions.clone(),
        puller,
        holdoff: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        clock: clock.clone(),
        git: Default::default(),
        git_peer: None,
        start_watcher: false,
        mailbox: 64,
        crashed: Arc::new(StdMutex::new(Default::default())),
        own_dirs: vec![data],
    };
    tokio::spawn(drain_commands(deps.clone(), command_rx));
    let state = Arc::new(HttpState {
        device,
        device_name: "test-node".to_string(),
        store,
        trust,
        registry,
        sessions,
        offers,
        events,
        control,
        auth: crate::http::auth::Auth::new(TOKEN),
        tailscale: tokio::sync::watch::channel(
            crate::discovery::tailscale::TailscaleStatus::Starting,
        )
        .1,
        book,
        sync_ports: vec![0],
        http_port: 1,
        clock: clock.clone(),
        crashed: deps.crashed.clone(),
        git: deps.git,
        owner: |connection| connection.client.port() == OWNER_PORT,
    });
    let router = server::served_router(state.clone(), std::net::IpAddr::from([127, 0, 0, 1]), 1)
        .layer(TraceLayer::new_for_http());
    TestHttp {
        _dir: dir,
        state,
        router,
        clock,
    }
}

async fn drain_commands(deps: SupDeps, mut rx: tokio::sync::mpsc::Receiver<SupCommand>) {
    let mut fleet = crate::supervisor::Fleet::new();
    while let Some(command) = rx.recv().await {
        crate::supervisor::handle_command(&deps, &mut fleet, command).await;
    }
}

async fn default_doc(config_dir: &Path, home: &Path) -> config::ConfigDoc {
    std::fs::create_dir_all(config_dir).expect("config dir");
    let path = config_dir.join("config.toml");
    std::fs::write(&path, format!("home_path = \"{}\"\n", home.display())).expect("config write");
    let load = config::load(config_dir).await.expect("config load");
    load.doc
}

async fn send(router: &axum::Router, request: Request<Body>) -> axum::response::Response {
    router
        .clone()
        .oneshot(request)
        .await
        .expect("oneshot response")
}

fn get(uri: &str, host: &str) -> Request<Body> {
    Request::builder()
        .uri(uri)
        .header(header::HOST, host)
        .body(Body::empty())
        .expect("request builds")
}

fn request_with(
    method: Method2,
    uri: &str,
    host: &str,
    body: Body,
    headers: Vec<(&str, String)>,
) -> Request<Body> {
    let mut builder = Request::builder()
        .method(match method {
            Method2::Post => hyper::Method::POST,
            Method2::Put => hyper::Method::PUT,
            Method2::Delete => hyper::Method::DELETE,
        })
        .uri(uri)
        .header(header::HOST, host);
    for (name, value) in headers {
        builder = builder.header(name, value);
    }
    builder.body(body).expect("request builds")
}

enum Method2 {
    Post,
    Put,
    Delete,
}

fn token_header() -> Vec<(&'static str, String)> {
    let hex: String = TOKEN.iter().map(|byte| format!("{byte:02x}")).collect();
    vec![("x-synche-token", hex)]
}

fn json_body(value: &Value) -> Body {
    Body::from(value.to_string())
}

fn json_request(
    method: Method2,
    uri: &str,
    value: &Value,
    headers: Vec<(&str, String)>,
) -> Request<Body> {
    let mut headers = headers;
    headers.push(("content-type", "application/json".to_string()));
    request_with(method, uri, "localhost:1", json_body(value), headers)
}

async fn body_json(response: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("body");
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

#[tokio::test]
async fn test_request_guard() {
    let env = test_http().await;
    let router = &env.router;
    let rows: Vec<(Request<Body>, StatusCode)> = vec![
        (get("/", "localhost:1"), StatusCode::OK),
        (get("/", "127.0.0.1:1"), StatusCode::OK),
        (get("/", "[::1]:1"), StatusCode::OK),
        (get("/", "evil.example:1"), StatusCode::FORBIDDEN),
        (get("/", "localhost.localdomain:1"), StatusCode::FORBIDDEN),
        (
            Request::builder()
                .uri("/")
                .body(Body::empty())
                .expect("no host request"),
            StatusCode::FORBIDDEN,
        ),
        (get("/api/info", "localhost:1"), StatusCode::OK),
        (
            request_with(
                Method2::Post,
                "/api/devices",
                "localhost:1",
                json_body(&json!({"id": "x"})),
                Vec::new(),
            ),
            StatusCode::FORBIDDEN,
        ),
        (
            request_with(
                Method2::Post,
                "/api/devices",
                "localhost:1",
                json_body(&json!({})),
                vec![("origin", "http://localhost:1".to_string())],
            ),
            StatusCode::UNAUTHORIZED,
        ),
        (
            request_with(
                Method2::Post,
                "/api/devices",
                "localhost:1",
                json_body(&json!({})),
                vec![("origin", "http://evil.example:1".to_string())],
            ),
            StatusCode::FORBIDDEN,
        ),
        (
            request_with(
                Method2::Post,
                "/api/devices",
                "evil.example:1",
                json_body(&json!({})),
                token_header(),
            ),
            StatusCode::FORBIDDEN,
        ),
        (
            request_with(
                Method2::Post,
                "/api/devices",
                "localhost:1",
                json_body(&json!({})),
                {
                    let mut headers = token_header();
                    headers.push(("content-type", "application/json".to_string()));
                    headers
                },
            ),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ];
    for (request, expected) in rows {
        let response = send(router, request).await;
        assert_eq!(response.status(), expected, "guard row status");
    }
    let ok = send(router, get("/api/info", "localhost:1")).await;
    let headers = ok.headers();
    assert!(headers.contains_key("x-synche-version"));
    assert_eq!(
        headers.get("x-content-type-options").expect("nosniff"),
        "nosniff"
    );
    assert_eq!(headers.get("x-frame-options").expect("frame"), "DENY");
    assert_eq!(
        headers.get("content-security-policy").expect("csp"),
        "frame-ancestors 'none'"
    );
    let denied = send(router, get("/", "evil.example:1")).await;
    let headers = denied.headers();
    assert_eq!(
        headers.get("x-frame-options").expect("frame on 403"),
        "DENY"
    );
    assert!(headers.contains_key("x-content-type-options"));
    assert!(headers.contains_key("content-security-policy"));
    let info = body_json(send(router, get("/api/info", "localhost:1")).await).await;
    assert_eq!(info["version"], env!("CARGO_PKG_VERSION"));
    assert!(info["device"].as_str().is_some());
    assert!(info["warnings"].is_array());
}

#[tokio::test]
async fn test_token_tickets() {
    let env = test_http().await;
    let router = &env.router;
    let gate = request_with(
        Method2::Post,
        "/api/devices",
        "localhost:1",
        json_body(&json!({})),
        vec![("origin", "http://localhost:1".to_string())],
    );
    assert_eq!(send(router, gate).await.status(), StatusCode::UNAUTHORIZED);
    let wrong = request_with(
        Method2::Post,
        "/api/ticket",
        "localhost:1",
        Body::empty(),
        vec![("x-synche-token", "00".repeat(32))],
    );
    assert_eq!(send(router, wrong).await.status(), StatusCode::UNAUTHORIZED);
    let issued = send(
        router,
        request_with(
            Method2::Post,
            "/api/ticket",
            "localhost:1",
            Body::empty(),
            token_header(),
        ),
    )
    .await;
    assert_eq!(issued.status(), StatusCode::OK);
    let ticket = body_json(issued).await["ticket"]
        .as_str()
        .expect("ticket string")
        .to_string();
    let redeem = request_with(
        Method2::Post,
        "/auth",
        "localhost:1",
        Body::from(format!("ticket={ticket}")),
        vec![("origin", "null".to_string())],
    );
    let redeemed = send(router, redeem).await;
    assert_eq!(redeemed.status(), StatusCode::SEE_OTHER);
    let cookie = redeemed
        .headers()
        .get(header::SET_COOKIE)
        .expect("cookie set")
        .to_str()
        .expect("cookie text")
        .to_string();
    assert!(cookie.starts_with("synche_session_1="));
    assert!(cookie.contains("HttpOnly"));
    assert!(cookie.contains("SameSite=Strict"));
    assert!(cookie.contains("Path=/"));
    let again = request_with(
        Method2::Post,
        "/auth",
        "localhost:1",
        Body::from(format!("ticket={ticket}")),
        vec![("origin", "null".to_string())],
    );
    assert_eq!(send(router, again).await.status(), StatusCode::UNAUTHORIZED);
    let multibyte = request_with(
        Method2::Post,
        "/auth",
        "localhost:1",
        Body::from("ticket=a\u{e9}b"),
        vec![
            (
                "content-type",
                "application/x-www-form-urlencoded".to_string(),
            ),
            ("origin", "null".to_string()),
        ],
    );
    assert_eq!(
        send(router, multibyte).await.status(),
        StatusCode::UNAUTHORIZED
    );
    let multibyte_status = body_json(
        send(
            router,
            json_request(
                Method2::Post,
                "/api/ticket/status",
                &json!({"ticket": "a\u{e9}b"}),
                token_header(),
            ),
        )
        .await,
    )
    .await;
    assert_eq!(multibyte_status["live"], json!(false));
    let forged = request_with(
        Method2::Post,
        "/api/devices",
        "localhost:1",
        json_body(&json!({})),
        vec![
            ("cookie", format!("synche_session_1={}", "ab".repeat(32))),
            ("origin", "http://localhost:1".to_string()),
        ],
    );
    assert_eq!(
        send(router, forged).await.status(),
        StatusCode::UNAUTHORIZED
    );
    let issued_value = cookie.split(';').next().expect("cookie pair").to_string();
    let gated = request_with(
        Method2::Post,
        "/api/devices",
        "localhost:1",
        json_body(&json!({})),
        vec![
            ("cookie", issued_value),
            ("origin", "http://localhost:1".to_string()),
            ("content-type", "application/json".to_string()),
        ],
    );
    assert_eq!(
        send(router, gated).await.status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let second = body_json(
        send(
            router,
            request_with(
                Method2::Post,
                "/api/ticket",
                "localhost:1",
                Body::empty(),
                token_header(),
            ),
        )
        .await,
    )
    .await;
    let ticket2 = second["ticket"]
        .as_str()
        .expect("second ticket")
        .to_string();
    let foreign = request_with(
        Method2::Post,
        "/auth",
        "evil.example:1",
        Body::from(format!("ticket={ticket2}")),
        vec![("origin", "http://evil.example:1".to_string())],
    );
    assert_eq!(send(router, foreign).await.status(), StatusCode::FORBIDDEN);
    let foreign_origin = request_with(
        Method2::Post,
        "/auth",
        "localhost:1",
        Body::from(format!("ticket={ticket2}")),
        vec![("origin", "http://evil.example:1".to_string())],
    );
    assert_eq!(
        send(router, foreign_origin).await.status(),
        StatusCode::FORBIDDEN
    );
    for _ in 0..3 {
        let more = send(
            router,
            request_with(
                Method2::Post,
                "/api/ticket",
                "localhost:1",
                Body::empty(),
                token_header(),
            ),
        )
        .await;
        assert_eq!(more.status(), StatusCode::OK);
    }
    let capped = send(
        router,
        request_with(
            Method2::Post,
            "/api/ticket",
            "localhost:1",
            Body::empty(),
            token_header(),
        ),
    )
    .await;
    assert_eq!(capped.status(), StatusCode::TOO_MANY_REQUESTS);
    let still_live = body_json(
        send(
            router,
            json_request(
                Method2::Post,
                "/api/ticket/status",
                &json!({"ticket": ticket2}),
                token_header(),
            ),
        )
        .await,
    )
    .await;
    assert_eq!(still_live["live"], json!(true));
    env.clock.advance(61_000);
    let expired = request_with(
        Method2::Post,
        "/auth",
        "localhost:1",
        Body::from(format!("ticket={ticket2}")),
        vec![("origin", "null".to_string())],
    );
    assert_eq!(
        send(router, expired).await.status(),
        StatusCode::UNAUTHORIZED
    );
    let status_after = body_json(
        send(
            router,
            json_request(
                Method2::Post,
                "/api/ticket/status",
                &json!({"ticket": ticket2}),
                token_header(),
            ),
        )
        .await,
    )
    .await;
    assert_eq!(status_after["live"], json!(false));
    let local = [127, 0, 0, 1];
    let own = "http://127.0.0.1:1";
    for (client, port, host, origin, extra, status) in [
        (local, OWNER_PORT, "127.0.0.1:1", own, None, 422),
        (local, 8, "127.0.0.1:1", own, None, 401),
        ([192, 168, 0, 9], OWNER_PORT, "127.0.0.1:1", own, None, 401),
        (
            local,
            OWNER_PORT,
            "127.0.0.1:1",
            "http://evil.example:1",
            None,
            403,
        ),
        (
            local,
            OWNER_PORT,
            "127.0.0.1:1",
            "http://localhost:1",
            None,
            401,
        ),
        (
            local,
            OWNER_PORT,
            "127.0.0.1:1",
            "http://[::1]:1",
            None,
            401,
        ),
        (
            local,
            OWNER_PORT,
            "localhost:1",
            "http://localhost:1",
            None,
            401,
        ),
        (
            local,
            OWNER_PORT,
            "127.0.0.1:1",
            own,
            Some("x-forwarded-for"),
            401,
        ),
        (
            local,
            OWNER_PORT,
            "127.0.0.1:1",
            own,
            Some("forwarded"),
            401,
        ),
    ] {
        let mut headers = vec![
            ("origin", origin.to_string()),
            ("content-type", "application/json".to_string()),
        ];
        headers.extend(extra.map(|name| (name, "192.168.0.9".to_string())));
        let mut request = request_with(
            Method2::Post,
            "/api/devices",
            host,
            json_body(&json!({})),
            headers,
        );
        request.extensions_mut().insert(ConnectInfo(Connection {
            client: SocketAddr::from((client, port)),
            server: Some(SocketAddr::from((local, 1))),
        }));
        assert_eq!(
            send(router, request).await.status().as_u16(),
            status,
            "{client:?}:{port} {host} {origin} {extra:?}"
        );
    }
    for listen in ["127.0.0.1:0", "[::1]:0"] {
        let listener = std::net::TcpListener::bind(listen).expect("listener");
        let server = listener.local_addr().expect("server address");
        let stream = std::net::TcpStream::connect(server).expect("client");
        let client = stream.local_addr().expect("client address");
        let connection = |client, server| Connection {
            client,
            server: Some(server),
        };
        assert!(owner::is_same_user(connection(client, server)), "{listen}");
        let mut other = client;
        other.set_port(server.port());
        assert!(!owner::is_same_user(connection(other, server)), "{listen}");
    }
    #[cfg(target_os = "linux")]
    {
        let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
             0: 0100007F:A780 0100007F:C001 01 00000000:00000000 00:00000000 00000000  1000        0 1\n\
             1: 0100007F:C002 0100007F:A780 06 00000000:00000000 00:00000000 00000000  1000        0 2\n\
             2: 0100007F:C001 0100007F:A780 01 00000000:00000000 00:00000000 00000000  1001        0 3\n";
        for (port, uid) in [(0xC001, Some(1001)), (0xC002, None), (0xC003, None)] {
            let connection = Connection {
                client: SocketAddr::from((local, port)),
                server: Some(SocketAddr::from((local, 0xA780))),
            };
            assert_eq!(owner::client_uid(table, connection), uid, "{port:x}");
        }
    }
}

#[tokio::test]
async fn test_api_contract() {
    let env = test_http().await;
    let router = &env.router;
    let peer = DeviceKey::generate().expect("device key");
    let peer_id = peer.id();
    let peer_text = crate::util::paths::device_id_text(peer_id);
    let paired = send(
        router,
        json_request(
            Method2::Post,
            "/api/devices",
            &json!({"id": peer_text, "name": "Laptop"}),
            token_header(),
        ),
    )
    .await;
    assert_eq!(paired.status(), StatusCode::OK);
    assert!(env.state.trust.is_trusted(&peer_id));
    let other = DeviceKey::generate().expect("device key");
    let other_id = other.id();
    let other_text = crate::util::paths::device_id_text(other_id);
    env.state
        .trust
        .pairing()
        .note(other_id, "Inbound", env.clock.now_ms())
        .await;
    let accept = send(
        router,
        request_with(
            Method2::Post,
            &format!("/api/devices/{other_text}/accept"),
            "localhost:1",
            Body::empty(),
            token_header(),
        ),
    )
    .await;
    assert_eq!(accept.status(), StatusCode::OK);
    assert!(env.state.trust.is_trusted(&other_id));
    let revoke = send(
        router,
        request_with(
            Method2::Delete,
            &format!("/api/devices/{peer_text}"),
            "localhost:1",
            Body::empty(),
            token_header(),
        ),
    )
    .await;
    assert_eq!(revoke.status(), StatusCode::OK);
    assert!(!env.state.trust.is_trusted(&peer_id));
    assert!(env.state.trust.is_revoked(&peer_id));
    let created = send(
        router,
        json_request(
            Method2::Post,
            "/api/folders",
            &json!({"name": "docs"}),
            token_header(),
        ),
    )
    .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let folder_id = {
        let value = body_json(created).await;
        u128::from_str_radix(value["id"].as_str().expect("folder id"), 16).expect("folder id hex")
    };
    assert!(
        env.state
            .store
            .folder_row(folder_id)
            .await
            .expect("folder row")
            .is_some()
    );
    let outside = env._dir.path().join("work");
    for dir in [
        "project/src",
        "copy/.synche",
        "other",
        "repo/.git/hooks",
        "repo/ignored",
        "bare.git/objects",
        "bare.git/refs",
    ] {
        std::fs::create_dir_all(outside.join(dir)).expect("outside dir");
    }
    std::fs::write(outside.join("project/keep.txt"), "mine").expect("existing file");
    std::fs::write(outside.join("repo/.gitignore"), "ignored/\n").expect("gitignore");
    std::fs::write(outside.join("bare.git/HEAD"), "ref: refs/heads/main\n").expect("bare HEAD");
    let home = env._dir.path().join("home");
    std::fs::copy(
        home.join("docs/.synche/folder.toml"),
        outside.join("copy/.synche/folder.toml"),
    )
    .expect("copied marker");
    let unsigned = request_with(
        Method2::Post,
        "/api/folders",
        "localhost:1",
        json_body(&json!({"path": outside.join("other")})),
        vec![("origin", "http://localhost:1".to_string())],
    );
    assert_eq!(
        send(router, unsigned).await.status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        send(
            router,
            request_with(
                Method2::Post,
                "/api/directories",
                "localhost:1",
                json_body(&json!({"path": "/"})),
                vec![("origin", "http://localhost:1".to_string())],
            )
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );
    for (path, expected) in [
        (outside.join("project"), StatusCode::CREATED),
        (outside.join("project"), StatusCode::BAD_REQUEST),
        (outside.join("project/src"), StatusCode::BAD_REQUEST),
        (outside.clone(), StatusCode::BAD_REQUEST),
        (outside.join("copy"), StatusCode::BAD_REQUEST),
        (outside.join("missing"), StatusCode::BAD_REQUEST),
        (outside.join("repo/.git"), StatusCode::BAD_REQUEST),
        (outside.join("repo/.git/hooks"), StatusCode::BAD_REQUEST),
        (outside.join("repo/ignored"), StatusCode::BAD_REQUEST),
        (outside.join("bare.git"), StatusCode::BAD_REQUEST),
        (home.join("docs/sub"), StatusCode::BAD_REQUEST),
        (home.clone(), StatusCode::BAD_REQUEST),
        (env._dir.path().join("data"), StatusCode::BAD_REQUEST),
        ("work/other".into(), StatusCode::BAD_REQUEST),
    ] {
        let body = json!({ "path": path });
        let answer = send(
            router,
            json_request(Method2::Post, "/api/folders", &body, token_header()),
        )
        .await;
        assert_eq!(answer.status(), expected, "{}", path.display());
    }
    assert_eq!(
        std::fs::read_to_string(outside.join("project/keep.txt")).expect("kept file"),
        "mine"
    );
    let share = send(
        router,
        json_request(
            Method2::Post,
            &format!("/api/folders/{folder_id:x}/share"),
            &json!({"device": other_text}),
            token_header(),
        ),
    )
    .await;
    assert_eq!(share.status(), StatusCode::NO_CONTENT);
    assert!(
        env.state
            .store
            .shares_for(folder_id)
            .await
            .expect("shares")
            .contains(&other_id)
    );
    let unshare = send(
        router,
        json_request(
            Method2::Post,
            &format!("/api/folders/{folder_id:x}/unshare"),
            &json!({"device": other_text}),
            token_header(),
        ),
    )
    .await;
    assert_eq!(unshare.status(), StatusCode::NO_CONTENT);
    let shares_left = env
        .state
        .store
        .shares_for(folder_id)
        .await
        .expect("shares after unshare");
    assert!(!shares_left.contains(&other_id));
    let ctx = env.state.registry.get(folder_id).expect("docs ctx");
    assert!(!ctx.shared(&other_id));
    let offerer = DeviceKey::generate().expect("device key");
    let offerer_id = offerer.id();
    let offered_id = 0x9u128 << 124 | 0x2u128;
    env.state.offers.record(crate::folder::serve::Offer {
        folder_id: offered_id,
        name_hint: "shared docs".to_string(),
        from: offerer_id,
        at_ms: env.clock.now_ms(),
    });
    let accept = send(
        router,
        json_request(
            Method2::Post,
            &format!("/api/folders/{offered_id:x}/accept"),
            &json!({"path": outside.join("other/from-peer")}),
            token_header(),
        ),
    )
    .await;
    assert_eq!(accept.status(), StatusCode::NO_CONTENT);
    assert!(
        env.state
            .store
            .shares_for(offered_id)
            .await
            .expect("accept shares")
            .contains(&offerer_id)
    );
    let offered_ctx = env.state.registry.get(offered_id).expect("accepted ctx");
    assert!(offered_ctx.shared(&offerer_id));
    assert!(offered_ctx.root.ends_with("work/other/from-peer"));
    assert!(env.state.offers.list().is_empty());
    let listed = body_json(send(router, get("/api/folders", "localhost:1")).await).await;
    assert!(
        listed["folders"]
            .as_array()
            .expect("folders")
            .iter()
            .any(|folder| folder["id"] == json!(format!("{folder_id:x}")))
    );
    let resolve_missing = send(
        router,
        json_request(
            Method2::Post,
            "/api/conflicts/resolve",
            &json!({
                "folder_id": format!("{folder_id:x}"),
                "copy_path": "notes_CONFLICT_1_aabbccdd.txt",
                "action": "keep-mine"
            }),
            token_header(),
        ),
    )
    .await;
    assert_eq!(resolve_missing.status(), StatusCode::NOT_FOUND);
    let docs_root = env._dir.path().join("home/docs");
    let copy = RelativePath::try_new("notes.txt")
        .expect("origin path")
        .conflict_file_name(env.clock.now_ms(), &env.state.device, &[9u8; 32], None)
        .expect("conflict name");
    std::fs::write(docs_root.join(copy.as_str()), b"conflicting bytes\n").expect("copy write");
    let hashed =
        crate::util::hash::compute_hash_blocking(&docs_root.join(copy.as_str())).expect("hash");
    let sig = hashed.sig.expect("file signature");
    env.state
        .store
        .put_file(
            folder_id,
            &crate::model::FileInfo {
                path: copy.clone(),
                kind: crate::model::Kind::File,
                size: sig.size,
                mtime_ns: sig.mtime_ns,
                executable: false,
                hash: Some(hashed.hash),
                symlink_target: None,
                deleted: false,
                version: crate::model::Version::from_pairs(Vec::new()),
                modified_by: env.state.device,
                seq: 0,
            },
            Some(sig),
            env.clock.now_ms(),
        )
        .await
        .expect("copy row");
    let resolve = send(
        router,
        json_request(
            Method2::Post,
            "/api/conflicts/resolve",
            &json!({
                "folder_id": format!("{folder_id:x}"),
                "copy_path": copy.as_str(),
                "action": "keep-mine"
            }),
            token_header(),
        ),
    )
    .await;
    assert_eq!(resolve.status(), StatusCode::NO_CONTENT);
    let mut resolved = false;
    for _ in 0..50 {
        let row = env
            .state
            .store
            .get_file(folder_id, &copy)
            .await
            .expect("copy lookup");
        if row.is_none_or(|row| row.file.deleted) {
            resolved = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(resolved, "the actor resolved the conflict");
    assert!(!docs_root.join(copy.as_str()).exists());

    let new_home = env._dir.path().join("home2");
    std::fs::create_dir_all(&new_home).expect("new home");
    let settings = send(
        router,
        json_request(
            Method2::Put,
            "/api/settings",
            &json!({"home_path": new_home.display().to_string(), "relays": "off", "lan_discovery": false}),
            token_header(),
        ),
    )
    .await;
    assert_eq!(settings.status(), StatusCode::OK);
    let saved =
        std::fs::read_to_string(env._dir.path().join("config/config.toml")).expect("config read");
    assert!(saved.contains(&new_home.display().to_string()));
    assert!(saved.contains("mdns = false"));
    assert_eq!(
        env.state
            .store
            .all_folders()
            .await
            .expect("folders after reload")
            .len(),
        3
    );
    let noop = send(
        router,
        json_request(
            Method2::Put,
            "/api/settings",
            &json!({"lan_discovery": true}),
            token_header(),
        ),
    )
    .await;
    assert_eq!(noop.status(), StatusCode::OK);
    let kept =
        std::fs::read_to_string(env._dir.path().join("config/config.toml")).expect("config read");
    assert!(kept.contains(&new_home.display().to_string()));
    let config_dir = env._dir.path().join("config");
    for (body, loaded) in [
        (&json!({"tailscale_auto_approve": true}), true),
        (&json!({"tailscale_auto_approve": false}), false),
        (&json!({"relays": "n0"}), true),
        (&json!({"relays": "off"}), false),
        (&json!({"lan_discovery": false}), false),
        (&json!({"lan_discovery": true}), true),
    ] {
        let toggle = send(
            router,
            json_request(Method2::Put, "/api/settings", body, token_header()),
        )
        .await;
        assert_eq!(toggle.status(), StatusCode::OK, "toggle {body} persists");
        let doc = config::load(&config_dir).await.expect("config reload");
        let file = std::fs::read_to_string(config_dir.join("config.toml")).expect("file read");
        let setting = body
            .as_object()
            .expect("object")
            .iter()
            .next()
            .expect("one key");
        let changed = match setting.0.as_str() {
            "tailscale_auto_approve" => {
                doc.doc.config().tailscale_auto_approve == loaded
                    && file.contains("auto_approve_same_user") == loaded
            }
            "relays" => {
                let on = file.contains("relays = ");
                doc.doc.config().relays.as_text() == body["relays"].as_str().expect("relays value")
                    && on == loaded
            }
            _ => {
                let on = file.contains("mdns = ");
                doc.doc.config().lan_discovery == loaded && on != loaded
            }
        };
        assert!(changed, "toggle {body} reached the file: {file}");
    }
    assert_eq!(
        env.state
            .store
            .all_folders()
            .await
            .expect("folders after no-op")
            .len(),
        3
    );
    let page = send(router, get("/", "localhost:1")).await;
    assert_eq!(page.status(), StatusCode::OK, "the shell renders");
    let deleted = send(
        router,
        request_with(
            Method2::Delete,
            &format!("/api/folders/{folder_id:x}"),
            "localhost:1",
            Body::empty(),
            token_header(),
        ),
    )
    .await;
    assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
    assert!(
        env.state
            .store
            .folder_row(folder_id)
            .await
            .expect("purged row")
            .is_none()
    );
    let rows: Vec<(SseEvent, &str, &[&str])> = vec![
        (
            SseEvent::DeviceConnected {
                device: "abc".to_string(),
                path: "lan".to_string(),
            },
            "DeviceConnected",
            &["device", "path"],
        ),
        (
            SseEvent::DeviceDiscovered {
                device: "abc".to_string(),
                name: None,
            },
            "DeviceDiscovered",
            &["device", "name"],
        ),
        (SseEvent::DevicesChanged {}, "DevicesChanged", &[]),
        (
            SseEvent::PairingRequested {
                device: "abc".to_string(),
                name: "n".to_string(),
                short: "s".to_string(),
            },
            "PairingRequested",
            &["device", "name", "short"],
        ),
        (
            SseEvent::FolderOffered {
                folder: "1".to_string(),
                name: "docs".to_string(),
                from: "abc".to_string(),
            },
            "FolderOffered",
            &["folder", "name", "from"],
        ),
        (
            SseEvent::FolderStateChanged {
                folder: "1".to_string(),
                state: "active".to_string(),
                items: 1,
                needs: 0,
                errors: 0,
                reason: None,
                warning: None,
            },
            "FolderStateChanged",
            &["folder", "state", "items", "needs", "errors"],
        ),
        (
            SseEvent::ItemFailed {
                folder: "1".to_string(),
                path: "a".to_string(),
                error: "e".to_string(),
            },
            "ItemFailed",
            &["folder", "path", "error"],
        ),
        (
            SseEvent::ConflictDetected {
                folder: "1".to_string(),
                copy_path: "c".to_string(),
                origin_path: "o".to_string(),
            },
            "ConflictDetected",
            &["folder", "copy_path", "origin_path"],
        ),
        (
            SseEvent::SettingsChanged { keys: vec![] },
            "SettingsChanged",
            &["keys"],
        ),
        (
            SseEvent::DeviceDisconnected {
                device: "abc".to_string(),
            },
            "DeviceDisconnected",
            &["device"],
        ),
        (
            SseEvent::DeviceError {
                device: "abc".to_string(),
                error: "e".to_string(),
            },
            "DeviceError",
            &["device", "error"],
        ),
        (
            SseEvent::PairingResolved {
                device: "abc".to_string(),
            },
            "PairingResolved",
            &["device"],
        ),
        (
            SseEvent::FolderActivity {
                folder: "1".to_string(),
                pulls: 1,
                paths: vec!["a".to_string()],
                pending: 1,
            },
            "FolderActivity",
            &["folder", "pulls", "paths", "pending"],
        ),
        (
            SseEvent::ConflictResolved {
                folder: "1".to_string(),
                copy_path: "c".to_string(),
                origin_path: "o".to_string(),
            },
            "ConflictResolved",
            &["folder", "copy_path", "origin_path"],
        ),
    ];
    for (event, name, fields) in rows {
        let parsed: Value = serde_json::from_str(&event.json()).expect("event json");
        assert_eq!(event.name(), name, "event name");
        assert_eq!(parsed["event"], json!(name), "event tag");
        for field in fields {
            assert!(
                parsed["data"].get(*field).is_some(),
                "{name} carries {field}"
            );
        }
    }
}
