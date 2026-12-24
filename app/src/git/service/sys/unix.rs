use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::Child;
use tokio::time::timeout;

pub(in crate::git::service) use tokio::net::UnixStream as Stream;

pub const HELPER_FILE: &str = "git-remote-synche";
const TERMINATE_GRACE: Duration = Duration::from_secs(5);

pub(in crate::git::service) struct Listener(tokio::net::UnixListener);

pub(in crate::git::service) struct Endpoint(PathBuf);

impl Listener {
    pub(in crate::git::service) fn bind(path: &Path) -> io::Result<(Self, Endpoint)> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
        }
        if std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_socket()) {
            std::fs::remove_file(path)?;
        }
        let listener = tokio::net::UnixListener::bind(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        Ok((Self(listener), Endpoint(path.to_path_buf())))
    }

    pub(in crate::git::service) async fn accept(&self) -> io::Result<Stream> {
        self.0.accept().await.map(|(stream, _)| stream)
    }
}

impl Endpoint {
    pub(in crate::git::service) fn address(&self) -> &OsStr {
        self.0.as_os_str()
    }

    pub(in crate::git::service) async fn admit(&self, _: &mut Stream) -> io::Result<()> {
        Ok(())
    }

    pub(in crate::git::service) fn close(&self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub(in crate::git::service) fn connect(
    address: &OsStr,
) -> io::Result<std::os::unix::net::UnixStream> {
    std::os::unix::net::UnixStream::connect(address)
}

pub(in crate::git::service) async fn terminate(child: &mut Child) {
    if let Some(pid) = child.id().and_then(|pid| libc::pid_t::try_from(pid).ok()) {
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
    }
    if timeout(TERMINATE_GRACE, child.wait()).await.is_err() {
        let _ = child.kill().await;
    }
}

pub fn socket_path(data_dir: &Path) -> PathBuf {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute() && path.is_dir());
    match runtime {
        Some(runtime) => {
            let hash = blake3::hash(data_dir.as_os_str().as_encoded_bytes()).to_hex();
            runtime.join(format!("synche/git-{}.sock", &hash[..16]))
        }
        None => data_dir.join("run/git.sock"),
    }
}

pub fn install_helper(bin_dir: &Path, target: &Path) -> io::Result<()> {
    std::fs::create_dir_all(bin_dir)?;
    let link = bin_dir.join(HELPER_FILE);
    if std::fs::read_link(&link).is_ok_and(|current| current == target) {
        return Ok(());
    }
    match std::fs::remove_file(&link) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    std::os::unix::fs::symlink(target, link)
}

pub fn current_binary() -> io::Result<PathBuf> {
    let path = std::env::current_exe()?;
    Ok(
        match path.as_os_str().as_bytes().strip_suffix(b" (deleted)") {
            Some(kept) => std::ffi::OsString::from_vec(kept.to_vec()).into(),
            None => path,
        },
    )
}
