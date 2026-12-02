use crate::model::DeviceId;
use crate::util::paths::device_id_from_text;
use std::io;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use thiserror::Error;
use tokio::fs;
use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, value};

const CONFIG_FILE: &str = "config.toml";
const LEGACY_BAK_SUFFIX: &str = ".0.0.x.bak";

const KNOWN_TOP_LEVEL: [&str; 6] = [
    "home_path",
    "ports",
    "http",
    "device",
    "revoked",
    "tailscale",
];
const KNOWN_PORTS: [&str; 2] = ["sync", "http"];
const LEGACY_PORTS: [&str; 2] = ["presence", "transport"];
const KNOWN_HTTP: [&str; 1] = ["bind"];
const KNOWN_TAILSCALE: [&str; 1] = ["auto_approve_same_user"];

#[derive(Error, Debug)]
pub enum ConfigError {
    #[error("config is not valid TOML: {0}")]
    Parse(String),
    #[error("invalid config value for {key}: {why}")]
    InvalidValue { key: &'static str, why: String },
    #[error(transparent)]
    Io(#[from] io::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntroducedBy {
    Pairing,
    TailscaleAuto,
    Config,
}

impl IntroducedBy {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pairing => "pairing",
            Self::TailscaleAuto => "tailscale-auto",
            Self::Config => "config",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "pairing" => Some(Self::Pairing),
            "tailscale-auto" => Some(Self::TailscaleAuto),
            "config" => Some(Self::Config),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TrustedDevice {
    pub id: DeviceId,
    pub name: String,
    pub addresses: Vec<String>,
    pub introduced_by: IntroducedBy,
}

#[derive(Debug, Clone)]
pub struct RevokedDevice {
    pub id: DeviceId,
    pub revoked_at: String,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub home_path: PathBuf,
    pub sync_port: Option<u16>,
    pub http_port: Option<u16>,
    pub http_bind: Option<IpAddr>,
    pub devices: Vec<TrustedDevice>,
    pub revoked: Vec<RevokedDevice>,
    pub tailscale_auto_approve: bool,
}

#[derive(Debug)]
pub struct LoadResult {
    pub doc: ConfigDoc,
    pub legacy_folders: Vec<String>,
    pub warnings: Vec<String>,
}

#[derive(Debug)]
pub struct ConfigDoc {
    doc: DocumentMut,
    config: Config,
}

impl ConfigDoc {
    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn set_home_path(&mut self, path: &Path) {
        self.config.home_path = path.to_path_buf();
        self.doc["home_path"] = value(path.display().to_string());
    }

    pub fn set_sync_port(&mut self, port: Option<u16>) {
        self.config.sync_port = port;
        set_opt_u16(&mut self.doc, "sync", port);
    }

    pub fn set_http_bind(&mut self, bind: Option<IpAddr>) {
        self.config.http_bind = bind;
        match bind {
            Some(bind) => {
                self.doc["http"]["bind"] = value(bind.to_string());
            }
            None => {
                if let Some(http) = self.doc["http"].as_table_mut() {
                    http.remove("bind");
                }
            }
        }
    }

    pub async fn save(&self, config_dir: &Path) -> Result<(), ConfigError> {
        let path = config_dir.join(CONFIG_FILE);
        fs::write(&path, self.doc.to_string()).await?;
        Ok(())
    }
}

fn set_opt_u16(doc: &mut DocumentMut, key: &'static str, port: Option<u16>) {
    match port {
        Some(port) => {
            doc["ports"][key] = value(i64::from(port));
        }
        None => {
            if let Some(ports) = doc["ports"].as_table_mut() {
                ports.remove(key);
            }
        }
    }
}

pub async fn load(config_dir: &Path) -> Result<LoadResult, ConfigError> {
    let path = config_dir.join(CONFIG_FILE);
    if !path.exists() {
        let doc = default_document()?;
        let config = config_from_doc(&doc)?;
        let out = ConfigDoc { doc, config };
        out.save(config_dir).await?;
        return Ok(LoadResult {
            doc: out,
            legacy_folders: Vec::new(),
            warnings: Vec::new(),
        });
    }

    let text = fs::read_to_string(&path).await?;
    let mut doc: DocumentMut = text
        .parse::<DocumentMut>()
        .map_err(|e| ConfigError::Parse(e.to_string()))?;

    let mut warnings = Vec::new();
    let legacy_folders = upgrade_legacy(&mut doc, &path, &mut warnings).await?;
    warn_unknown_keys(&doc, &mut warnings);

    let config = config_from_doc(&doc)?;
    Ok(LoadResult {
        doc: ConfigDoc { doc, config },
        legacy_folders,
        warnings,
    })
}

async fn upgrade_legacy(
    doc: &mut DocumentMut,
    path: &Path,
    warnings: &mut Vec<String>,
) -> Result<Vec<String>, ConfigError> {
    let mut names = Vec::new();
    if let Some(item) = doc.get("directory") {
        if let Some(list) = item.as_array_of_tables() {
            for entry in list.iter() {
                if let Some(name) = entry.get("name").and_then(Item::as_str) {
                    names.push(name.to_string());
                }
            }
        }
        let bak = PathBuf::from(format!("{}{LEGACY_BAK_SUFFIX}", path.display()));
        fs::copy(path, &bak).await?;
        warnings.push(format!(
            "0.0.x folder list dropped; the original file was copied to {}",
            bak.display()
        ));
        doc.remove("directory");
    }

    if let Some(ports) = doc["ports"].as_table_mut() {
        for key in LEGACY_PORTS {
            if ports.contains_key(key) {
                ports.remove(key);
                warnings.push(format!(
                    "0.0.x [ports] {key} dropped; the v1 sync port is UDP and is not mapped from it"
                ));
            }
        }
    }
    Ok(names)
}

fn warn_unknown_keys(doc: &DocumentMut, warnings: &mut Vec<String>) {
    for (key, _) in doc.as_table().iter() {
        if !KNOWN_TOP_LEVEL.contains(&key) {
            warnings.push(format!("unknown config key {key:?} kept"));
        }
    }
    for (table, known) in [
        ("ports", &KNOWN_PORTS[..]),
        ("http", &KNOWN_HTTP[..]),
        ("tailscale", &KNOWN_TAILSCALE[..]),
    ] {
        let Some(item) = doc.get(table).and_then(Item::as_table) else {
            continue;
        };
        for (key, _) in item.iter() {
            if !known.contains(&key) && !LEGACY_PORTS.contains(&key) {
                warnings.push(format!("unknown config key [{table}] {key:?} kept"));
            }
        }
    }
}

fn config_from_doc(doc: &DocumentMut) -> Result<Config, ConfigError> {
    let home_path = doc
        .get("home_path")
        .and_then(Item::as_str)
        .ok_or_else(|| invalid("home_path", "missing"))?;
    if home_path.is_empty() {
        return Err(invalid("home_path", "empty"));
    }

    let sync_port = opt_port(doc, "sync")?;
    let http_port = opt_port(doc, "http")?;
    let http_bind = match doc
        .get("http")
        .and_then(Item::as_table)
        .and_then(|t| t.get("bind"))
        .and_then(Item::as_str)
    {
        None => None,
        Some(text) => Some(
            text.parse::<IpAddr>()
                .map_err(|_| invalid("http.bind", "not an IP address"))?,
        ),
    };

    let devices = device_list(doc)?;
    let revoked = match doc.get("revoked").and_then(Item::as_array_of_tables) {
        None => Vec::new(),
        Some(list) => revoked_entries(list)?,
    };

    let tailscale_auto_approve = doc
        .get("tailscale")
        .and_then(Item::as_table)
        .and_then(|t| t.get("auto_approve_same_user"))
        .and_then(Item::as_bool)
        .unwrap_or(false);

    Ok(Config {
        home_path: PathBuf::from(home_path),
        sync_port,
        http_port,
        http_bind,
        devices,
        revoked,
        tailscale_auto_approve,
    })
}

fn device_list(doc: &DocumentMut) -> Result<Vec<TrustedDevice>, ConfigError> {
    let Some(list) = doc.get("device").and_then(Item::as_array_of_tables) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for entry in list.iter() {
        let id = parse_device_id(entry, "device")?;
        let name = entry
            .get("name")
            .and_then(Item::as_str)
            .ok_or_else(|| invalid("device", "entry is missing name"))?
            .to_string();
        let addresses = entry
            .get("addresses")
            .and_then(Item::as_array)
            .map(|array| {
                array
                    .iter()
                    .map(|v| v.as_str().unwrap_or_default().to_string())
                    .collect()
            })
            .unwrap_or_default();
        let introduced_by = match entry.get("introduced_by").and_then(Item::as_str) {
            None => IntroducedBy::Pairing,
            Some(text) => IntroducedBy::parse(text)
                .ok_or_else(|| invalid("device", "unknown introduced_by value"))?,
        };
        out.push(TrustedDevice {
            id,
            name,
            addresses,
            introduced_by,
        });
    }
    Ok(out)
}

fn revoked_entries(list: &ArrayOfTables) -> Result<Vec<RevokedDevice>, ConfigError> {
    let mut out = Vec::new();
    for entry in list.iter() {
        let id = parse_device_id(entry, "revoked")?;
        let revoked_at = entry
            .get("revoked_at")
            .and_then(Item::as_str)
            .unwrap_or_default()
            .to_string();
        out.push(RevokedDevice { id, revoked_at });
    }
    Ok(out)
}

fn parse_device_id(entry: &Table, key: &'static str) -> Result<DeviceId, ConfigError> {
    let text = entry
        .get("id")
        .and_then(Item::as_str)
        .ok_or_else(|| invalid(key, "entry is missing id"))?;
    let bytes =
        device_id_from_text(text).ok_or_else(|| invalid(key, "id is not a valid device key"))?;
    Ok(DeviceId::from_bytes(bytes))
}

fn opt_port(doc: &DocumentMut, key: &'static str) -> Result<Option<u16>, ConfigError> {
    let Some(raw) = doc
        .get("ports")
        .and_then(Item::as_table)
        .and_then(|t| t.get(key))
        .and_then(Item::as_integer)
    else {
        return Ok(None);
    };
    u16::try_from(raw)
        .map(Some)
        .map_err(|_| invalid(key, "port out of range"))
}

fn invalid(key: &'static str, why: &str) -> ConfigError {
    ConfigError::InvalidValue {
        key,
        why: why.to_string(),
    }
}

fn default_document() -> Result<DocumentMut, ConfigError> {
    let home = dirs::home_dir()
        .map(|home| home.join("Synche"))
        .ok_or_else(|| invalid("home_path", "could not determine home directory"))?;
    let mut doc = DocumentMut::new();
    doc["home_path"] = value(home.display().to_string());
    Ok(doc)
}

#[cfg(test)]
mod tests;
