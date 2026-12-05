use crate::folder::sys::{DirHandle, StatInfo, lstat};
use crate::model::FolderId;
use crate::store::{FolderRow, Store, StoreError};
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};

pub const MARKER_DIR: &str = ".synche";
pub const MARKER_FILE: &str = "folder.toml";
const GIT_MIN_VERSION: (u32, u32) = (2, 48);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Marker {
    pub folder_id: String,
    pub adoption_id: String,
    pub generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkerState {
    Present(Marker),
    Missing,
}

impl Marker {
    pub fn new(folder_id: FolderId, adoption_id: u128, generation: u64) -> Marker {
        Marker {
            folder_id: folder_id.to_string(),
            adoption_id: adoption_id.to_string(),
            generation,
        }
    }

    pub fn folder_id(&self) -> Option<FolderId> {
        self.folder_id.parse().ok()
    }

    pub fn adoption_id(&self) -> Option<u128> {
        self.adoption_id.parse().ok()
    }
}

pub fn marker_path(root: &Path) -> PathBuf {
    root.join(MARKER_DIR).join(MARKER_FILE)
}

pub fn read_via_path(root: &Path) -> io::Result<MarkerState> {
    match std::fs::read_to_string(marker_path(root)) {
        Ok(text) => Ok(parse_marker_text(&text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(MarkerState::Missing),
        Err(e) => Err(e),
    }
}

pub fn read_through(root: &DirHandle) -> io::Result<MarkerState> {
    match root.read_file(&[OsStr::new(MARKER_DIR), OsStr::new(MARKER_FILE)])? {
        Some(bytes) => Ok(parse_marker_text(&String::from_utf8_lossy(&bytes))),
        None => Ok(MarkerState::Missing),
    }
}

fn parse_marker_text(text: &str) -> MarkerState {
    match toml::from_str::<Marker>(text) {
        Ok(marker) => MarkerState::Present(marker),
        Err(_) => MarkerState::Missing,
    }
}

pub fn write(root: &Path, marker: &Marker) -> io::Result<()> {
    let dir = root.join(MARKER_DIR);
    std::fs::create_dir_all(&dir)?;
    let body =
        toml::to_string(marker).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let tmp = dir.join(format!("{MARKER_FILE}.tmp"));
    {
        use std::io::Write;
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(body.as_bytes())?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp, marker_path(root))?;
    crate::folder::sys::fsync_dir(&dir)?;
    Ok(())
}

pub fn root_exists_non_empty(root: &Path) -> Option<bool> {
    match std::fs::read_dir(root) {
        Ok(mut entries) => Some(entries.next().is_some()),
        Err(_) => None,
    }
}

pub fn root_stat(root: &Path) -> Option<StatInfo> {
    lstat(root).ok()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartDecision {
    Scan {
        bump_generation: u64,
        rotate_index_id: bool,
        restore_pending: bool,
    },
    Readopt {
        reason: &'static str,
        bump_generation: u64,
    },
    Pause(&'static str),
    AdoptExistingDirectory,
}

pub fn decide(
    spec: &crate::folder::FolderSpec,
    root: &Path,
    row: Option<FolderRow>,
    marker: MarkerState,
    root_stat: Option<StatInfo>,
    restore_pending: bool,
) -> StartDecision {
    let store_generation = row.as_ref().map(|r| r.generation).unwrap_or(0);
    match (marker, row) {
        (MarkerState::Present(marker), Some(row)) => {
            if marker.folder_id() != Some(spec.folder_id) {
                return StartDecision::Pause("folder mismatch");
            }
            if marker.adoption_id() != Some(row.adoption_id) {
                return StartDecision::Readopt {
                    reason: "adoption differs",
                    bump_generation: store_generation + 1,
                };
            }
            decide_generation(&row, &marker, root_stat, restore_pending)
        }
        (MarkerState::Present(marker), None) => match marker.folder_id() {
            Some(id) if id == spec.folder_id => StartDecision::Readopt {
                reason: "store row missing",
                bump_generation: store_generation + 1,
            },
            _ => StartDecision::Pause("folder mismatch"),
        },
        (MarkerState::Missing, Some(_)) => match root_exists_non_empty(root) {
            Some(true) => StartDecision::Pause("marker missing"),
            _ => StartDecision::Pause("root missing"),
        },
        (MarkerState::Missing, None) => {
            if root_stat.is_some() {
                StartDecision::AdoptExistingDirectory
            } else {
                StartDecision::Pause("root missing")
            }
        }
    }
}

fn decide_generation(
    row: &FolderRow,
    marker: &Marker,
    root_stat: Option<StatInfo>,
    restore_pending: bool,
) -> StartDecision {
    let store_generation = row.generation;
    let marker_generation = marker.generation;
    if restore_pending {
        return StartDecision::Scan {
            bump_generation: marker_generation.max(store_generation) + 1,
            rotate_index_id: false,
            restore_pending: true,
        };
    }
    if marker_generation > store_generation {
        return StartDecision::Scan {
            bump_generation: marker_generation + 1,
            rotate_index_id: true,
            restore_pending: true,
        };
    }
    if marker_generation < store_generation {
        return StartDecision::Readopt {
            reason: "generation behind the store",
            bump_generation: store_generation + 1,
        };
    }
    let dev_changed = match root_stat {
        Some(stat) => row.root_dev != 0 && row.root_dev != stat.dev,
        None => false,
    };
    if dev_changed {
        return StartDecision::Scan {
            bump_generation: store_generation + 1,
            rotate_index_id: false,
            restore_pending: true,
        };
    }
    StartDecision::Scan {
        bump_generation: store_generation + 1,
        rotate_index_id: false,
        restore_pending: false,
    }
}

#[derive(Debug)]
pub enum OfferCheck {
    AdoptReady,
    NeedsConfirmation,
    Refused,
}

pub async fn check_offer_target(
    store: &Store,
    root: &Path,
    spec: &crate::folder::FolderSpec,
) -> Result<OfferCheck, StoreError> {
    let marker = read_via_path(root)?;
    match marker {
        MarkerState::Missing => {
            if root_exists_non_empty(root) == Some(true) {
                Ok(OfferCheck::NeedsConfirmation)
            } else {
                Ok(OfferCheck::AdoptReady)
            }
        }
        MarkerState::Present(marker) => match marker.folder_id() {
            Some(id) if id == spec.folder_id => Ok(OfferCheck::AdoptReady),
            Some(id) => {
                let foreign_row = store.folder_row(id).await?;
                if foreign_row.is_some() {
                    Ok(OfferCheck::Refused)
                } else {
                    Ok(OfferCheck::NeedsConfirmation)
                }
            }
            None => Ok(OfferCheck::Refused),
        },
    }
}

pub async fn adopt_after_confirmation(
    store: &Store,
    root: &Path,
    spec: &crate::folder::FolderSpec,
) -> Result<(u128, u64), StoreError> {
    let adoption_id = random_u128().ok_or(StoreError::Entropy)?;
    let index_id = random_u64().ok_or(StoreError::Entropy)?;
    write(root, &Marker::new(spec.folder_id, adoption_id, 0)).map_err(StoreError::Io)?;
    let mut tx = store.begin_folder_tx(spec.folder_id).await?;
    tx.ensure_folder_row(&spec.name).await?;
    tx.replace_folder_identity(adoption_id, index_id).await?;
    tx.set_folder_flags(false, None, None, Some(index_id))
        .await?;
    tx.set_folder_state("scanning").await?;
    tx.commit().await?;
    Ok((adoption_id, index_id))
}

pub(crate) fn random_u128() -> Option<u128> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).ok()?;
    Some(u128::from_be_bytes(bytes))
}

pub(crate) fn random_u64() -> Option<u64> {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).ok()?;
    let value = u64::from_be_bytes(bytes);
    Some(if value == 0 { 1 } else { value })
}

pub fn write_exclude_line(root: &Path) {
    let Some((work_tree, common_dir)) = git_layout(root) else {
        return;
    };
    if !git_version_at_least(GIT_MIN_VERSION) {
        return;
    }
    let Ok(canonical_root) = root.canonicalize() else {
        return;
    };
    let Ok(suffix) = canonical_root.strip_prefix(&work_tree) else {
        return;
    };
    let relative = suffix.to_string_lossy().replace('\\', "/");
    let pattern = if relative.is_empty() {
        "/.synche/".to_string()
    } else {
        format!("/{relative}/.synche/")
    };
    let exclude = common_dir.join("info/exclude");
    let existing = std::fs::read_to_string(&exclude).unwrap_or_default();
    if existing.lines().any(|line| line.trim() == pattern) {
        return;
    }
    let mut line = String::new();
    if !existing.is_empty() && !existing.ends_with('\n') {
        line.push('\n');
    }
    line.push_str(&pattern);
    line.push('\n');
    let _ = std::fs::create_dir_all(exclude.parent().unwrap_or(common_dir.as_path()));
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&exclude)
    {
        let _ = std::io::Write::write_all(&mut file, line.as_bytes());
    }
}

fn git_layout(root: &Path) -> Option<(PathBuf, PathBuf)> {
    let output = std::process::Command::new("git")
        .args([
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--git-common-dir",
        ])
        .current_dir(root)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    let mut lines = text.lines();
    let work_tree = lines.next()?.trim();
    let common_dir = lines.next()?.trim();
    if work_tree.is_empty() || common_dir.is_empty() {
        return None;
    }
    Some((
        PathBuf::from(work_tree).canonicalize().ok()?,
        PathBuf::from(common_dir),
    ))
}

fn git_version_at_least(want: (u32, u32)) -> bool {
    let Some(output) = std::process::Command::new("git")
        .arg("--version")
        .output()
        .ok()
    else {
        return false;
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let Some(number) = text.split_whitespace().last() else {
        return false;
    };
    let mut parts = number.split('.');
    let Some(major) = parts.next().and_then(|p| p.parse::<u32>().ok()) else {
        return false;
    };
    let minor = parts
        .next()
        .and_then(|p| p.parse::<u32>().ok())
        .unwrap_or(0);
    (major, minor) >= want
}
