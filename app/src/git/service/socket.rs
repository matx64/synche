use super::helper::{ACCEPTED, REFUSED};
use super::pipe::proxy;
use crate::model::{DeviceId, FolderId};
use crate::net::codec::{self, TAG_GIT_OPEN, TAG_GIT_REPLY};
use crate::net::link::{BoxRecv, BoxSend, Link};
use crate::net::messages::{GitOpen, GitReply, GitService};
use crate::net::transfer::STREAM_GIT;
use crate::util::paths::device_id_text;
use std::io;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::time::{sleep, timeout};

const SCHEME: &str = "synche://";
const MAX_URL_BYTES: usize = 8192;
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);
const BUSY_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_secs(1),
];

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Target {
    pub device: String,
    pub folder_id: FolderId,
    pub repo: String,
}

pub(super) fn url(device: &DeviceId, folder_id: FolderId, repo: &str) -> String {
    format!("{SCHEME}{}/{folder_id:x}/{repo}", device_id_text(*device))
}

fn parse_url(url: &str) -> Option<Target> {
    let (device, rest) = url.strip_prefix(SCHEME)?.split_once('/')?;
    let (folder, repo) = rest.split_once('/')?;
    Some(Target {
        device: device.to_string(),
        folder_id: FolderId::from_str_radix(folder, 16).ok()?,
        repo: repo.to_string(),
    })
}

pub(super) fn bind(path: &Path) -> io::Result<UnixListener> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
    }
    if std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_socket()) {
        std::fs::remove_file(path)?;
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

pub(super) async fn read_target(stream: &mut UnixStream) -> io::Result<Target> {
    let length = stream.read_u32_le().await? as usize;
    if length > MAX_URL_BYTES {
        return Err(io::Error::other("url is too long"));
    }
    let mut bytes = vec![0u8; length];
    stream.read_exact(&mut bytes).await?;
    std::str::from_utf8(&bytes)
        .ok()
        .and_then(parse_url)
        .ok_or_else(|| io::Error::other("not a synche url"))
}

pub(super) async fn refuse(mut stream: UnixStream, reason: &str) -> io::Result<()> {
    stream.write_u8(REFUSED).await?;
    stream.write_all(reason.as_bytes()).await?;
    stream.shutdown().await
}

pub(super) async fn open_remote(
    link: &dyn Link,
    target: &Target,
) -> io::Result<(BoxSend, BoxRecv)> {
    let request = GitOpen {
        folder_id: target.folder_id,
        repo: target.repo.clone(),
        service: GitService::UploadPack,
    };
    let payload = codec::encode(TAG_GIT_OPEN, &request).map_err(io::Error::other)?;
    let mut delays = BUSY_RETRY_DELAYS.iter();
    loop {
        let (mut tx, mut rx) = link.open_bi().await?;
        tx.write_all(&[STREAM_GIT]).await?;
        codec::write_frame(&mut tx, TAG_GIT_OPEN, &payload)
            .await
            .map_err(io::Error::other)?;
        let (tag, reply) = timeout(REPLY_TIMEOUT, codec::read_frame(&mut rx))
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
            .map_err(io::Error::other)?;
        if tag != TAG_GIT_REPLY {
            return Err(io::Error::other("peer answered with an unexpected message"));
        }
        match postcard::from_bytes::<GitReply>(&reply).map_err(io::Error::other)? {
            GitReply::Accepted => return Ok((tx, rx)),
            GitReply::NotARepo => {
                return Err(io::Error::other("the peer has no repository at this path"));
            }
            GitReply::Unshared => {
                return Err(io::Error::other("the peer does not share this folder"));
            }
            GitReply::Busy => match delays.next() {
                Some(delay) => sleep(*delay).await,
                None => return Err(io::Error::other("the peer is busy")),
            },
        }
    }
}

pub(super) async fn relay(mut stream: UnixStream, mut tx: BoxSend, rx: BoxRecv) -> io::Result<()> {
    stream.write_u8(ACCEPTED).await?;
    let (from_helper, to_helper) = stream.into_split();
    let result = proxy(from_helper, &mut tx, rx, to_helper).await;
    if result.is_err() {
        tx.reset_stream();
    }
    result
}
