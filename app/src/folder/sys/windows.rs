use super::{ExecError, S_IFDIR, S_IFLNK, S_IFREG, StatInfo, time_ns};
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};

const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

pub(crate) fn open_file_nofollow(path: &Path) -> io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    if file.metadata()?.file_type().is_symlink() {
        return Err(io::Error::other("refusing to open a symlink"));
    }
    Ok(file)
}

pub fn sig_of_meta(meta: &std::fs::Metadata) -> StatInfo {
    let mode = if meta.is_dir() {
        S_IFDIR | 0o755
    } else if meta.is_symlink() {
        S_IFLNK | 0o777
    } else {
        S_IFREG | 0o644
    };
    let mtime = mtime_ns_of(meta);
    StatInfo {
        dev: 0,
        ino: 0,
        size: meta.len(),
        mtime_ns: mtime,
        ctime_ns: mtime,
        mode,
    }
}

pub fn changed_at(path: &Path) -> Option<std::time::SystemTime> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_BASIC_INFO, FileBasicInfo, GetFileInformationByHandleEx,
    };
    const TICKS_TO_UNIX_EPOCH: i64 = 116_444_736_000_000_000;
    let file = open_file_nofollow(path).ok()?;
    let mut info = FILE_BASIC_INFO::default();
    let read = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileBasicInfo,
            (&raw mut info).cast(),
            size_of::<FILE_BASIC_INFO>() as u32,
        )
    };
    let ticks = u64::try_from(info.ChangeTime.checked_sub(TICKS_TO_UNIX_EPOCH)?).ok()?;
    let since_epoch =
        std::time::Duration::new(ticks / 10_000_000, (ticks % 10_000_000) as u32 * 100);
    (read != 0)
        .then(|| std::time::SystemTime::UNIX_EPOCH.checked_add(since_epoch))
        .flatten()
}

fn mtime_ns_of(meta: &std::fs::Metadata) -> i64 {
    match meta.modified() {
        Ok(time) => match time.duration_since(std::time::SystemTime::UNIX_EPOCH) {
            Ok(past) => time_ns(past.as_secs() as i64, past.subsec_nanos() as i64),
            Err(past) => {
                let past = past.duration();
                time_ns(-(past.as_secs() as i64), -(past.subsec_nanos() as i64))
            }
        },
        Err(_) => 0,
    }
}

pub fn fsync_dir(_path: &Path) -> io::Result<()> {
    Ok(())
}

pub fn set_mode(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

pub fn set_exec_bit_in_place(path: &Path, _exec: bool) -> Result<StatInfo, ExecError> {
    super::lstat(path).map_err(|source| ExecError::Io {
        path: path.to_path_buf(),
        source,
    })
}

pub fn rename_noreplace(staged: &Path, target: &Path) -> io::Result<()> {
    match std::fs::hard_link(staged, target) {
        Ok(()) => std::fs::remove_file(staged),
        Err(e)
            if e.kind() == io::ErrorKind::Unsupported
                || matches!(e.raw_os_error(), Some(1) | Some(50)) =>
        {
            if std::fs::symlink_metadata(target).is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "target exists",
                ));
            }
            std::fs::rename(staged, target)
        }
        Err(e) => Err(e),
    }
}

pub fn exchange(_staged: &Path, _target: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "rename exchange is not available on this platform",
    ))
}

pub struct DirHandle {
    root: PathBuf,
}

impl DirHandle {
    pub fn open_root(path: &Path) -> io::Result<DirHandle> {
        dir_handle(path)
    }

    pub fn open_child(&self, name: &OsStr) -> io::Result<DirHandle> {
        dir_handle(&self.root.join(name))
    }

    pub fn stat(&self) -> io::Result<StatInfo> {
        super::lstat(&self.root)
    }

    pub fn stat_child(&self, name: &OsStr) -> io::Result<Option<StatInfo>> {
        match std::fs::symlink_metadata(self.root.join(name)) {
            Ok(meta) => Ok(Some(sig_of_meta(&meta))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn read_file(&self, parts: &[&OsStr]) -> io::Result<Option<Vec<u8>>> {
        let (last, parents) = parts
            .split_last()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name given"))?;
        let mut dir = self.root.clone();
        for part in parents {
            dir = match std::fs::symlink_metadata(dir.join(part)) {
                Ok(meta) if meta.is_dir() => dir.join(part),
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::NotADirectory,
                        "not a directory",
                    ));
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e),
            };
        }
        match open_file_nofollow(&dir.join(last)) {
            Ok(mut file) => {
                let mut out = Vec::new();
                std::io::Read::read_to_end(&mut file, &mut out)?;
                Ok(Some(out))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn entries(&self) -> io::Result<Vec<(OsString, Option<StatInfo>)>> {
        let mut names: Vec<OsString> = Vec::new();
        for entry in std::fs::read_dir(&self.root)? {
            names.push(entry?.file_name());
        }
        names.sort_unstable();
        let mut out = Vec::with_capacity(names.len());
        for name in names {
            let stat = self.stat_child(&name)?;
            out.push((name, stat));
        }
        Ok(out)
    }

    pub fn create_dir(&self, name: &OsStr) -> io::Result<()> {
        std::fs::create_dir(self.root.join(name))
    }
}

fn dir_handle(path: &Path) -> io::Result<DirHandle> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(DirHandle {
            root: path.to_path_buf(),
        }),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "not a directory",
        )),
        Err(e) => Err(e),
    }
}
