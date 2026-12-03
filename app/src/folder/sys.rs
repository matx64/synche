use crate::util::hash::FileSignature;
use std::ffi::{CStr, OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use thiserror::Error;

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
        self.mode & libc::S_IFMT == libc::S_IFDIR
    }

    pub fn is_regular(&self) -> bool {
        self.mode & libc::S_IFMT == libc::S_IFREG
    }

    pub fn is_symlink(&self) -> bool {
        self.mode & libc::S_IFMT == libc::S_IFLNK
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

pub fn sig_of_meta(meta: &std::fs::Metadata) -> StatInfo {
    use std::os::unix::fs::MetadataExt;
    StatInfo {
        dev: meta.dev(),
        ino: meta.ino(),
        size: meta.len(),
        mtime_ns: time_ns(meta.mtime(), meta.mtime_nsec()),
        ctime_ns: time_ns(meta.ctime(), meta.ctime_nsec()),
        mode: meta.mode(),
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

pub fn fsync_dir(path: &Path) -> io::Result<()> {
    let file = std::fs::File::open(path)?;
    file.sync_all()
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
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

#[derive(Debug, Error)]
pub enum ExecError {
    #[error("io error on {path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error("cannot change the exec bit of an unreadable file on this platform")]
    Unsupported,
}

#[cfg(target_os = "linux")]
const FCHMODAT2_SYSCALL: libc::c_long = 452;

fn apply_mode_on_fd(fd: libc::c_int, mode: u32) -> bool {
    unsafe { libc::fchmod(fd, mode as libc::mode_t) == 0 }
}

#[cfg(target_os = "linux")]
fn apply_mode_unreadable(fd: libc::c_int, mode: u32) -> bool {
    let empty = b"\0";
    unsafe {
        if libc::syscall(
            FCHMODAT2_SYSCALL,
            fd,
            empty.as_ptr() as *const libc::c_char,
            mode as libc::mode_t,
            libc::AT_EMPTY_PATH,
        ) == 0
        {
            return true;
        }
    }
    apply_mode_via_proc(fd, mode)
}

#[cfg(not(target_os = "linux"))]
fn apply_mode_unreadable(_fd: libc::c_int, _mode: u32) -> bool {
    false
}

fn apply_mode_via_proc(fd: libc::c_int, mode: u32) -> bool {
    let proc_path = format!("/proc/self/fd/{fd}\0");
    unsafe {
        libc::chmod(
            proc_path.as_ptr() as *const libc::c_char,
            mode as libc::mode_t,
        ) == 0
    }
}

pub fn stat_fd(fd: libc::c_int) -> io::Result<StatInfo> {
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut stat) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(StatInfo {
        dev: stat.st_dev as u64,
        ino: stat.st_ino as u64,
        size: stat.st_size as u64,
        mtime_ns: time_ns(stat.st_mtime, stat.st_mtime_nsec),
        ctime_ns: time_ns(stat.st_ctime, stat.st_ctime_nsec),
        mode: stat.st_mode,
    })
}

pub fn set_exec_bit_in_place(path: &Path, exec: bool) -> Result<StatInfo, ExecError> {
    let io_err = |e: io::Error| ExecError::Io {
        path: path.to_path_buf(),
        source: e,
    };
    let c = cstr(path).map_err(|e| ExecError::Io {
        path: path.to_path_buf(),
        source: e,
    })?;
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0,
        )
    };
    if fd >= 0 {
        let result = (|| {
            let stat = stat_fd(fd).map_err(io_err)?;
            if !stat.is_regular() {
                return Err(io_err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "not a regular file",
                )));
            }
            if !apply_mode_on_fd(fd, stat.with_exec(exec)) {
                return Err(io_err(io::Error::last_os_error()));
            }
            stat_fd(fd).map_err(io_err)
        })();
        unsafe { libc::close(fd) };
        return result;
    }
    let err = io::Error::last_os_error();
    if err.kind() != io::ErrorKind::PermissionDenied {
        return Err(io_err(err));
    }
    #[cfg(target_os = "linux")]
    {
        let fd = unsafe {
            libc::open(
                c.as_ptr(),
                libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0,
            )
        };
        if fd < 0 {
            return Err(io_err(io::Error::last_os_error()));
        }
        let result = (|| {
            let stat = stat_fd(fd).map_err(io_err)?;
            if !stat.is_regular() {
                return Err(io_err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "not a regular file",
                )));
            }
            if !apply_mode_unreadable(fd, stat.with_exec(exec)) {
                return Err(ExecError::Unsupported);
            }
            stat_fd(fd).map_err(io_err)
        })();
        unsafe { libc::close(fd) };
        result
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err(ExecError::Unsupported)
    }
}

