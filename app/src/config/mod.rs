use crate::model::DeviceId;
use crate::util::paths::device_id_from_text;
use std::io;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use thiserror::Error;
use tokio::fs;
use tokio::io::AsyncWriteExt;
use toml_edit::{DocumentMut, Item, Table, TableLike, Value, value};

fn section_mut<'a>(doc: &'a mut DocumentMut, name: &str) -> &'a mut dyn TableLike {
    let item = doc.entry(name).or_insert(Item::Table(Table::new()));
    if !item.is_table_like() {
        *item = Item::Table(Table::new());
    }
    item.as_table_like_mut()
        .expect("any non-table item was just replaced by a table")
}

const CONFIG_FILE: &str = "config.toml";
const LEGACY_BAK_SUFFIX: &str = ".0.0.x.bak";

const KNOWN_TOP_LEVEL: [&str; 9] = [
    "home_path",
    "tray",
    "ports",
    "http",
    "device",
    "revoked",
    "tailscale",
    "network",
    "folder",
];
const KNOWN_PORTS: [&str; 2] = ["sync", "http"];
const LEGACY_PORTS: [&str; 2] = ["presence", "transport"];
const KNOWN_HTTP: [&str; 1] = ["bind"];
const KNOWN_TAILSCALE: [&str; 1] = ["auto_approve_same_user"];
const KNOWN_NETWORK: [&str; 2] = ["relays", "mdns"];
const KNOWN_FOLDER: [&str; 1] = ["local_worktree"];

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

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum RelayChoice {
    #[default]
    Off,
    N0,
    Custom(iroh::RelayUrl),
}

