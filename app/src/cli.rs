use clap::{Parser, Subcommand};
use std::io::{IsTerminal, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;
use synche::config;
use synche::http::DEFAULT_HTTP_PORT;
use synche::identity::{API_TOKEN_FILE, DEVICE_KEY_FILE};
use synche::util::dirs::SyncheDirs;

#[derive(Parser)]
#[command(
    name = "synche",
    version,
    about = "Peer-to-peer sync for your folders and git repos"
)]
pub struct Cli {
    #[arg(
        long,
        value_name = "DIR",
        help = "Keep all state (config, data, logs) under DIR"
    )]
    pub config_dir: Option<PathBuf>,
    #[arg(long, value_name = "PORT", help = "Port for the web GUI and API")]
    pub http_port: Option<u16>,
    #[arg(long, value_name = "PORT", help = "UDP port for the sync transport")]
    pub sync_port: Option<u16>,
    #[arg(
        long,
        value_name = "IP",
        help = "Address the web GUI binds (default 127.0.0.1)"
    )]
    pub http_bind: Option<IpAddr>,
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand)]
pub enum Command {
    #[command(about = "Open the web GUI in your browser and sign in")]
    Open {
        #[arg(
            long,
            help = "Print a sign-in URL and ticket instead of opening a browser"
        )]
        paste: bool,
    },
    #[command(about = "Replace this device's identity key (run while Synche is stopped)")]
    ResetIdentity,
}

impl Cli {
    pub fn ports(&self) -> synche::supervisor::CliPorts {
        synche::supervisor::CliPorts {
            http_port: self.http_port,
            sync_port: self.sync_port,
            http_bind: self.http_bind,
        }
    }
}

pub async fn run_open(args: &Cli, paste: bool) -> Result<(), String> {
    let dirs = resolve_dirs(args)?;
    let resolved = resolve_http_addr(args, &dirs).await?;
    let addr = SocketAddr::new(resolved.ip, resolved.port);
    let token_path = dirs.data_dir().join(API_TOKEN_FILE);
    let token = tokio::fs::read(&token_path)
        .await
        .map_err(|_| "Synche has not run yet; start it once to create the API token".to_string())?;
    let token_hex: String = token.iter().map(|byte| format!("{byte:02x}")).collect();
    let ticket = issue_ticket(addr, &token_hex).await?;
    if paste {
        if !std::io::stdout().is_terminal() {
            return Err("--paste only works in a terminal".to_string());
        }
        println!("Sign-in URL: http://{addr}/auth");
        println!("Ticket: {ticket}");
        return Ok(());
    }
    let file = write_open_file(&dirs, addr, &ticket).await?;
    println!("Opening {}", file.display());
    match open_in_browser(&file) {
        Ok(()) => {
            println!("If the browser cannot show that file, run `synche open --paste` instead.");
        }
        Err(e) => println!(
            "Could not open a browser ({e}); run `synche open --paste` to sign in by ticket."
        ),
    }
    wait_redeemed(addr, &token_hex, &ticket).await;
    let _ = tokio::fs::remove_file(&file).await;
    Ok(())
}

async fn resolve_http_addr(args: &Cli, dirs: &SyncheDirs) -> Result<Resolved, String> {
    let load = config::load(dirs.config_dir())
        .await
        .map_err(|e| e.to_string())?;
    let port = args
        .http_port
        .or(load.doc.config().http_port)
        .unwrap_or(DEFAULT_HTTP_PORT);
    let ip = args
        .http_bind
        .or(load.doc.config().http_bind)
        .unwrap_or(std::net::IpAddr::from([127, 0, 0, 1]));
    let ip = if ip.is_unspecified() {
        std::net::IpAddr::from([127, 0, 0, 1])
    } else {
        ip
    };
    Ok(Resolved { ip, port })
}

struct Resolved {
    ip: IpAddr,
    port: u16,
}

async fn issue_ticket(addr: SocketAddr, token_hex: &str) -> Result<String, String> {
    let body = http_post(
        addr,
        "/api/ticket",
        Some(("x-synche-token", token_hex)),
        "application/json",
        "",
    )
    .await?;
    let value: serde_json::Value = serde_json::from_str(&body)
        .map_err(|_| "the API answered with invalid JSON".to_string())?;
    value
        .get("ticket")
        .and_then(|ticket| ticket.as_str())
        .map(str::to_string)
        .ok_or_else(|| "the API did not return a ticket".to_string())
}

async fn wait_redeemed(addr: SocketAddr, token_hex: &str, ticket: &str) {
    let payload = format!("{{\"ticket\":\"{ticket}\"}}");
    for _ in 0..TICKET_POLLS {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if let Ok(body) = http_post(
            addr,
            "/api/ticket/status",
            Some(("x-synche-token", token_hex)),
            "application/json",
            &payload,
        )
        .await
            && !body.contains("\"live\":true")
        {
            return;
        }
    }
}