fn cstr(path: &Path) -> io::Result<std::ffi::CString> {
    std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains a NUL byte"))
}

pub fn rename_over(staged: &Path, target: &Path) -> io::Result<()> {
    std::fs::rename(staged, target)
}

pub fn rename_noreplace(staged: &Path, target: &Path) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let staged_c = cstr(staged)?;
        let target_c = cstr(target)?;
        let rc = renameat2_call(
            libc::AT_FDCWD,
            staged_c.as_ptr(),
            libc::AT_FDCWD,
            target_c.as_ptr(),
            libc::RENAME_NOREPLACE,
        );
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        let unsupported = matches!(
            err.raw_os_error(),
            Some(libc::ENOSYS) | Some(libc::EINVAL) | Some(libc::EOPNOTSUPP)
        );
        if !unsupported {
            return Err(err);
        }
    }
    std::fs::hard_link(staged, target)?;
    std::fs::remove_file(staged)
}

#[cfg(target_os = "linux")]
fn renameat2_call(
    old_dir: libc::c_int,
    old: *const libc::c_char,
    new_dir: libc::c_int,
    new: *const libc::c_char,
    flags: libc::c_uint,
) -> libc::c_int {
    #[cfg(target_env = "musl")]
    unsafe {
        return libc::renameat2(old_dir, old, new_dir, new, flags);
    }
    #[cfg(not(target_env = "musl"))]
    unsafe {
        libc::syscall(libc::SYS_renameat2, old_dir, old, new_dir, new, flags) as libc::c_int
    }
}

pub fn exchange(staged: &Path, target: &Path) -> io::Result<()> {
    let staged_c = cstr(staged)?;
    let target_c = cstr(target)?;
    #[cfg(target_os = "linux")]
    {
        let rc = renameat2_call(
            libc::AT_FDCWD,
            staged_c.as_ptr(),
            libc::AT_FDCWD,
            target_c.as_ptr(),
            libc::RENAME_EXCHANGE,
        );
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        if unsafe { libc::renamex_np(staged_c.as_ptr(), target_c.as_ptr(), libc::RENAME_SWAP) } != 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(all(unix, not(target_os = "linux"), not(target_os = "macos")))]
    {
        let _ = (&staged_c, &target_c);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "rename exchange is not available on this platform",
        ))
    }
    #[cfg(not(unix))]
    {
        let _ = (&staged_c, &target_c);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "rename exchange is not available on this platform",
        ))
    }
}

#[cfg(unix)]
pub struct DirHandle {
    fd: libc::c_int,
}

