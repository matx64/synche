use clap::{Parser, Subcommand};
use std::io::IsTerminal;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;
use synche::config;
use synche::http::DEFAULT_HTTP_PORT;
use synche::http::sign_in::{browser_addr, open_in_browser, page, page_dir, write_page};
use synche::identity::{API_TOKEN_FILE, DEVICE_KEY_FILE};
use synche::util::dirs::SyncheDirs;
use synche::util::paths::real_path;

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
    #[command(about = "Sync a folder where it is, and offer it to your other devices")]
    Share {
        #[arg(default_value = ".", value_name = "PATH")]
        path: PathBuf,
        #[arg(
            long = "with",
            value_name = "DEVICE",
            help = "Name or id of a paired device; repeat for more. With one paired device it is picked for you"
        )]
        devices: Vec<String>,
    },
    #[command(about = "Replace this device's identity key (run while Synche is stopped)")]
    ResetIdentity,
    #[command(about = "Install the latest release and restart Synche")]
    Update,
    #[command(about = "Stop Synche and remove it; settings, data and folders stay")]
    Uninstall,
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

pub async fn run_share(args: &Cli, path: &Path, devices: &[String]) -> Result<(), String> {
    let api = Api::connect(args).await?;
    let root = real_path(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let text = root
        .to_str()
        .ok_or_else(|| format!("{} is not valid Unicode", root.display()))?;
    let known = api.get("/api/devices").await?;
    let chosen = pick_devices(
        known["devices"].as_array().map_or(&[], Vec::as_slice),
        devices,
    )?;
    let listed = api.get("/api/folders").await?;
    let existing = listed["folders"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|folder| folder["root"] == text)
        .and_then(|folder| folder["id"].as_str().map(str::to_string));
    let id = match existing {
        Some(id) => id,
        None => {
            let made = api
                .post("/api/folders", &serde_json::json!({ "path": text }))
                .await?;
            println!("Syncing {text}");
            made["id"]
                .as_str()
                .ok_or("the API did not return a folder id")?
                .to_string()
        }
    };
    for (device, name) in &chosen {
        api.post(
            &format!("/api/folders/{id}/share"),
            &serde_json::json!({ "device": device }),
        )
        .await?;
        println!("Shared with {name}. If it is not syncing there yet, accept it under Folders.");
    }
    if chosen.is_empty() {
        println!("No device is paired yet. Run `synche open` to pair one, then share the folder.");
    }
    Ok(())
}

fn pick_devices(
    known: &[serde_json::Value],
    wanted: &[String],
) -> Result<Vec<(String, String)>, String> {
    let known: Vec<(String, String)> = known
        .iter()
        .filter_map(|row| Some((row["id"].as_str()?.into(), row["name"].as_str()?.into())))
        .collect();
    let names = || {
        let names: Vec<&str> = known.iter().map(|(_, name)| name.as_str()).collect();
        names.join(", ")
    };
    if wanted.is_empty() {
        return match known.len() {
            0 | 1 => Ok(known),
            _ => Err(format!("pick devices with --with NAME: {}", names())),
        };
    }
    wanted
        .iter()
        .map(|text| {
            let mut found = known.iter().filter(|(id, name)| id == text || name == text);
            match (found.next(), found.next()) {
                (Some(device), None) => Ok(device.clone()),
                (Some(_), Some(_)) => Err(format!("two devices are named {text}; give the id")),
                _ => Err(format!("{text} is not paired. Paired: {}", names())),
            }
        })
        .collect()
}

struct Api {
    addr: SocketAddr,
    token: String,
}

impl Api {
    async fn connect(args: &Cli) -> Result<Self, String> {
        let dirs = resolve_dirs(args)?;
        Ok(Self {
            addr: resolve_http_addr(args, &dirs).await?,
            token: read_token(&dirs).await?,
        })
    }

    async fn get(&self, path: &str) -> Result<serde_json::Value, String> {
        self.call(hyper::Method::GET, path, "").await
    }

    async fn post(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        self.call(hyper::Method::POST, path, &body.to_string())
            .await
    }

    async fn call(
        &self,
        method: hyper::Method,
        path: &str,
        body: &str,
    ) -> Result<serde_json::Value, String> {
        let text = http_call(method, self.addr, path, &self.token, body).await?;
        if text.is_empty() {
            return Ok(serde_json::Value::Null);
        }
        serde_json::from_str(&text).map_err(|_| "the API answered with invalid JSON".to_string())
    }
}

async fn read_token(dirs: &SyncheDirs) -> Result<String, String> {
    let token = tokio::fs::read(dirs.data_dir().join(API_TOKEN_FILE))
        .await
        .map_err(|_| "Synche has not run yet; start it once to create the API token".to_string())?;
    Ok(token.iter().map(|byte| format!("{byte:02x}")).collect())
}

pub async fn run_open(args: &Cli, paste: bool) -> Result<(), String> {
    let dirs = resolve_dirs(args)?;
    let addr = resolve_http_addr(args, &dirs).await?;
    let token_hex = read_token(&dirs).await?;
    let ticket = issue_ticket(addr, &token_hex).await?;
    if paste {
        if !std::io::stdout().is_terminal() {
            return Err("--paste only works in a terminal".to_string());
        }
        println!("Sign-in URL: http://{addr}/auth");
        println!("Ticket: {ticket}");
        return Ok(());
    }
    let file = write_page(&page_dir(dirs.data_dir()), &page(addr, &ticket))?;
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

async fn resolve_http_addr(args: &Cli, dirs: &SyncheDirs) -> Result<SocketAddr, String> {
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
    Ok(browser_addr(SocketAddr::new(ip, port)))
}

async fn issue_ticket(addr: SocketAddr, token_hex: &str) -> Result<String, String> {
    let body = http_call(hyper::Method::POST, addr, "/api/ticket", token_hex, "").await?;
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
        if let Ok(body) = http_call(
            hyper::Method::POST,
            addr,
            "/api/ticket/status",
            token_hex,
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

async fn http_call(
    method: hyper::Method,
    addr: SocketAddr,
    path: &str,
    token: &str,
    body: &str,
) -> Result<String, String> {
    use http_body_util::BodyExt;
    use hyper::body::Bytes;
    use hyper::{Request, header};
    use hyper_util::rt::TokioIo;
    let stream = tokio::time::timeout(REQUEST_TIMEOUT, tokio::net::TcpStream::connect(addr))
        .await
        .map_err(|_| "could not reach the API in time".to_string())?
        .map_err(|e| format!("could not reach Synche on {addr}; is it running? ({e})"))?;
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|e| format!("could not talk to {addr}: {e}"))?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let request = Request::builder()
        .method(method)
        .uri(format!("http://{addr}{path}"))
        .header(header::HOST, format!("{addr}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-synche-token", token)
        .body(http_body_util::Full::new(Bytes::from(body.to_string())))
        .map_err(|e| e.to_string())?;
    let response = tokio::time::timeout(REQUEST_TIMEOUT, sender.send_request(request))
        .await
        .map_err(|_| "the API did not answer in time".to_string())?
        .map_err(|e| format!("the request failed: {e}"))?;
    let status = response.status();
    let bytes = tokio::time::timeout(REQUEST_TIMEOUT, response.into_body().collect())
        .await
        .map_err(|_| "the API did not answer in time".to_string())?
        .map_err(|e| e.to_string())?
        .to_bytes();
    if !status.is_success() {
        let message = serde_json::from_slice::<serde_json::Value>(&bytes)
            .ok()
            .and_then(|value| value["message"].as_str().map(str::to_string));
        return Err(
            message.unwrap_or_else(|| format!("the API answered with HTTP {}", status.as_u16()))
        );
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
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
