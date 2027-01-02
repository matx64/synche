use crate::identity::{MAX_VOUCHES, Vouch};
use crate::model::{FileInfo, ReplicaRecord};
use crate::util::paths::{MAX_COMPONENT_BYTES, MAX_PATH_BYTES};
use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u16 = 2;
pub const CAP_GIT: u64 = 1 << 0;

pub const MAX_NAME_BYTES: usize = 64;
pub const MAX_APP_VERSION_BYTES: usize = 64;
pub const MAX_NAME_HINT_BYTES: usize = 255;
pub const MAX_SYMLINK_TARGET_BYTES: usize = crate::util::paths::MAX_PATH_BYTES;
pub const MAX_RECORDS_PER_FRAME: usize = 8192;
pub const REPLICAS_FRAME_BYTES: usize = 1024 * 1024;
pub const FOLDERS_SPLIT_BYTES: usize = 512 * 1024;
pub const MAX_REF_NAME_BYTES: usize = 4096;
pub const MAX_WORKTREES: usize = 256;
pub const MAX_WORKTREE_MARKS: usize = 2 * MAX_WORKTREES;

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
    pub worktree: bool,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ObjectFormat {
    Sha1,
    Sha256,
}

impl ObjectFormat {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "sha1" => Some(Self::Sha1),
            "sha256" => Some(Self::Sha256),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Sha1 => "sha1",
            Self::Sha256 => "sha256",
        }
    }

    pub fn is_oid(self, oid: &str) -> bool {
        let len = match self {
            Self::Sha1 => 40,
            Self::Sha256 => 64,
        };
        oid.len() == len && oid.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Head {
    Branch(String, String),
    Detached(String),
    Unborn(String),
}

impl Head {
    fn validate(&self, format: ObjectFormat) -> Result<(), &'static str> {
        let (name, oid) = match self {
            Head::Branch(name, oid) => (Some(name), Some(oid)),
            Head::Detached(oid) => (None, Some(oid)),
            Head::Unborn(name) => (Some(name), None),
        };
        if let Some(name) = name
            && (name.len() > MAX_REF_NAME_BYTES || !valid_ref_name(name))
        {
            return Err("head name");
        }
        if oid.is_some_and(|oid| !format.is_oid(oid)) {
            return Err("head oid");
        }
        Ok(())
    }
}

fn valid_ref_name(name: &str) -> bool {
    !name.is_empty()
        && name != "@"
        && !name.starts_with(['-', '.', '/'])
        && !name.ends_with(".lock")
        && !name.ends_with('.')
        && !name.ends_with('/')
        && !name.contains("..")
        && !name.contains("//")
        && !name.contains("@{")
        && !name
            .split('/')
            .any(|component| component.starts_with('.') || component.ends_with(".lock"))
        && !name.bytes().any(|byte| {
            byte < 0x20
                || byte == 0x7f
                || byte == b' '
                || matches!(byte, b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\')
        })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeInfo {
    pub path: String,
    pub head: Head,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeMark {
    pub path: String,
    pub counter: u64,
    pub removed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkedWorktree {
    pub folder_id: crate::model::FolderId,
    pub name: String,
    pub head: Head,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoState {
    pub folder_id: crate::model::FolderId,
    pub repo: String,
    pub object_format: ObjectFormat,
    pub head: Head,
    pub head_stamp: (u64, crate::model::DeviceId),
    pub worktrees: Vec<WorktreeInfo>,
    pub refs: [u8; 32],
    pub marks: Vec<WorktreeMark>,
    pub linked: Vec<LinkedWorktree>,
    pub unlinked: Vec<crate::model::FolderId>,
}

impl RepoState {
    pub fn validate(&self) -> Result<(), &'static str> {
        validate_repo_path(&self.repo)?;
        self.head.validate(self.object_format)?;
        if self.head_stamp.0 >= i64::MAX as u64 {
            return Err("head stamp");
        }
        if self.worktrees.len() > MAX_WORKTREES {
            return Err("worktrees");
        }
        for worktree in &self.worktrees {
            validate_repo_path(&worktree.path)?;
            worktree.head.validate(self.object_format)?;
        }
        let removed = self.marks.iter().filter(|mark| mark.removed).count();
        if self.marks.len() > MAX_WORKTREE_MARKS || removed > MAX_WORKTREES {
            return Err("worktree marks");
        }
        for mark in &self.marks {
            validate_repo_path(&mark.path)?;
            if mark.counter >= i64::MAX as u64 {
                return Err("worktree mark");
            }
        }
        if self.linked.len() > MAX_WORKTREES || self.unlinked.len() > MAX_WORKTREES {
            return Err("linked worktrees");
        }
        for linked in &self.linked {
            if linked.name.len() > MAX_NAME_HINT_BYTES {
                return Err("linked worktree name");
            }
            linked.head.validate(self.object_format)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GitService {
    UploadPack,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitOpen {
    pub folder_id: crate::model::FolderId,
    pub repo: String,
    pub service: GitService,
}

impl GitOpen {
    pub fn decode(payload: &[u8]) -> Result<Self, crate::net::codec::CodecError> {
        use crate::net::codec::{CodecError, TAG_GIT_OPEN};
        let open = decode_inner::<Self>(TAG_GIT_OPEN, payload)?;
        validate_repo_path(&open.repo).map_err(CodecError::FieldCap)?;
        Ok(open)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GitReply {
    Accepted,
    NotARepo,
    Unshared,
    Busy,
}

fn validate_repo_path(path: &str) -> Result<(), &'static str> {
    if path.len() > MAX_PATH_BYTES
        || path
            .split('/')
            .any(|component| component.len() > MAX_COMPONENT_BYTES)
    {
        return Err("repo path");
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlMsg {
    Hello(Hello),
    Replicas(Replicas),
    Folders(Folders),
    Index(IndexBatch),
    IndexUpdate(IndexBatch),
    RepoState(RepoState),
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
            ControlMsg::RepoState(_) => TAG_REPO_STATE,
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
            TAG_REPO_STATE => ControlMsg::RepoState(decode_inner::<RepoState>(tag, payload)?),
            TAG_CLOSE => ControlMsg::Close(decode_inner::<Close>(tag, payload)?),
            _ => return Err(CodecError::UnknownTag(tag)),
        };
        match &msg {
            ControlMsg::Hello(h) => h.validate().map_err(CodecError::FieldCap)?,
            ControlMsg::Replicas(r) => r.validate().map_err(CodecError::FieldCap)?,
            ControlMsg::Index(b) | ControlMsg::IndexUpdate(b) => {
                b.validate().map_err(CodecError::FieldCap)?
            }
            ControlMsg::RepoState(r) => r.validate().map_err(CodecError::FieldCap)?,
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
        Ok(())
    }
}
