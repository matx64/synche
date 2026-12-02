use serde::{Deserialize, Serialize};
use std::fmt;
use std::ops::Deref;
use std::path::{Component, Path};
use thiserror::Error;
use unicode_normalization::UnicodeNormalization;

pub const MAX_COMPONENT_BYTES: usize = 255;
pub const MAX_PATH_BYTES: usize = 4096;

const CONFLICT_MARKER: &str = "_CONFLICT_";
const CONFLICT_RESERVE: usize = 51;
const MAX_EXT_BYTES: usize = 64;
const MAX_MS_DIGITS: usize = 13;
const MAX_N_DIGITS: usize = 5;

pub const SHORT_ID_LEN: usize = 12;
const SHORT_ID_ALPHABET: &[u8; 32] = b"ybndrfg8ejkmcpqxot1uwisza345h769";

const HASH8_LEN: usize = 8;

#[derive(Error, Debug, PartialEq, Eq, Clone)]
pub enum PathError {
    #[error("path is empty")]
    Empty,
    #[error("path exceeds {MAX_PATH_BYTES} bytes")]
    TooLong,
    #[error("path component exceeds {MAX_COMPONENT_BYTES} bytes")]
    ComponentTooLong,
    #[error("path is not a safe sync path")]
    Unsafe,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RelativePath(String);

impl RelativePath {
    pub fn normalize(input: &str) -> String {
        input.chars().nfc().collect()
    }

