use serde::{Deserialize, Serialize};
use std::fmt;
use std::io;
use std::ops::Deref;
use std::path::{Component, Path, PathBuf};
use thiserror::Error;
use unicode_normalization::{UnicodeNormalization, is_nfc};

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct DeviceId([u8; 32]);

impl DeviceId {
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub fn short(&self) -> String {
        short_id(&self.0)
    }
}

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&short_id(&self.0))
    }
}

#[derive(Error, Debug, PartialEq, Eq, Clone)]
pub enum PathError {
    #[error("path is empty")]
    Empty,
    #[error("path exceeds {MAX_PATH_BYTES} bytes")]
    TooLong,
    #[error("path component exceeds {MAX_COMPONENT_BYTES} bytes")]
    ComponentTooLong,
    #[error("path is not NFC normalized")]
    NotNfc,
    #[error("path is not a safe sync path")]
    Unsafe,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String")]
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

    pub fn validate(input: &str) -> Result<(), PathError> {
        validate(input)
    }

    pub fn from_disk(relative: &Path) -> Result<Self, PathError> {
        let mut text = String::new();
        for component in relative.components() {
            let Component::Normal(name) = component else {
                return Err(PathError::Unsafe);
            };
            if !text.is_empty() {
                text.push('/');
            }
            text.push_str(name.to_str().ok_or(PathError::Unsafe)?);
        }
        Self::try_from(text)
    }

    pub fn unsafe_on_windows(&self) -> Option<&str> {
        self.0.split('/').find(|name| is_unsafe_on_windows(name))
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

    pub fn conflict_file_name(
        &self,
        loser_mtime_ns: i64,
        loser_device: &DeviceId,
        loser_hash: &[u8; 32],
        n: Option<u32>,
    ) -> Result<Self, PathError> {
        let (dir, file) = split_dir_file(&self.0);
        let (cut_stem, ext) = conflict_cut(dir, file);
        if cut_stem.is_empty() {
            return Err(PathError::Unsafe);
        }
        let ms = loser_mtime_ns.max(0) as u64 / 1_000_000;
        let hash8 = hex8(loser_hash);
        let mut name = format!(
            "{cut_stem}{CONFLICT_MARKER}{ms}_{}_{}",
            loser_device.short(),
            hash8
        );
        if let Some(n) = n {
            name.push('_');
            name.push_str(&n.to_string());
        }
        if let Some(ext) = ext {
            name.push('.');
            name.push_str(&ext);
        }
        let built = format!("{dir}{name}");
        validate(&built)?;
        Ok(RelativePath(built))
    }

    pub fn conflict_trunc(&self) -> Result<Self, PathError> {
        let (dir, file) = split_dir_file(&self.0);
        let (cut_stem, ext) = conflict_cut(dir, file);
        if cut_stem.is_empty() {
            return Err(PathError::Unsafe);
        }
        let file = match ext {
            Some(ext) => format!("{cut_stem}.{ext}"),
            None => cut_stem,
        };
        let built = format!("{dir}{file}");
        validate(&built)?;
        Ok(RelativePath(built))
    }

    pub fn at_conflict_cut_length(&self) -> bool {
        let (dir, file) = split_dir_file(&self.0);
        let (stem, ext) = split_stem_ext(file);
        let probe = match ext {
            Some(ext) => format!("{stem}aaaa.{ext}"),
            None => format!("{stem}aaaa"),
        };
        let (cut, _) = conflict_cut(dir, &probe);
        cut.len() < stem.len() + 4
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
        let marker = file.rfind(CONFLICT_MARKER)?;
        let origin_stem = &file[..marker];
        if origin_stem.is_empty() {
            return None;
        }
        let suffix = &file[marker + CONFLICT_MARKER.len()..];
        let ext = parse_conflict_suffix(suffix)?;
        let origin = match ext {
            Some(ext) => format!("{dir}{origin_stem}.{ext}"),
            None => format!("{dir}{origin_stem}"),
        };
        validate(&origin).ok()?;
        Some((dir, origin_stem, ext))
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
    if !is_nfc(s) {
        return Err(PathError::NotNfc);
    }
    let mut components = 0usize;
    for component in s.split('/') {
        match component {
            "" | "." | ".." => return Err(PathError::Unsafe),
            name => {
                if name.len() > MAX_COMPONENT_BYTES {
                    return Err(PathError::ComponentTooLong);
                }
                components += 1;
            }
        }
    }
    if components == 0 {
        return Err(PathError::Empty);
    }
    Ok(())
}

fn is_unsafe_on_windows(name: &str) -> bool {
    let is_reserved = |c: char| c < ' ' || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*');
    if name.ends_with(['.', ' ']) || name.contains(is_reserved) {
        return true;
    }
    let upper = name.to_ascii_uppercase();
    let is_index = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    if ["GIT~", "SYNCHE~"]
        .iter()
        .any(|short| upper.strip_prefix(short).is_some_and(is_index))
    {
        return true;
    }
    let device = upper.split('.').next().unwrap_or_default().trim_end();
    matches!(device, "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || ["COM", "LPT"].iter().any(|port| {
            device
                .strip_prefix(port)
                .and_then(|index| {
                    let mut index = index.chars();
                    index.next().filter(|_| index.next().is_none())
                })
                .is_some_and(|c| matches!(c, '1'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}'))
        })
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
            if ext.is_empty() || ext.len() > MAX_EXT_BYTES {
                (file, None)
            } else {
                (&file[..i], Some(ext))
            }
        }
    }
}

