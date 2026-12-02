use crate::identity::{MAX_VOUCHES, Vouch};
use crate::model::{FileInfo, MAX_AXES, ReplicaRecord};
use crate::util::paths::MAX_PATH_BYTES;
use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u16 = 1;
pub const CAP_GIT: u64 = 1 << 0;

pub const MAX_NAME_BYTES: usize = 64;
pub const MAX_APP_VERSION_BYTES: usize = 64;
pub const MAX_NAME_HINT_BYTES: usize = 255;
pub const MAX_SYMLINK_TARGET_BYTES: usize = crate::util::paths::MAX_PATH_BYTES;
pub const MAX_RECORDS_PER_FRAME: usize = 8192;
pub const REPLICAS_FRAME_BYTES: usize = 1024 * 1024;
pub const FOLDERS_SPLIT_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub protocol: u16,
    pub app_version: String,
    pub device_name: String,
    pub capabilities: u64,
    pub instance: [u8; 16],
    pub replicas_have: Option<(u64, u64)>,
}

impl Hello {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.device_name.len() > MAX_NAME_BYTES {
            return Err("device_name");
        }
        if self.app_version.len() > MAX_APP_VERSION_BYTES {
            return Err("app_version");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Replicas {
    pub records_id: u64,
    pub records: Vec<ReplicaRecord>,
    pub last_rseq: u64,
}

impl Replicas {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.records.len() > MAX_RECORDS_PER_FRAME {
            return Err("records");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Folders {
    pub folders: Vec<FolderState>,
    pub more: bool,
    pub partial: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderState {
    pub folder_id: crate::model::FolderId,
    pub shared: bool,
    pub name_hint: String,
    pub index_id: u64,
    pub max_seq: u64,
    pub progress: Option<(u64, u64)>,
    pub vouches: Vec<Vouch>,
    pub epoch: u64,
    pub restart: bool,
    pub paused: bool,
}

impl FolderState {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.name_hint.len() > MAX_NAME_HINT_BYTES {
            return Err("name_hint");
        }
        if self.vouches.len() > MAX_VOUCHES {
            return Err("vouches");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexBatch {
    pub folder_id: crate::model::FolderId,
    pub index_id: u64,
    pub files: Vec<FileInfo>,
    pub last_seq: u64,
    pub epoch: u64,
}

impl IndexBatch {
    pub fn validate(&self) -> Result<(), &'static str> {
        for file in &self.files {
            file.validate_wire()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub folder_id: crate::model::FolderId,
    pub hash: crate::util::hash::ContentHash,
    pub offset: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Response {
    Ok { size: u64 },
    NotAvailable,
    Unshared,
    Busy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Close {
    Normal,
    NotTrusted,
    PairingPending,
    Duplicate,
    DuplicateIdentity,
    ProtocolError,
    Shutdown,
    Resync,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlMsg {
    Hello(Hello),
    Replicas(Replicas),
    Folders(Folders),
    Index(IndexBatch),
    IndexUpdate(IndexBatch),
    Close(Close),
}

impl ControlMsg {
    pub fn tag(&self) -> u8 {
        use crate::net::codec::*;
        match self {
            ControlMsg::Hello(_) => TAG_HELLO,
            ControlMsg::Replicas(_) => TAG_REPLICAS,
            ControlMsg::Folders(_) => TAG_FOLDERS,
            ControlMsg::Index(_) => TAG_INDEX,
            ControlMsg::IndexUpdate(_) => TAG_INDEX_UPDATE,
            ControlMsg::Close(_) => TAG_CLOSE,
        }
    }

    pub fn decode(tag: u8, payload: &[u8]) -> Result<ControlMsg, crate::net::codec::CodecError> {
        use crate::net::codec::*;
        let msg = match tag {
            TAG_HELLO => ControlMsg::Hello(decode_inner::<Hello>(tag, payload)?),
            TAG_REPLICAS => ControlMsg::Replicas(decode_inner::<Replicas>(tag, payload)?),
            TAG_FOLDERS => {
                let folders: Folders = decode_inner::<Folders>(tag, payload)?;
                for entry in &folders.folders {
                    entry.validate().map_err(CodecError::FieldCap)?;
                }
                ControlMsg::Folders(folders)
            }
            TAG_INDEX => ControlMsg::Index(decode_inner::<IndexBatch>(tag, payload)?),
            TAG_INDEX_UPDATE => ControlMsg::IndexUpdate(decode_inner::<IndexBatch>(tag, payload)?),
            TAG_CLOSE => ControlMsg::Close(decode_inner::<Close>(tag, payload)?),
            _ => return Err(CodecError::UnknownTag(tag)),
        };
        match &msg {
            ControlMsg::Hello(h) => h.validate().map_err(CodecError::FieldCap)?,
            ControlMsg::Replicas(r) => r.validate().map_err(CodecError::FieldCap)?,
            ControlMsg::Index(b) | ControlMsg::IndexUpdate(b) => {
                b.validate().map_err(CodecError::FieldCap)?
            }
            _ => {}
        }
        Ok(msg)
    }
}

fn decode_inner<T: serde::de::DeserializeOwned>(
    tag: u8,
    payload: &[u8],
) -> Result<T, crate::net::codec::CodecError> {
    postcard::from_bytes(payload).map_err(|_| crate::net::codec::CodecError::Decode(tag))
}

impl FileInfo {
    pub fn validate_wire(&self) -> Result<(), &'static str> {
        if self.path.as_str().len() > MAX_PATH_BYTES {
            return Err("path");
        }
        if let Some(target) = &self.symlink_target
            && target.len() > MAX_SYMLINK_TARGET_BYTES
        {
            return Err("symlink_target");
        }
        if self.version.axes() > MAX_AXES {
            return Err("version");
        }
        Ok(())
    }
}