    pub fn try_new(input: &str) -> Result<Self, PathError> {
        let normalized = Self::normalize(input);
        validate(&normalized)?;
        Ok(Self(normalized))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_safe_sync_path(&self) -> bool {
        validate(&self.0).is_ok()
    }

    pub fn starts_with_dir(&self, dir: &RelativePath) -> bool {
        self.0.starts_with(&format!("{}/", dir.0)) || self.0 == dir.0
    }

    pub fn sync_dir(&self) -> RelativePath {
        RelativePath(self.0.split('/').next().unwrap_or_default().to_string())
    }

    pub fn conflict_file_name(
        &self,
        loser_mtime_ns: i64,
        loser_device_short: &str,
        loser_hash: &[u8; 32],
    ) -> Self {
        let (dir, file) = split_dir_file(&self.0);
        let (cut_stem, ext) = conflict_cut(dir, file);
        let ms = loser_mtime_ns.max(0) as u64 / 1_000_000;
        let hash8 = hex8(loser_hash);
        let mut name = format!("{cut_stem}{CONFLICT_MARKER}{ms}_{loser_device_short}_{hash8}");
        if let Some(ext) = ext {
            name.push('.');
            name.push_str(&ext);
        }
        RelativePath(format!("{dir}{name}"))
    }

    pub fn conflict_trunc(&self) -> Self {
        let (dir, file) = split_dir_file(&self.0);
        let (cut_stem, ext) = conflict_cut(dir, file);
        let file = match ext {
            Some(ext) => format!("{cut_stem}.{ext}"),
            None => cut_stem,
        };
        RelativePath(format!("{dir}{file}"))
    }

    pub fn is_conflict_file(&self) -> bool {
        self.conflict_stem_split().is_some()
    }

    pub fn conflict_origin(&self) -> Option<Self> {
        let (dir, origin_stem, ext) = self.conflict_stem_split()?;
        let file = match ext {
            Some(ext) => format!("{origin_stem}.{ext}"),
            None => origin_stem.to_string(),
        };
        Some(RelativePath(format!("{dir}{file}")))
    }

    fn conflict_stem_split(&self) -> Option<(&str, &str, Option<&str>)> {
        let (dir, file) = split_dir_file(&self.0);
        let (stem, ext) = split_stem_ext(file);
        let marker = stem.rfind(CONFLICT_MARKER)?;
        let suffix = &stem[marker + CONFLICT_MARKER.len()..];
        if !is_valid_conflict_suffix(suffix) {
            return None;
        }
        Some((dir, &stem[..marker], ext))
    }
}

fn validate(s: &str) -> Result<(), PathError> {
    if s.is_empty() {
        return Err(PathError::Empty);
    }
    if s.contains('\\') || s.contains('\0') {
        return Err(PathError::Unsafe);
    }
    if s.len() > MAX_PATH_BYTES {
        return Err(PathError::TooLong);
    }
    let mut components = 0usize;
    for component in Path::new(s).components() {
        match component {
            Component::Normal(name) => {
                if name.len() > MAX_COMPONENT_BYTES {
                    return Err(PathError::ComponentTooLong);
                }
                components += 1;
            }
            _ => return Err(PathError::Unsafe),
        }
    }
    if components == 0 {
        return Err(PathError::Empty);
    }
    Ok(())
}

fn split_dir_file(path: &str) -> (&str, &str) {
    match path.rfind('/') {
        Some(i) => (&path[..=i], &path[i + 1..]),
        None => ("", path),
    }
}

fn split_stem_ext(file: &str) -> (&str, Option<&str>) {
    match file.rfind('.') {
        Some(0) | None => (file, None),
        Some(i) => {
            let ext = &file[i + 1..];
            if ext.is_empty() {
                (&file[..i], None)
            } else {
                (&file[..i], Some(ext))
            }
        }
    }
}

fn conflict_cut(dir: &str, file: &str) -> (String, Option<String>) {
    let (stem, ext) = split_stem_ext(file);
    let ext = ext.filter(|ext| ext.len() <= MAX_EXT_BYTES);
    let ext_len = ext.map_or(0, |ext| ext.len() + 1);
    let cap = MAX_COMPONENT_BYTES
        .saturating_sub(CONFLICT_RESERVE)
        .saturating_sub(ext_len);
    let path_cap = (MAX_PATH_BYTES as isize
        - dir.len() as isize
        - CONFLICT_RESERVE as isize
        - ext_len as isize)
        .clamp(0, cap as isize) as usize;
    let cap = cap.min(path_cap);
    let cut = cut_at_char_boundary(stem, cap);
    (cut.to_string(), ext.map(str::to_string))
}

fn cut_at_char_boundary(s: &str, cap: usize) -> &str {
    if s.len() <= cap {
        return s;
    }
    let mut i = cap;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    &s[..i]
}

fn is_valid_conflict_suffix(suffix: &str) -> bool {
    let mut parts = suffix.split('_');
    let (Some(ms), Some(device), Some(hash8), n) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    if parts.next().is_some() {
        return false;
    }
    let digits = |s: &str, max: usize| {
        !s.is_empty() && s.len() <= max && s.bytes().all(|b| b.is_ascii_digit())
    };
    if !digits(ms, MAX_MS_DIGITS) {
        return false;
    }
    if let Some(n) = n
        && !digits(n, MAX_N_DIGITS)
    {
        return false;
    }
    if device.len() != SHORT_ID_LEN || !device.bytes().all(|b| SHORT_ID_ALPHABET.contains(&b)) {
        return false;
    }
    hash8.len() == HASH8_LEN && hash8.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn short_id(bytes: &[u8]) -> String {
    let mut out = String::new();
    let mut bits = 0u32;
    let mut acc = 0u32;
    for &byte in bytes {
        acc = (acc << 8) | byte as u32;
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            let index = ((acc >> bits) & 0x1f) as usize;
            out.push(SHORT_ID_ALPHABET[index] as char);
            if out.len() == SHORT_ID_LEN {
                return out;
            }
        }
    }
    out
}

pub fn device_id_from_text(text: &str) -> Option<[u8; 32]> {
    if text.is_empty() || text.len() > 52 || !text.bytes().all(|b| SHORT_ID_ALPHABET.contains(&b)) {
        return None;
    }
    let mut out = [0u8; 32];
    let mut bits = 0u32;
    let mut acc = 0u32;
    let mut count = 0usize;
    for byte in text.bytes() {
        let index = SHORT_ID_ALPHABET.iter().position(|&c| c == byte)?;
        acc = (acc << 5) | index as u32;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            *out.get_mut(count)? = ((acc >> bits) & 0xff) as u8;
            count += 1;
        }
    }
    (count == 32).then_some(out)
}

pub fn is_short_id(s: &str) -> bool {
    s.len() == SHORT_ID_LEN && s.bytes().all(|b| SHORT_ID_ALPHABET.contains(&b))
}

fn hex8(hash: &[u8; 32]) -> String {
    hash[..4].iter().map(|b| format!("{b:02x}")).collect()
}

impl Deref for RelativePath {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<str> for RelativePath {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl AsRef<Path> for RelativePath {
    fn as_ref(&self) -> &Path {
        Path::new(&self.0)
    }
}

impl fmt::Display for RelativePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<&str> for RelativePath {
    type Error = PathError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

#[cfg(test)]
mod tests;