impl RelayChoice {
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        match text {
            "off" => Ok(Self::Off),
            "n0" => Ok(Self::N0),
            other => other
                .parse::<iroh::RelayUrl>()
                .map(Self::Custom)
                .map_err(|_| invalid("network.relays", "expected \"off\", \"n0\" or a relay URL")),
        }
    }

    pub fn as_text(&self) -> String {
        match self {
            Self::Off => "off".to_string(),
            Self::N0 => "n0".to_string(),
            Self::Custom(url) => url.to_string(),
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
    pub tray: bool,
    pub sync_port: Option<u16>,
    pub http_port: Option<u16>,
    pub http_bind: Option<IpAddr>,
    pub devices: Vec<TrustedDevice>,
    pub revoked: Vec<RevokedDevice>,
    pub tailscale_auto_approve: bool,
    pub relays: RelayChoice,
    pub lan_discovery: bool,
    pub local_worktrees: Vec<LocalWorktree>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalWorktree {
    pub folder: u128,
    pub path: String,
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

    pub fn set_auto_approve(&mut self, on: bool) {
        self.config.tailscale_auto_approve = on;
        {
            let section = section_mut(&mut self.doc, "tailscale");
            if on {
                section.insert("auto_approve_same_user", value(on));
            } else {
                section.remove("auto_approve_same_user");
            }
            if !section.is_empty() {
                return;
            }
        }
        self.doc.remove("tailscale");
    }

    pub fn set_relays(&mut self, choice: RelayChoice) {
        self.config.relays = choice.clone();
        {
            let section = section_mut(&mut self.doc, "network");
            match choice {
                RelayChoice::Off => {
                    section.remove("relays");
                }
                other => {
                    section.insert("relays", value(other.as_text()));
                }
            }
            if !section.is_empty() {
                return;
            }
        }
        self.doc.remove("network");
    }

    pub fn set_lan_discovery(&mut self, on: bool) {
        self.config.lan_discovery = on;
        {
            let section = section_mut(&mut self.doc, "network");
            if on {
                section.remove("mdns");
            } else {
                section.insert("mdns", value(on));
            }
            if !section.is_empty() {
                return;
            }
        }
        self.doc.remove("network");
    }

    pub fn set_http_bind(&mut self, bind: Option<IpAddr>) {
        self.config.http_bind = bind;
        {
            let section = section_mut(&mut self.doc, "http");
            match bind {
                Some(bind) => {
                    section.insert("bind", value(bind.to_string()));
                }
                None => {
                    section.remove("bind");
                }
            }
            if !section.is_empty() {
                return;
            }
        }
        self.doc.remove("http");
    }

    pub fn set_local_worktree(&mut self, folder: u128, path: &str, on: bool) {
        let folder_text = format!("{folder:x}");
        {
            let section = section_mut(&mut self.doc, "folder");
            if !on {
                if let Some(list) = section
                    .get_mut("local_worktree")
                    .and_then(Item::as_array_of_tables_mut)
                {
                    let position = list.iter().position(|entry| {
                        entry.get("folder").and_then(Item::as_str) == Some(&folder_text)
                            && entry.get("path").and_then(Item::as_str) == Some(path)
                    });
                    if let Some(position) = position {
                        list.remove(position);
                    }
                }
            } else {
                let present = section
                    .get("local_worktree")
                    .and_then(Item::as_array_of_tables)
                    .is_some_and(|list| {
                        list.iter().any(|entry| {
                            entry.get("folder").and_then(Item::as_str) == Some(&folder_text)
                                && entry.get("path").and_then(Item::as_str) == Some(path)
                        })
                    });
                if !present {
                    let item = section
                        .entry("local_worktree")
                        .or_insert(Item::ArrayOfTables(toml_edit::ArrayOfTables::new()));
                    if !item.is_array_of_tables() {
                        *item = Item::ArrayOfTables(toml_edit::ArrayOfTables::new());
                    }
                    let list = item
                        .as_array_of_tables_mut()
                        .expect("a non-array local_worktree item was just replaced by an array");
                    let mut table = Table::new();
                    table.insert("folder", value(folder_text.clone()));
                    table.insert("path", value(path));
                    list.push(table);
                }
            }
            if !section.is_empty() {
                self.config.local_worktrees = local_worktree_list(&self.doc);
                return;
            }
        }
        self.doc.remove("folder");
        self.config.local_worktrees = Vec::new();
    }

    pub fn add_device(
        &mut self,
        id: DeviceId,
        name: &str,
        addresses: Vec<String>,
        introduced_by: IntroducedBy,
    ) {
        if self.config.devices.iter().any(|d| d.id == id) {
            return;
        }
        let mut stale = Vec::new();
        for (position, entry) in self.config.revoked.iter().enumerate() {
            if entry.id == id {
                stale.push(position);
            }
        }
        for position in stale.into_iter().rev() {
            self.config.revoked.remove(position);
        }
        if let Some(list) = self.doc["revoked"].as_array_of_tables_mut() {
            loop {
                let position = list.iter().position(|table| {
                    table
                        .get("id")
                        .and_then(Item::as_str)
                        .and_then(device_id_from_text)
                        .is_some_and(|bytes| bytes == *id.as_bytes())
                });
                match position {
                    Some(position) => {
                        list.remove(position);
                    }
                    None => break,
                }
            }
            if list.is_empty() {
                self.doc.remove("revoked");
            }
        }
        self.doc["device"].or_insert(Item::ArrayOfTables(toml_edit::ArrayOfTables::new()));
        let mut table = Table::new();
        table.insert("id", value(crate::util::paths::device_id_text(id)));
        table.insert("name", value(name));
        if !addresses.is_empty() {
            let mut array = toml_edit::Array::new();
            for address in &addresses {
                array.push(address.clone());
            }
            table.insert("addresses", value(array));
        }
        table.insert("introduced_by", value(introduced_by.as_str()));
        table.set_position(Some(self.config.devices.len() as isize));
        self.doc["device"]
            .as_array_of_tables_mut()
            .expect("load rejects a non-array device key and a missing one was just inserted")
            .push(table);
        self.config.devices.push(TrustedDevice {
            id,
            name: name.to_string(),
            addresses,
            introduced_by,
        });
    }

    pub fn revoke_device(&mut self, id: DeviceId, revoked_at: &str) -> bool {
        let Some(position) = self.config.devices.iter().position(|d| d.id == id) else {
            return false;
        };
        self.config.devices.remove(position);
        if let Some(list) = self.doc["device"].as_array_of_tables_mut() {
            let mut index = None;
            for (position, table) in list.iter().enumerate() {
                if table
                    .get("id")
                    .and_then(Item::as_str)
                    .and_then(device_id_from_text)
                    .is_some_and(|bytes| bytes == *id.as_bytes())
                {
                    index = Some(position);
                    break;
                }
            }
            if let Some(index) = index {
                list.remove(index);
            }
            if list.is_empty() {
                self.doc.remove("device");
            }
        }
        if self.config.revoked.iter().any(|entry| entry.id == id) {
            return true;
        }
        self.doc["revoked"].or_insert(Item::ArrayOfTables(toml_edit::ArrayOfTables::new()));
        let mut table = Table::new();
        table.insert("id", value(crate::util::paths::device_id_text(id)));
        table.insert("revoked_at", value(revoked_at));
        self.doc["revoked"]
            .as_array_of_tables_mut()
            .expect("load rejects a non-array revoked key and a missing one was just inserted")
            .push(table);
        self.config.revoked.push(RevokedDevice {
            id,
            revoked_at: revoked_at.to_string(),
        });
        true
    }

    pub async fn save(&self, config_dir: &Path) -> Result<(), ConfigError> {
        let path = config_dir.join(CONFIG_FILE);
        let tmp = PathBuf::from(format!("{}.tmp", path.display()));
        {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&tmp)
                .await?;
            file.write_all(self.doc.to_string().as_bytes()).await?;
            file.sync_all().await?;
        }
        fs::rename(&tmp, &path).await?;
        #[cfg(unix)]
        if let Some(dir) = path.parent() {
            let dir_handle = fs::File::open(dir).await?;
            dir_handle.sync_all().await?;
        }
        Ok(())
    }
}

fn set_opt_u16(doc: &mut DocumentMut, key: &'static str, port: Option<u16>) {
    {
        let section = section_mut(doc, "ports");
        match port {
            Some(port) => {
                section.insert(key, value(i64::from(port)));
            }
            None => {
                section.remove(key);
            }
        }
        if !section.is_empty() {
            return;
        }
    }
    doc.remove("ports");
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
    let (legacy_folders, upgraded) = upgrade_legacy(&mut doc, &path, &mut warnings).await?;
    warn_unknown_keys(&doc, &mut warnings);

    let config = config_from_doc(&doc)?;
    let out = ConfigDoc { doc, config };
    if upgraded {
        out.save(config_dir).await?;
    }
    Ok(LoadResult {
        doc: out,
        legacy_folders,
        warnings,
    })
}

async fn upgrade_legacy(
    doc: &mut DocumentMut,
    path: &Path,
    warnings: &mut Vec<String>,
) -> Result<(Vec<String>, bool), ConfigError> {
    let mut names = Vec::new();
    let mut upgraded = false;
    if let Some(item) = doc.get("directory") {
        if let Some(list) = item.as_array_of_tables() {
            for entry in list.iter() {
                if let Some(name) = entry.get("name").and_then(Item::as_str) {
                    names.push(name.to_string());
                }
            }
        } else if let Some(list) = item.as_array() {
            for entry in list.iter() {
                if let Some(name) = entry
                    .as_inline_table()
                    .and_then(|t| t.get("name"))
                    .and_then(Value::as_str)
                {
                    names.push(name.to_string());
                }
            }
        }
        let bak = free_backup_path(path, LEGACY_BAK_SUFFIX);
        fs::copy(path, &bak).await?;
        warnings.push(format!(
            "0.0.x folder list dropped; the original file was copied to {}",
            bak.display()
        ));
        doc.remove("directory");
        upgraded = true;
    }

    if let Some(ports) = doc["ports"].as_table_mut() {
        for key in LEGACY_PORTS {
            if ports.contains_key(key) {
                ports.remove(key);
                upgraded = true;
                warnings.push(format!(
                    "0.0.x [ports] {key} dropped; the v1 sync port is UDP and is not mapped from it"
                ));
            }
        }
    }
    Ok((names, upgraded))
}

fn free_backup_path(path: &Path, suffix: &str) -> PathBuf {
    let first = PathBuf::from(format!("{}{suffix}", path.display()));
    if !first.exists() {
        return first;
    }
    let mut n = 1u32;
    loop {
        let candidate = PathBuf::from(format!("{}{suffix}.{n}", path.display()));
        if !candidate.exists() {
            return candidate;
        }
        n += 1;
    }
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
        ("network", &KNOWN_NETWORK[..]),
        ("folder", &KNOWN_FOLDER[..]),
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

    let tray = match doc.get("tray") {
        None => true,
        Some(item) => item
            .as_bool()
            .ok_or_else(|| invalid("tray", "not a boolean"))?,
    };

    let sync_port = opt_port(doc, "sync")?;
    let http_port = opt_port(doc, "http")?;
    let http_bind = match doc.get("http") {
        None => None,
        Some(http_item) => {
            let Some(http) = http_item.as_table_like() else {
                return Err(invalid("http", "must be a table"));
            };
            match http.get("bind") {
                None => None,
                Some(item) => {
                    let Some(text) = item.as_str() else {
                        return Err(invalid("http.bind", "not a string"));
                    };
                    Some(
                        text.parse::<IpAddr>()
                            .map_err(|_| invalid("http.bind", "not an IP address"))?,
                    )
                }
            }
        }
    };

    let devices = device_list(doc)?;
    let revoked = revoked_list(doc)?;

    let tailscale_auto_approve = match doc.get("tailscale") {
        None => false,
        Some(tailscale_item) => {
            let Some(tailscale) = tailscale_item.as_table_like() else {
                return Err(invalid("tailscale", "must be a table"));
            };
            match tailscale.get("auto_approve_same_user") {
                None => false,
                Some(item) => item
                    .as_bool()
                    .ok_or_else(|| invalid("tailscale.auto_approve_same_user", "not a boolean"))?,
            }
        }
    };

    let (relays, lan_discovery) = match doc.get("network") {
        None => (RelayChoice::Off, true),
        Some(network_item) => {
            let Some(network) = network_item.as_table_like() else {
                return Err(invalid("network", "must be a table"));
            };
            let relays = match network.get("relays") {
                None => RelayChoice::Off,
                Some(item) => RelayChoice::parse(
                    item.as_str()
                        .ok_or_else(|| invalid("network.relays", "not a string"))?,
                )?,
            };
            let lan = match network.get("mdns") {
                None => true,
                Some(item) => item
                    .as_bool()
                    .ok_or_else(|| invalid("network.mdns", "not a boolean"))?,
            };
            (relays, lan)
        }
    };

    Ok(Config {
        home_path: PathBuf::from(home_path),
        tray,
        sync_port,
        http_port,
        http_bind,
        devices,
        revoked,
        tailscale_auto_approve,
        relays,
        lan_discovery,
        local_worktrees: local_worktree_list(doc),
    })
}

fn local_worktree_list(doc: &DocumentMut) -> Vec<LocalWorktree> {
    let Some(item) = doc.get("folder") else {
        return Vec::new();
    };
    let Some(list) = item
        .get("local_worktree")
        .and_then(Item::as_array_of_tables)
    else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|entry| {
            let folder = entry
                .get("folder")
                .and_then(Item::as_str)
                .and_then(|text| u128::from_str_radix(text, 16).ok())?;
            let path = entry.get("path").and_then(Item::as_str)?.to_string();
            Some(LocalWorktree { folder, path })
        })
        .collect()
}