#[cfg(unix)]
impl DirHandle {
    pub fn open_root(path: &Path) -> io::Result<DirHandle> {
        let c = cstr(path)?;
        let fd = unsafe {
            libc::open(
                c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(DirHandle { fd })
    }

    pub fn open_child(&self, name: &OsStr) -> io::Result<DirHandle> {
        let c = child_cstr(name)?;
        let fd = unsafe {
            libc::openat(
                self.fd,
                c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(DirHandle { fd })
    }

    pub fn stat(&self) -> io::Result<StatInfo> {
        stat_fd(self.fd)
    }

    pub fn stat_child(&self, name: &OsStr) -> io::Result<Option<StatInfo>> {
        let c = child_cstr(name)?;
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        let rc =
            unsafe { libc::fstatat(self.fd, c.as_ptr(), &mut stat, libc::AT_SYMLINK_NOFOLLOW) };
        if rc == 0 {
            return Ok(Some(StatInfo {
                dev: stat.st_dev as u64,
                ino: stat.st_ino as u64,
                size: stat.st_size as u64,
                mtime_ns: time_ns(stat.st_mtime, stat.st_mtime_nsec),
                ctime_ns: time_ns(stat.st_ctime, stat.st_ctime_nsec),
                mode: stat.st_mode,
            }));
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::NotFound {
            return Ok(None);
        }
        Err(err)
    }

    pub fn read_file(&self, parts: &[&OsStr]) -> io::Result<Option<Vec<u8>>> {
        let mut dir = DirHandle {
            fd: unsafe { libc::dup(self.fd) },
        };
        let (last, parents) = parts
            .split_last()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name given"))?;
        for part in parents {
            dir = match dir.open_child_opt(part)? {
                Some(dir) => dir,
                None => return Ok(None),
            };
        }
        let c = child_cstr(last)?;
        let fd = unsafe {
            libc::openat(
                dir.fd,
                c.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0,
            )
        };
        if fd < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::NotFound {
                return Ok(None);
            }
            return Err(err);
        }
        let mut file = {
            use std::os::unix::io::FromRawFd;
            unsafe { std::fs::File::from_raw_fd(fd) }
        };
        let mut out = Vec::new();
        std::io::Read::read_to_end(&mut file, &mut out)?;
        Ok(Some(out))
    }

    fn open_child_opt(&self, name: &OsStr) -> io::Result<Option<DirHandle>> {
        let c = child_cstr(name)?;
        let fd = unsafe {
            libc::openat(
                self.fd,
                c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0,
            )
        };
        if fd < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::NotFound {
                return Ok(None);
            }
            return Err(err);
        }
        Ok(Some(DirHandle { fd }))
    }

    pub fn entries(&self) -> io::Result<Vec<(OsString, Option<StatInfo>)>> {
        self.entries_with(|dir| unsafe { libc::readdir(dir) })
    }

    pub fn entries_with(
        &self,
        readdir: impl Fn(*mut libc::DIR) -> *mut libc::dirent,
    ) -> io::Result<Vec<(OsString, Option<StatInfo>)>> {
        let dup_fd = unsafe { libc::dup(self.fd) };
        if dup_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let dir = unsafe { libc::fdopendir(dup_fd) };
        if dir.is_null() {
            let err = io::Error::last_os_error();
            unsafe { libc::close(dup_fd) };
            return Err(err);
        }
        unsafe { libc::rewinddir(dir) };
        let mut names: Vec<OsString> = Vec::new();
        loop {
            clear_errno();
            let entry = readdir(dir);
            if entry.is_null() {
                let err = io::Error::last_os_error();
                if err.raw_os_error().is_some_and(|code| code != 0) {
                    unsafe { libc::closedir(dir) };
                    return Err(err);
                }
                break;
            }
            let entry = unsafe { &*entry };
            let name = unsafe { CStr::from_ptr(entry.d_name.as_ptr()) };
            let name = OsStr::from_bytes(name.to_bytes());
            if name == "." || name == ".." {
                continue;
            }
            names.push(name.to_os_string());
        }
        unsafe { libc::closedir(dir) };
        names.sort_unstable();
        let mut out = Vec::with_capacity(names.len());
        for name in names {
            let stat = self.stat_child(&name)?;
            out.push((name, stat));
        }
        Ok(out)
    }

    pub fn create_dir(&self, name: &OsStr) -> io::Result<()> {
        let c = child_cstr(name)?;
        if unsafe { libc::mkdirat(self.fd, c.as_ptr(), 0o777) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(unix)]
impl Drop for DirHandle {
    fn drop(&mut self) {
        unsafe { libc::close(self.fd) };
    }
}

#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;

#[cfg(any(target_os = "linux", target_os = "android"))]
fn clear_errno() {
    unsafe { *libc::__errno_location() = 0 };
}

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
fn clear_errno() {
    unsafe { *libc::__error() = 0 };
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd"
)))]
fn clear_errno() {}

#[cfg(unix)]
fn child_cstr(name: &OsStr) -> io::Result<std::ffi::CString> {
    std::ffi::CString::new(name.as_encoded_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "name contains a NUL byte"))
}

#[cfg(not(unix))]
pub struct DirHandle;

#[cfg(not(unix))]
impl DirHandle {
    pub fn open_root(_path: &Path) -> io::Result<DirHandle> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "unix only"))
    }
}
