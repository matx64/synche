use crate::model::DeviceId;
use crate::store::{Store, StoreError};
use std::collections::HashSet;

const MAX_REMOTE_NAME_BYTES: usize = 64;
const RESERVED: [&str; 2] = ["origin", "upstream"];
const FALLBACK: &str = "device";

pub fn sanitize(device_name: &str) -> String {
    let mut name: String = device_name
        .chars()
        .map(|c| match c {
            ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\' | '/' => '-',
            c if c.is_control() => '-',
            c => c,
        })
        .collect();
    name = name.replace("@{", "-");
    while name.contains("..") {
        name = name.replace("..", ".");
    }
    name = name.trim_start_matches(['.', '-']).to_string();
    let mut end = name.len().min(MAX_REMOTE_NAME_BYTES);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    name.truncate(end);
    loop {
        let trimmed = name.trim_end_matches(['.', '-']);
        let trimmed = trimmed.strip_suffix(".lock").unwrap_or(trimmed);
        if trimmed.len() == name.len() {
            break;
        }
        name.truncate(trimmed.len());
    }
    if name.is_empty() || name == "@" {
        return FALLBACK.to_string();
    }
    name
}

pub fn unique(base: &str, taken: &[String]) -> String {
    let taken: HashSet<String> = taken
        .iter()
        .map(String::as_str)
        .chain(RESERVED)
        .map(str::to_lowercase)
        .collect();
    let mut name = base.to_string();
    let mut suffix = 1u32;
    while taken.contains(&name.to_lowercase()) {
        suffix += 1;
        name = format!("{base}-{suffix}");
    }
    name
}

pub async fn remote_name(
    store: &Store,
    device: &DeviceId,
    device_name: &str,
) -> Result<String, StoreError> {
    let base = sanitize(device_name);
    store
        .git_remote_name(device, move |taken| unique(&base, taken))
        .await
}