fn conflict_cut(dir: &str, file: &str) -> (String, Option<String>) {
    let (stem, ext) = split_stem_ext(file);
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

fn parse_conflict_suffix(suffix: &str) -> Option<Option<&str>> {
    let mut rest = suffix;
    let (_, tail) = take_digits(rest, MAX_MS_DIGITS)?;
    if !tail.starts_with('_') {
        return None;
    }
    rest = &tail[1..];
    if rest.len() < SHORT_ID_LEN + 1 {
        return None;
    }
    if !is_short_id(&rest[..SHORT_ID_LEN]) {
        return None;
    }
    rest = &rest[SHORT_ID_LEN..];
    if !rest.starts_with('_') {
        return None;
    }
    rest = &rest[1..];
    if rest.len() < HASH8_LEN {
        return None;
    }
    if !rest[..HASH8_LEN].bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    rest = &rest[HASH8_LEN..];
    if rest.is_empty() {
        return Some(None);
    }
    if let Some(after_n) = rest.strip_prefix('_') {
        let (_, tail) = take_digits(after_n, MAX_N_DIGITS)?;
        rest = tail;
        if rest.is_empty() {
            return Some(None);
        }
    }
    let ext = rest.strip_prefix('.')?;
    if ext.is_empty() || ext.len() > MAX_EXT_BYTES {
        return None;
    }
    Some(Some(ext))
}

fn take_digits(s: &str, max: usize) -> Option<(&str, &str)> {
    let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (digits, tail) = s.split_at(end);
    if digits.is_empty() || digits.len() > max {
        return None;
    }
    Some((digits, tail))
}

fn base32_encode(bytes: &[u8], cap: Option<usize>) -> String {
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
            if Some(out.len()) == cap {
                return out;
            }
        }
    }
    if bits > 0 {
        let index = ((acc << (5 - bits)) & 0x1f) as usize;
        out.push(SHORT_ID_ALPHABET[index] as char);
    }
    out
}

pub fn real_path(path: &Path) -> io::Result<PathBuf> {
    std::fs::canonicalize(path).map(without_verbatim_prefix)
}

#[cfg(not(windows))]
fn without_verbatim_prefix(path: PathBuf) -> PathBuf {
    path
}

#[cfg(windows)]
fn without_verbatim_prefix(path: PathBuf) -> PathBuf {
    use std::path::{Component, Prefix};
    let mut components = path.components();
    let mut plain = match components.next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::VerbatimDisk(disk) => PathBuf::from(format!("{}:\\", char::from(disk))),
            Prefix::VerbatimUNC(server, share) => {
                let mut unc = std::ffi::OsString::from("\\\\");
                unc.push(server);
                unc.push("\\");
                unc.push(share);
                PathBuf::from(unc)
            }
            _ => return path,
        },
        _ => return path,
    };
    plain.extend(components);
    plain
}

pub fn short_id(bytes: &[u8]) -> String {
    base32_encode(bytes, Some(SHORT_ID_LEN))
}

pub fn device_id_text(id: DeviceId) -> String {
    let out = base32_encode(id.as_bytes(), None);
    debug_assert_eq!(out.len(), 52);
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
    if count == 32 && bits > 0 && (acc & ((1 << bits) - 1)) != 0 {
        return None;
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

impl std::str::FromStr for RelativePath {
    type Err = PathError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        validate(value)?;
        Ok(Self(value.to_string()))
    }
}

impl TryFrom<String> for RelativePath {
    type Error = PathError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        validate(&value)?;
        Ok(Self(value))
    }
}

#[cfg(test)]
mod tests;
