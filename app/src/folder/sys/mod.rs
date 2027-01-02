#[cfg(unix)]
mod unix;
#[cfg(not(unix))]
mod windows;

#[cfg(unix)]
pub use unix::DirHandle;
#[cfg(not(unix))]
pub use windows::DirHandle;
#[cfg(not(unix))]
pub(crate) use windows::open_file_nofollow;

use crate::util::hash::FileSignature;
use std::io;
use std::path::{Path, PathBuf};
use thiserror::Error;

const S_IFMT: u32 = 0o170000;
const S_IFDIR: u32 = 0o040000;
const S_IFREG: u32 = 0o100000;
const S_IFLNK: u32 = 0o120000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatInfo {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
    pub mode: u32,
}

impl StatInfo {
    pub fn sig(&self) -> FileSignature {
        FileSignature {
            dev: self.dev,
            ino: self.ino,
            size: self.size,
            mtime_ns: self.mtime_ns,
            ctime_ns: self.ctime_ns,
        }
    }

    pub fn is_dir(&self) -> bool {
        self.mode & S_IFMT == S_IFDIR
    }

    pub fn is_regular(&self) -> bool {
        self.mode & S_IFMT == S_IFREG
    }

    pub fn is_symlink(&self) -> bool {
        self.mode & S_IFMT == S_IFLNK
    }

    pub fn executable(&self) -> bool {
        self.mode & 0o111 != 0
    }

    pub fn with_exec(&self, exec: bool) -> u32 {
        if exec {
            self.mode | 0o111
        } else {
            self.mode & !0o111
        }
    }
}

pub fn stat_executable(stat: &StatInfo, stored: bool) -> bool {
    #[cfg(unix)]
    {
        let _ = stored;
        stat.executable()
    }
    #[cfg(not(unix))]
    {
        let _ = stat;
        stored
    }
}

pub fn sig_of_meta(meta: &std::fs::Metadata) -> StatInfo {
    #[cfg(unix)]
    {
        unix::sig_of_meta(meta)
    }
    #[cfg(not(unix))]
    {
        windows::sig_of_meta(meta)
    }
}

fn time_ns(secs: i64, nanos: i64) -> i64 {
    secs.checked_mul(1_000_000_000)
        .and_then(|v| v.checked_add(nanos))
        .unwrap_or(if secs < 0 { i64::MIN } else { i64::MAX })
}

pub fn lstat(path: &Path) -> io::Result<StatInfo> {
    let meta = std::fs::symlink_metadata(path)?;
    Ok(sig_of_meta(&meta))
}

pub fn arrived_at(path: &Path) -> Option<std::time::SystemTime> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    #[cfg(unix)]
    let changed = unix::changed_at(&meta)?;
    #[cfg(not(unix))]
    let changed = windows::changed_at(path)?;
    Some(
        meta.created()
            .map_or(changed, |created| created.max(changed)),
    )
}

pub fn fsync_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        unix::fsync_dir(path)
    }
    #[cfg(not(unix))]
    {
        windows::fsync_dir(path)
    }
}

pub fn system_time_from_ns(ns: i64) -> std::time::SystemTime {
    if ns >= 0 {
        std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_nanos(ns as u64)
    } else {
        std::time::SystemTime::UNIX_EPOCH - std::time::Duration::from_nanos(ns.unsigned_abs())
    }
}

pub fn set_mtime(path: &Path, mtime_ns: i64) -> io::Result<()> {
    let file = std::fs::OpenOptions::new().write(true).open(path)?;
    let times = std::fs::FileTimes::new().set_modified(system_time_from_ns(mtime_ns));
    file.set_times(times)
}

pub fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        unix::set_mode(path, mode)
    }
    #[cfg(not(unix))]
    {
        windows::set_mode(path, mode)
    }
}

#[derive(Debug, Error)]
pub enum ExecError {
    #[error("io error on {path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error("cannot change the exec bit of an unreadable file on this platform")]
    Unsupported,
}

pub fn set_exec_bit_in_place(path: &Path, exec: bool) -> Result<StatInfo, ExecError> {
    #[cfg(unix)]
    {
        unix::set_exec_bit_in_place(path, exec)
    }
    #[cfg(not(unix))]
    {
        windows::set_exec_bit_in_place(path, exec)
    }
}

pub fn rename_over(staged: &Path, target: &Path) -> io::Result<()> {
    std::fs::rename(staged, target)
}

pub fn rename_noreplace(staged: &Path, target: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        unix::rename_noreplace(staged, target)
    }
    #[cfg(not(unix))]
    {
        windows::rename_noreplace(staged, target)
    }
}

pub fn exchange(staged: &Path, target: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        unix::exchange(staged, target)
    }
    #[cfg(not(unix))]
    {
        windows::exchange(staged, target)
    }
}