fn device_list(doc: &DocumentMut) -> Result<Vec<TrustedDevice>, ConfigError> {
    let Some(item) = doc.get("device") else {
        return Ok(Vec::new());
    };
    let Some(list) = item.as_array_of_tables() else {
        return Err(invalid("device", "must be an array of tables ([[device]])"));
    };
    let mut out = Vec::new();
    for entry in list.iter() {
        let id = parse_device_id(entry, "device")?;
        let name = entry
            .get("name")
            .and_then(Item::as_str)
            .ok_or_else(|| invalid("device", "entry is missing name"))?
            .to_string();
        let addresses = match entry.get("addresses") {
            None => Vec::new(),
            Some(item) => {
                let Some(array) = item.as_array() else {
                    return Err(invalid("device", "addresses must be an array of strings"));
                };
                let mut out = Vec::new();
                for value in array.iter() {
                    let Some(text) = value.as_str() else {
                        return Err(invalid("device", "addresses must be an array of strings"));
                    };
                    out.push(text.to_string());
                }
                out
            }
        };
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

fn revoked_list(doc: &DocumentMut) -> Result<Vec<RevokedDevice>, ConfigError> {
    let Some(item) = doc.get("revoked") else {
        return Ok(Vec::new());
    };
    let Some(list) = item.as_array_of_tables() else {
        return Err(invalid(
            "revoked",
            "must be an array of tables ([[revoked]])",
        ));
    };
    let mut out = Vec::new();
    for entry in list.iter() {
        let id = parse_device_id(entry, "revoked")?;
        let revoked_at = match entry.get("revoked_at") {
            None => String::new(),
            Some(item) => item
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| invalid("revoked", "revoked_at must be a string"))?,
        };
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
    let Some(ports_item) = doc.get("ports") else {
        return Ok(None);
    };
    let Some(ports) = ports_item.as_table_like() else {
        return Err(invalid("ports", "must be a table"));
    };
    let Some(item) = ports.get(key) else {
        return Ok(None);
    };
    let Some(raw) = item.as_integer() else {
        return Err(invalid(key, "not an integer"));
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
