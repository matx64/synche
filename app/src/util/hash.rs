use blake3::Hasher;
use serde::{Deserialize, Serialize};
use std::{io, path::Path, time::SystemTime};

pub const HASH_LEN: usize = 32;

pub type ContentHash = [u8; HASH_LEN];

const MAX_ATTEMPTS: usize = 3;
const CHUNK: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileSignature {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HashedFile {
    pub hash: ContentHash,
    pub sig: Option<FileSignature>,
}

pub fn hash_parts(parts: &[&[u8]]) -> ContentHash {
    let mut hasher = Hasher::new();
    for part in parts {
        hasher.update(&(part.len() as u64).to_le_bytes());
        hasher.update(part);
    }
    *hasher.finalize().as_bytes()
}

pub async fn compute_hash(path: &Path) -> io::Result<HashedFile> {
    let owned = path.to_path_buf();
    tokio::task::spawn_blocking(move || compute_hash_blocking(&owned))
        .await
        .map_err(|e| io::Error::other(e.to_string()))?
}

pub fn compute_hash_blocking(path: &Path) -> io::Result<HashedFile> {
    let mut best_effort = [0u8; HASH_LEN];
    for _ in 0..MAX_ATTEMPTS {
        let before = file_signature(path)?;
        let (hash, opened_matches) = hash_file_contents(path, &before)?;
        let after = file_signature(path)?;
        if before == after && opened_matches {
            return Ok(HashedFile {
                hash,
                sig: Some(before),
            });
        }
        best_effort = hash;
    }
    Ok(HashedFile {
        hash: best_effort,
        sig: None,
    })
}

fn hash_file_contents(path: &Path, before: &FileSignature) -> io::Result<(ContentHash, bool)> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let opened_matches = opened_signature_matches(&meta, before);
    let mut hasher = Hasher::new();
    let mut reader = std::io::BufReader::with_capacity(CHUNK, file);
    let mut buffer = vec![0u8; CHUNK];
    loop {
        let read = std::io::Read::read(&mut reader, &mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok((hasher.finalize().into(), opened_matches))
}

#[cfg(unix)]
fn opened_signature_matches(meta: &std::fs::Metadata, before: &FileSignature) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.dev() == before.dev && meta.ino() == before.ino
}

#[cfg(not(unix))]
fn opened_signature_matches(_meta: &std::fs::Metadata, _before: &FileSignature) -> bool {
    true
}

fn file_signature(path: &Path) -> io::Result<FileSignature> {
    let meta = std::fs::symlink_metadata(path)?;
    Ok(FileSignature {
        dev: meta.dev_or_zero(),
        ino: meta.ino_or_zero(),
        size: meta.len(),
        mtime_ns: mtime_ns(&meta),
        ctime_ns: meta.ctime_or_zero(),
    })
}

#[cfg(unix)]
trait MetaExt {
    fn dev_or_zero(&self) -> u64;
    fn ino_or_zero(&self) -> u64;
    fn ctime_or_zero(&self) -> i64;
}

#[cfg(unix)]
impl MetaExt for std::fs::Metadata {
    fn dev_or_zero(&self) -> u64 {
        std::os::unix::fs::MetadataExt::dev(self)
    }
    fn ino_or_zero(&self) -> u64 {
        std::os::unix::fs::MetadataExt::ino(self)
    }
    fn ctime_or_zero(&self) -> i64 {
        let secs = std::os::unix::fs::MetadataExt::ctime(self);
        let nanos = std::os::unix::fs::MetadataExt::ctime_nsec(self);
        secs.checked_mul(1_000_000_000)
            .and_then(|ns| ns.checked_add(nanos))
            .unwrap_or(if secs < 0 { i64::MIN } else { i64::MAX })
    }
}

#[cfg(not(unix))]
trait MetaExt {
    fn dev_or_zero(&self) -> u64 {
        0
    }
    fn ino_or_zero(&self) -> u64 {
        0
    }
    fn ctime_or_zero(&self) -> i64 {
        0
    }
}

#[cfg(not(unix))]
impl MetaExt for std::fs::Metadata {}

fn mtime_ns(meta: &std::fs::Metadata) -> i64 {
    match meta.modified() {
        Ok(t) => system_time_ns(t),
        Err(_) => 0,
    }
}

pub fn system_time_ns(t: SystemTime) -> i64 {
    match t.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => d.as_nanos().min(i64::MAX as u128) as i64,
        Err(e) => -(e.duration().as_nanos().min(i64::MAX as u128) as i64),
    }
}
