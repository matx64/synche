pub mod trust;

use crate::store;
use ed25519_dalek::{Signer as _, SigningKey};
use getrandom::fill as fill_random;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use thiserror::Error;
use tokio::fs;
use tokio::io::AsyncWriteExt;

pub use trust::{
    Admission, ConnPath, NoWhois, PairingRequests, PendingRequest, RecordOutcome, Settings,
    TailscaleNode, TailscaleWhois, TrustError, TrustStore, classify_addr,
};

pub const DEVICE_KEY_FILE: &str = "device.key";
pub const API_TOKEN_FILE: &str = "api.token";
pub const KEY_LEN: usize = 32;
pub const TOKEN_LEN: usize = 32;
pub const MAX_VOUCHES: usize = 256;
const KEY_TEMP_SUFFIX: &str = ".tmp";

#[derive(Debug, Error)]
pub enum KeyError {
    #[error("device key file is corrupt")]
    Corrupt,
    #[error("the OS random source is unavailable")]
    Entropy,
    #[error(transparent)]
    Io(#[from] io::Error),
}

#[derive(Clone)]
pub struct DeviceKey {
    signing: SigningKey,
    id: crate::model::DeviceId,
}

impl DeviceKey {
    pub fn generate() -> Self {
        let mut secret = [0u8; KEY_LEN];
        fill_random(&mut secret).expect("the OS random source cannot fail once booted");
        Self::from_secret(secret)
    }

    pub fn from_secret(secret: [u8; KEY_LEN]) -> Self {
        let signing = SigningKey::from_bytes(&secret);
        let id = crate::model::DeviceId::from_bytes(signing.verifying_key().to_bytes());
        Self { signing, id }
    }

    pub fn id(&self) -> crate::model::DeviceId {
        self.id
    }

    pub fn secret_bytes(&self) -> [u8; KEY_LEN] {
        self.signing.to_bytes()
    }

    pub fn iroh_secret(&self) -> iroh::SecretKey {
        iroh::SecretKey::from_bytes(&self.signing.to_bytes())
    }

    pub async fn load_or_create(data_dir: &Path) -> Result<Self, KeyError> {
        let path = data_dir.join(DEVICE_KEY_FILE);
        match fs::read(&path).await {
            Ok(bytes) => {
                let secret: [u8; KEY_LEN] =
                    bytes.as_slice().try_into().map_err(|_| KeyError::Corrupt)?;
                let key = Self::from_secret(secret);
                key.harden_permissions(&path).await?;
                Ok(key)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let key = Self::generate();
                key.write_new(&path).await?;
                Ok(key)
            }
            Err(e) => Err(e.into()),
        }
    }

    async fn write_new(&self, path: &PathBuf) -> Result<(), KeyError> {
        let tmp = PathBuf::from(format!("{}{KEY_TEMP_SUFFIX}", path.display()));
        let _ = fs::remove_file(&tmp).await;
        #[cfg(unix)]
        let mut file = {
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)
                .await?
        };
        #[cfg(not(unix))]
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .await?;
        file.write_all(&self.secret_bytes()).await?;
        file.sync_all().await?;
        drop(file);
        fs::rename(&tmp, path).await?;
        #[cfg(unix)]
        if let Some(dir) = path.parent()
            && let Ok(dir_handle) = fs::File::open(dir).await
        {
            let _ = dir_handle.sync_all().await;
        }
        Ok(())
    }

    async fn harden_permissions(&self, path: &Path) -> Result<(), KeyError> {
        #[cfg(unix)]
        {
            use std::fs::Permissions;
            use std::os::unix::fs::PermissionsExt;
            let meta = fs::metadata(path).await?;
            if meta.permissions().mode() & 0o077 != 0 {
                fs::set_permissions(path, Permissions::from_mode(0o600)).await?;
            }
        }
        #[cfg(not(unix))]
        {
            let _ = path;
        }
        Ok(())
    }
}

impl store::Signer for DeviceKey {
    fn sign(&self, msg: &[u8]) -> [u8; 64] {
        self.signing.sign(msg).to_bytes()
    }
}

pub fn fresh_instance() -> [u8; 16] {
    let mut out = [0u8; 16];
    fill_random(&mut out).expect("the OS random source cannot fail once booted");
    out
}

pub async fn load_or_create_api_token(data_dir: &Path) -> Result<[u8; TOKEN_LEN], KeyError> {
    let path = data_dir.join(API_TOKEN_FILE);
    match fs::read(&path).await {
        Ok(bytes) => {
            let token: [u8; TOKEN_LEN] =
                bytes.as_slice().try_into().map_err(|_| KeyError::Corrupt)?;
            Ok(token)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let mut token = [0u8; TOKEN_LEN];
            fill_random(&mut token).map_err(|_| KeyError::Entropy)?;
            write_token(&path, &token).await?;
            Ok(token)
        }
        Err(e) => Err(e.into()),
    }
}

async fn write_token(path: &PathBuf, token: &[u8]) -> Result<(), KeyError> {
    let tmp = PathBuf::from(format!("{}{KEY_TEMP_SUFFIX}", path.display()));
    let _ = fs::remove_file(&tmp).await;
    #[cfg(unix)]
    let mut file = {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .await?
    };
    #[cfg(not(unix))]
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .await?;
    file.write_all(token).await?;
    file.sync_all().await?;
    drop(file);
    fs::rename(&tmp, path).await?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Vouch {
    pub device: crate::model::DeviceId,
    pub revoked: bool,
}

pub fn select_vouches(
    referenced: &BTreeSet<crate::model::DeviceId>,
    candidates: &[Vouch],
) -> Vec<Vouch> {
    let mut by_device: BTreeMap<crate::model::DeviceId, bool> = BTreeMap::new();
    for vouch in candidates {
        let revoked = by_device.entry(vouch.device).or_insert(false);
        *revoked |= vouch.revoked;
    }
    let mut referenced_group: Vec<Vouch> = Vec::new();
    let mut rest: Vec<Vouch> = Vec::new();
    for (device, revoked) in by_device {
        let vouch = Vouch { device, revoked };
        if referenced.contains(&device) {
            referenced_group.push(vouch);
        } else {
            rest.push(vouch);
        }
    }
    let mut out = referenced_group;
    out.append(&mut rest);
    out.truncate(MAX_VOUCHES);
    out
}

pub fn merge_vouches(current: &[Vouch], incoming: &[Vouch]) -> Vec<Vouch> {
    let mut merged: Vec<Vouch> = current.to_vec();
    for vouch in incoming {
        match merged.iter_mut().find(|v| v.device == vouch.device) {
            Some(existing) => existing.revoked |= vouch.revoked,
            None => merged.push(*vouch),
        }
    }
    merged
}

pub fn now_unix_ms() -> i64 {
    crate::util::hash::system_time_ns(SystemTime::now()) / 1_000_000
}

pub fn rfc3339_utc(unix_ms: i64) -> String {
    let secs = unix_ms.div_euclid(1000);
    let millis = unix_ms.rem_euclid(1000);
    let days = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests;
