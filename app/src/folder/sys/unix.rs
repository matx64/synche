use super::{ExecError, StatInfo, time_ns};
use std::ffi::{CStr, OsStr, OsString};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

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

pub fn changed_at(meta: &std::fs::Metadata) -> Option<std::time::SystemTime> {
    use std::os::unix::fs::MetadataExt;
    let since_epoch = std::time::Duration::new(
        meta.ctime().try_into().ok()?,
        meta.ctime_nsec().try_into().ok()?,
    );
    std::time::SystemTime::UNIX_EPOCH.checked_add(since_epoch)
}

pub fn fsync_dir(path: &Path) -> io::Result<()> {
    let file = std::fs::File::open(path)?;
    file.sync_all()
}

pub fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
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

#[cfg(target_os = "linux")]
fn apply_mode_via_proc(fd: libc::c_int, mode: u32) -> bool {
    let proc_path = format!("/proc/self/fd/{fd}\0");
    unsafe {
        libc::chmod(
            proc_path.as_ptr() as *const libc::c_char,
            mode as libc::mode_t,
        ) == 0
    }
}

#[cfg(target_os = "macos")]
fn dev_and_mode(stat: &libc::stat) -> (u64, u32) {
    (stat.st_dev as u64, u32::from(stat.st_mode))
}

#[cfg(not(target_os = "macos"))]
fn dev_and_mode(stat: &libc::stat) -> (u64, u32) {
    (stat.st_dev, stat.st_mode)
}

fn info_of_stat(stat: &libc::stat) -> StatInfo {
    let (dev, mode) = dev_and_mode(stat);
    StatInfo {
        dev,
        ino: stat.st_ino,
        size: stat.st_size as u64,
        mtime_ns: time_ns(stat.st_mtime, stat.st_mtime_nsec),
        ctime_ns: time_ns(stat.st_ctime, stat.st_ctime_nsec),
        mode,
    }
}

fn stat_fd(fd: libc::c_int) -> io::Result<StatInfo> {
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut stat) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info_of_stat(&stat))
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
    #[cfg(target_os = "macos")]
    {
        let staged_c = cstr(staged)?;
        let target_c = cstr(target)?;
        if unsafe { libc::renamex_np(staged_c.as_ptr(), target_c.as_ptr(), libc::RENAME_EXCL) } == 0
        {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::ENOTSUP) {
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
}

pub struct DirHandle {
    fd: libc::c_int,
}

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
            return Ok(Some(info_of_stat(&stat)));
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

impl Drop for DirHandle {
    fn drop(&mut self) {
        unsafe { libc::close(self.fd) };
    }
}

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

fn child_cstr(name: &OsStr) -> io::Result<std::ffi::CString> {
    std::ffi::CString::new(name.as_encoded_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "name contains a NUL byte"))
}