const TICKET_POLLS: usize = 60;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);

async fn http_post(
    addr: SocketAddr,
    path: &str,
    extra_header: Option<(&str, &str)>,
    content_type: &str,
    body: &str,
) -> Result<String, String> {
    use http_body_util::BodyExt;
    use hyper::body::Bytes;
    use hyper::{Request, header};
    use hyper_util::rt::TokioIo;
    let stream = tokio::time::timeout(REQUEST_TIMEOUT, tokio::net::TcpStream::connect(addr))
        .await
        .map_err(|_| "could not reach the API in time".to_string())?
        .map_err(|e| format!("could not reach {addr}: {e}"))?;
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|e| format!("could not talk to {addr}: {e}"))?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let mut builder = Request::builder()
        .method(hyper::Method::POST)
        .uri(format!("http://{addr}{path}"))
        .header(header::HOST, format!("{addr}"))
        .header(header::CONTENT_TYPE, content_type);
    if let Some((name, value)) = extra_header {
        builder = builder.header(name, value);
    }
    let request = builder
        .body(http_body_util::Full::new(Bytes::from(body.to_string())))
        .map_err(|e| e.to_string())?;
    let response = tokio::time::timeout(REQUEST_TIMEOUT, sender.send_request(request))
        .await
        .map_err(|_| "the API did not answer in time".to_string())?
        .map_err(|e| format!("the request failed: {e}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "the API answered with HTTP {}",
            response.status().as_u16()
        ));
    }
    let bytes = tokio::time::timeout(REQUEST_TIMEOUT, response.into_body().collect())
        .await
        .map_err(|_| "the API did not answer in time".to_string())?
        .map_err(|e| e.to_string())?
        .to_bytes();
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

async fn write_open_file(
    dirs: &SyncheDirs,
    addr: SocketAddr,
    ticket: &str,
) -> Result<PathBuf, String> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .map(|root| root.join("synche"))
        .unwrap_or_else(|| dirs.data_dir().join("open"));
    std::fs::create_dir_all(&runtime).map_err(|e| e.to_string())?;
    set_dir_private(&runtime)?;
    let html = format!(
        r#"<!doctype html>
<html><head><meta charset="utf-8"><title>Synche</title></head>
<body><p>Signing in to Synche&hellip;</p>
<form method="POST" action="http://{addr}/auth" id="f"><input type="hidden" name="ticket" value="{ticket}"></form>
<script>document.getElementById('f').submit()</script>
</body></html>
"#
    );
    let path = runtime.join("open.html");
    write_private(&path, html.as_bytes())?;
    Ok(path)
}

fn set_dir_private(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| e.to_string())?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .map_err(|e| e.to_string())?
    };
    #[cfg(not(unix))]
    let mut file = std::fs::File::create(path).map_err(|e| e.to_string())?;
    file.write_all(bytes).map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())?;
    Ok(())
}

fn open_in_browser(path: &Path) -> Result<(), String> {
    let target = path.display().to_string();
    #[cfg(target_os = "windows")]
    {
        let mut command = std::process::Command::new("cmd");
        command.args(["/C", "start", "", &target]);
        command.spawn().map(|_| ()).map_err(|e| e.to_string())
    }
    #[cfg(not(target_os = "windows"))]
    {
        #[cfg(target_os = "linux")]
        let program = "xdg-open";
        #[cfg(target_os = "macos")]
        let program = "open";
        #[cfg(all(
            not(target_os = "linux"),
            not(target_os = "macos"),
            not(target_os = "windows")
        ))]
        let program = "explorer";
        std::process::Command::new(program)
            .arg(&target)
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

pub async fn run_reset_identity(args: &Cli) -> Result<(), String> {
    let dirs = resolve_dirs(args)?;
    let key_path = dirs.data_dir().join(DEVICE_KEY_FILE);
    if !key_path.exists() {
        return Err("no identity key exists yet; start Synche once first".to_string());
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default();
    let backup = dirs
        .data_dir()
        .join(format!("{DEVICE_KEY_FILE}.bak.{stamp}"));
    tokio::fs::rename(&key_path, &backup)
        .await
        .map_err(|e| e.to_string())?;
    println!("Identity key moved to {}", backup.display());
    println!("Start Synche to draw a fresh identity, then pair this device again.");
    Ok(())
}

fn resolve_dirs(args: &Cli) -> Result<SyncheDirs, String> {
    match &args.config_dir {
        Some(path) => SyncheDirs::rooted_at(path).map_err(|e| e.to_string()),
        None => SyncheDirs::from_os().map_err(|e| e.to_string()),
    }
}
