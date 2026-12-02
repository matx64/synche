use std::io;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const TAG_HELLO: u8 = 1;
pub const TAG_FOLDERS: u8 = 2;
pub const TAG_REPLICAS: u8 = 3;
pub const TAG_INDEX: u8 = 4;
pub const TAG_INDEX_UPDATE: u8 = 5;
pub const TAG_REPO_STATE: u8 = 6;
pub const TAG_CLOSE: u8 = 7;
pub const TAG_REQUEST: u8 = 16;
pub const TAG_RESPONSE: u8 = 17;
pub const TAG_GIT_OPEN: u8 = 18;
pub const TAG_GIT_REPLY: u8 = 19;

const KIB: usize = 1024;
const MIB: usize = 1024 * 1024;

pub const FRAME_HEADER_LEN: usize = 5;

pub fn tag_cap(tag: u8) -> Option<usize> {
    match tag {
        TAG_HELLO => Some(4 * KIB),
        TAG_FOLDERS => Some(MIB),
        TAG_REPLICAS => Some(MIB),
        TAG_INDEX => Some(2 * MIB),
        TAG_INDEX_UPDATE => Some(2 * MIB),
        TAG_REPO_STATE => Some(256 * KIB),
        TAG_CLOSE => Some(KIB),
        TAG_REQUEST => Some(KIB),
        TAG_RESPONSE => Some(KIB),
        TAG_GIT_OPEN => Some(8 * KIB),
        TAG_GIT_REPLY => Some(KIB),
        _ => None,
    }
}

#[derive(Debug, Error)]
pub enum CodecError {
    #[error("tag {0} is not a known message tag")]
    UnknownTag(u8),
    #[error("frame length {len} exceeds the {cap} byte cap for tag {tag}")]
    TooLarge { tag: u8, len: u32, cap: usize },
    #[error("field {0} exceeds its cap")]
    FieldCap(&'static str),
    #[error("payload does not decode as the message for tag {0}")]
    Decode(u8),
    #[error("stream ended mid-frame")]
    UnexpectedEof,
    #[error("payload exceeds the cap for tag {0}")]
    EncodeTooLarge(u8),
    #[error(transparent)]
    Io(#[from] io::Error),
}

pub fn encode_frame(tag: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
    frame.push(tag);
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(payload);
    frame
}

pub async fn read_frame<R: AsyncRead + Unpin>(rx: &mut R) -> Result<(u8, Vec<u8>), CodecError> {
    let mut header = [0u8; FRAME_HEADER_LEN];
    match rx.read_exact(&mut header).await {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
            return Err(CodecError::UnexpectedEof);
        }
        Err(e) => return Err(e.into()),
    }
    let tag = header[0];
    let len = u32::from_le_bytes([header[1], header[2], header[3], header[4]]);
    let Some(cap) = tag_cap(tag) else {
        return Err(CodecError::UnknownTag(tag));
    };
    if len as usize > cap {
        return Err(CodecError::TooLarge { tag, len, cap });
    }
    let mut payload = vec![0u8; len as usize];
    match rx.read_exact(&mut payload).await {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
            return Err(CodecError::UnexpectedEof);
        }
        Err(e) => return Err(e.into()),
    }
    Ok((tag, payload))
}

pub async fn write_frame<W: AsyncWrite + Unpin>(
    tx: &mut W,
    tag: u8,
    payload: &[u8],
) -> Result<(), CodecError> {
    let cap = tag_cap(tag).ok_or(CodecError::UnknownTag(tag))?;
    if payload.len() > cap {
        return Err(CodecError::EncodeTooLarge(tag));
    }
    let len = u32::try_from(payload.len())
        .map_err(|_| CodecError::EncodeTooLarge(tag))?
        .to_le_bytes();
    let mut header = [0u8; FRAME_HEADER_LEN];
    header[0] = tag;
    header[1..].copy_from_slice(&len);
    tx.write_all(&header).await?;
    tx.write_all(payload).await?;
    tx.flush().await?;
    Ok(())
}

pub fn encode<T: serde::Serialize>(tag: u8, msg: &T) -> Result<Vec<u8>, CodecError> {
    let payload = postcard::to_allocvec(msg).map_err(|_| CodecError::EncodeTooLarge(tag))?;
    let cap = tag_cap(tag).ok_or(CodecError::UnknownTag(tag))?;
    if payload.len() > cap {
        return Err(CodecError::EncodeTooLarge(tag));
    }
    Ok(payload)
}
