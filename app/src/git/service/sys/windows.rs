use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use tokio::io::AsyncReadExt;
use tokio::process::Child;

pub(in crate::git::service) use tokio::net::TcpStream as Stream;

pub const HELPER_FILE: &str = "git-remote-synche.exe";
const KEY_BYTES: usize = 32;

pub(in crate::git::service) struct Listener(tokio::net::TcpListener);

pub(in crate::git::service) struct Endpoint {
    address: OsString,
    key: blake3::Hash,
}

impl Listener {
    pub(in crate::git::service) fn bind(_: &Path) -> io::Result<(Self, Endpoint)> {
        let mut key = [0u8; KEY_BYTES];
        getrandom::fill(&mut key).map_err(io::Error::other)?;
        let key = blake3::Hash::from_bytes(key);
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let address = format!("{}#{}", listener.local_addr()?, key.to_hex()).into();
        let listener = tokio::net::TcpListener::from_std(listener)?;
        Ok((Self(listener), Endpoint { address, key }))
    }

    pub(in crate::git::service) async fn accept(&self) -> io::Result<Stream> {
        let (stream, _) = self.0.accept().await?;
        let _ = stream.set_nodelay(true);
        Ok(stream)
    }
}

impl Endpoint {
    pub(in crate::git::service) fn address(&self) -> &OsStr {
        &self.address
    }

    pub(in crate::git::service) async fn admit(&self, stream: &mut Stream) -> io::Result<()> {
        let mut key = [0u8; KEY_BYTES];
        stream.read_exact(&mut key).await?;
        if blake3::Hash::from_bytes(key) == self.key {
            Ok(())
        } else {
            Err(io::Error::other("the caller does not hold the helper key"))
        }
    }

    pub(in crate::git::service) fn close(&self) {}
}

pub(in crate::git::service) fn connect(address: &OsStr) -> io::Result<std::net::TcpStream> {
    let invalid = || io::Error::other("the helper address is not valid");
    let (address, key) = address
        .to_str()
        .and_then(|address| address.split_once('#'))
        .ok_or_else(invalid)?;
    let address: SocketAddr = address.parse().map_err(|_| invalid())?;
    let key = blake3::Hash::from_hex(key).map_err(|_| invalid())?;
    let mut stream = std::net::TcpStream::connect(address)?;
    stream.set_nodelay(true)?;
    stream.write_all(key.as_bytes())?;
    Ok(stream)
}

pub(in crate::git::service) async fn terminate(child: &mut Child) {
    let _ = child.kill().await;
}

pub fn socket_path(data_dir: &Path) -> PathBuf {
    data_dir.to_path_buf()
}

pub fn install_helper(bin_dir: &Path, target: &Path) -> io::Result<()> {
    std::fs::create_dir_all(bin_dir)?;
    for entry in std::fs::read_dir(bin_dir)?.flatten() {
        let name = entry.file_name();
        if name.to_str().is_some_and(|name| {
            name.strip_prefix(HELPER_FILE)
                .is_some_and(|rest| rest.starts_with('.'))
        }) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    let helper = bin_dir.join(HELPER_FILE);
    let signature = |path: &Path| {
        let meta = std::fs::metadata(path)?;
        Ok::<_, io::Error>((meta.len(), meta.modified()?))
    };
    let wanted = signature(target)?;
    if signature(&helper).is_ok_and(|current| current == wanted) {
        return Ok(());
    }
    let staged = bin_dir.join(format!("{HELPER_FILE}.{}", std::process::id()));
    std::fs::copy(target, &staged)?;
    std::fs::rename(&staged, &helper)
        .or_else(|_| {
            let running = bin_dir.join(format!("{HELPER_FILE}.{}.old", std::process::id()));
            std::fs::rename(&helper, running)?;
            std::fs::rename(&staged, &helper)
        })
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&staged);
        })
}

pub fn current_binary() -> io::Result<PathBuf> {
    std::env::current_exe()
}
