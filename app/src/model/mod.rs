use crate::util::hash::ContentHash;
pub use crate::util::paths::DeviceId;
use crate::util::paths::RelativePath;
use blake3::Hasher;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use thiserror::Error;

pub type FolderId = u128;
pub type ReplicaId = u64;

pub const MAX_AXES: usize = 16_384;
pub const WARN_AXES: usize = 8192;
pub const POISON_FLOOR: u64 = (1u64 << 63) - (1u64 << 32);
pub const MAX_ISSUABLE_COUNTER: u64 = POISON_FLOOR - 1;
pub const REPLICA_CAP: u64 = 65_536;
pub const UNTRUSTED_KEY_CAP: u64 = 1024;
pub const UNTRUSTED_RECORD_CAP: u64 = 262_144;
pub const REPLICA_MESSAGE_PREFIX: &[u8] = b"synche-replica-v1";

#[derive(Debug, Error, PartialEq, Eq, Clone)]
pub enum RecordError {
    #[error("replica record signature is invalid")]
    BadSignature,
    #[error("replica id {0:x} already admitted with a different record")]
    Collision(ReplicaId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplicaRecord {
    pub device: DeviceId,
    pub nonce: [u8; 16],
    pub sig: [u8; 64],
}

impl Serialize for ReplicaRecord {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct;
        let mut s = serializer.serialize_struct("ReplicaRecord", 3)?;
        s.serialize_field("device", &self.device)?;
        s.serialize_field("nonce", &self.nonce.as_slice())?;
        s.serialize_field("sig", &self.sig.as_slice())?;
        s.end()
    }
}

impl<'de> Deserialize<'de> for ReplicaRecord {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Wire {
            device: DeviceId,
            nonce: Vec<u8>,
            sig: Vec<u8>,
        }
        let wire = Wire::deserialize(deserializer)?;
        Ok(Self {
            device: wire.device,
            nonce: wire
                .nonce
                .try_into()
                .map_err(|_| serde::de::Error::custom("nonce must be 16 bytes"))?,
            sig: wire
                .sig
                .try_into()
                .map_err(|_| serde::de::Error::custom("sig must be 64 bytes"))?,
        })
    }
}

impl ReplicaRecord {
    pub fn replica_id(&self) -> ReplicaId {
        let mut hasher = Hasher::new();
        hasher.update(self.device.as_bytes());
        hasher.update(&self.nonce);
        let hash = hasher.finalize();
        let mut out = [0u8; 8];
        out.copy_from_slice(&hash.as_bytes()[..8]);
        u64::from_be_bytes(out)
    }

    pub fn signing_message(&self) -> Vec<u8> {
        let mut msg = Vec::with_capacity(REPLICA_MESSAGE_PREFIX.len() + 48);
        msg.extend_from_slice(REPLICA_MESSAGE_PREFIX);
        msg.extend_from_slice(self.device.as_bytes());
        msg.extend_from_slice(&self.nonce);
        msg
    }

    pub fn sign(key: &SigningKey, nonce: [u8; 16]) -> Self {
        let record = Self {
            device: DeviceId::from_bytes(key.verifying_key().to_bytes()),
            nonce,
            sig: [0u8; 64],
        };
        let mut signed = record;
        signed.sig = key.sign(&record.signing_message()).to_bytes();
        signed
    }

    pub fn verify(&self) -> Result<ReplicaId, RecordError> {
        let key = VerifyingKey::from_bytes(self.device.as_bytes())
            .map_err(|_| RecordError::BadSignature)?;
        let sig = Signature::from_bytes(&self.sig);
        key.verify_strict(&self.signing_message(), &sig)
            .map_err(|_| RecordError::BadSignature)?;
        Ok(self.replica_id())
    }
}

pub trait Attested {
    fn attested(&self) -> &ReplicaRecord;
}

#[derive(Debug, Default, Clone)]
pub struct Records {
    map: BTreeMap<ReplicaId, ReplicaRecord>,
}

impl Records {
    pub fn admit(&mut self, record: ReplicaRecord) -> Result<ReplicaId, RecordError> {
        let id = record.replica_id();
        if self.holds(id, &record)? {
            return Ok(id);
        }
        record.verify()?;
        self.map.insert(id, record);
        Ok(id)
    }

    pub fn admit_attested(&mut self, attested: &impl Attested) -> Result<ReplicaId, RecordError> {
        let record = *attested.attested();
        let id = record.replica_id();
        if !self.holds(id, &record)? {
            self.map.insert(id, record);
        }
        Ok(id)
    }

    fn holds(&self, id: ReplicaId, record: &ReplicaRecord) -> Result<bool, RecordError> {
        match self.map.get(&id) {
            None => Ok(false),
            Some(held) if held.device == record.device && held.nonce == record.nonce => Ok(true),
            Some(_) => Err(RecordError::Collision(id)),
        }
    }

    pub fn get(&self, id: ReplicaId) -> Option<&ReplicaRecord> {
        self.map.get(&id)
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

#[derive(Debug, Error, PartialEq, Eq, Clone, Copy)]
#[error("version vector would exceed {MAX_AXES} axes")]
pub struct VersionFull;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Version(BTreeMap<ReplicaId, u64>);

impl Version {
    pub fn get(&self, replica: ReplicaId) -> Option<u64> {
        self.0.get(&replica).copied()
    }

    pub fn axes(&self) -> usize {
        self.0.len()
    }

    pub fn over_cap(&self) -> bool {
        self.axes() > MAX_AXES
    }

    fn capped(self) -> Result<Version, VersionFull> {
        if self.over_cap() {
            return Err(VersionFull);
        }
        Ok(self)
    }

    pub fn iter(&self) -> impl Iterator<Item = (ReplicaId, u64)> + '_ {
        self.0.iter().map(|(k, v)| (*k, *v))
    }

    pub fn pointwise_max(&self, other: &Version) -> Result<Version, VersionFull> {
        let mut out = self.0.clone();
        for (axis, counter) in &other.0 {
            let slot = out.entry(*axis).or_insert(0);
            if *counter > *slot {
                *slot = *counter;
            }
        }
        Version(out).capped()
    }

    pub fn author(&self, replica: ReplicaId, counter_next: u64) -> Result<Version, VersionFull> {
        let mut out = self.0.clone();
        let previous = out.get(&replica).copied().unwrap_or(0);
        out.insert(replica, counter_next.max(previous + 1));
        Version(out).capped()
    }

    pub fn has_room_for(&self, replica: Option<ReplicaId>) -> bool {
        self.0.len() < MAX_AXES || replica.is_some_and(|replica| self.0.contains_key(&replica))
    }

    pub fn has_poisoned_counter(&self) -> bool {
        self.0.values().any(|c| *c >= POISON_FLOOR)
    }

    pub fn to_pairs(&self) -> Vec<(ReplicaId, u64)> {
        self.0.iter().map(|(k, v)| (*k, *v)).collect()
    }

    pub fn from_pairs(pairs: Vec<(ReplicaId, u64)>) -> Self {
        Version(pairs.into_iter().collect())
    }

    pub fn compare(&self, other: &Version) -> Cmp {
        let mut lt = false;
        let mut gt = false;
        for axis in self.0.keys().chain(other.0.keys()) {
            let a = self.0.get(axis).copied().unwrap_or(0);
            let b = other.0.get(axis).copied().unwrap_or(0);
            if a < b {
                lt = true;
            }
            if a > b {
                gt = true;
            }
        }
        match (lt, gt) {
            (true, false) => Cmp::Dominated,
            (false, true) => Cmp::Dominates,
            _ => Cmp::Concurrent,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cmp {
    Equal,
    Dominates,
    Dominated,
    Concurrent,
}

#[derive(Debug, Error, PartialEq, Eq, Clone)]
pub enum PeerReject {
    #[error("version counter in poison band")]
    Poisoned,
    #[error("version has more than {MAX_AXES} axes")]
    TooManyAxes,
    #[error("axis {0:x} has no replica record")]
    MissingRecord(ReplicaId),
    #[error("axis {0:x} author key is not accepted")]
    UntrustedKey(ReplicaId),
    #[error("own-axis claim above the issued maximum")]
    OwnAxisClaim,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    File,
    Dir,
    Symlink,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileInfo {
    pub path: RelativePath,
    pub kind: Kind,
    pub size: u64,
    pub mtime_ns: i64,
    pub executable: bool,
    pub hash: Option<ContentHash>,
    pub symlink_target: Option<String>,
    pub deleted: bool,
    pub version: Version,
    pub modified_by: DeviceId,
    pub seq: u64,
}

impl FileInfo {
    pub fn content_equal(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.hash == other.hash
            && self.deleted == other.deleted
            && self.symlink_target == other.symlink_target
            && self.executable == other.executable
    }

    pub fn compare(&self, other: &Self) -> Cmp {
        if self.content_equal(other) {
            return Cmp::Equal;
        }
        self.version.compare(&other.version)
    }

    pub fn check_peer(
        &self,
        current_replica: ReplicaId,
        issued_max: Option<u64>,
        records: &Records,
        key_accepted: impl Fn(&DeviceId) -> bool,
    ) -> Result<(), PeerReject> {
        if self.version.has_poisoned_counter() {
            return Err(PeerReject::Poisoned);
        }
        if self.version.over_cap() {
            return Err(PeerReject::TooManyAxes);
        }
        for axis in self.version.0.keys() {
            let record = records.get(*axis).ok_or(PeerReject::MissingRecord(*axis))?;
            if !key_accepted(&record.device) {
                return Err(PeerReject::UntrustedKey(*axis));
            }
        }
        let issued = issued_max.unwrap_or(0);
        if let Some(counter) = self.version.get(current_replica)
            && counter > issued
        {
            return Err(PeerReject::OwnAxisClaim);
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Apply {
    Unchanged,
    Row(FileInfo),
    Conflict {
        row: FileInfo,
        copy: Option<FileInfo>,
    },
}

pub fn merge(local: &FileInfo, other: &FileInfo) -> Result<Apply, VersionFull> {
    Ok(match local.compare(other) {
        Cmp::Equal => match merge_equal(local, other)? {
            None => Apply::Unchanged,
            Some(row) => Apply::Row(row),
        },
        Cmp::Dominates => Apply::Unchanged,
        Cmp::Dominated => Apply::Row(accept_dominates(local, other)?),
        Cmp::Concurrent => {
            let (winner, loser) = winner(local, other);
            let copy = conflict_copy_loser(winner, loser);
            let mut row = winner.clone();
            row.version = local.version.pointwise_max(&other.version)?;
            Apply::Conflict {
                row,
                copy: copy.cloned(),
            }
        }
    })
}

pub fn merge_equal(local: &FileInfo, other: &FileInfo) -> Result<Option<FileInfo>, VersionFull> {
    let mut row = local.clone();
    row.version = local.version.pointwise_max(&other.version)?;
    if (other.mtime_ns, &other.modified_by) > (local.mtime_ns, &local.modified_by) {
        row.mtime_ns = other.mtime_ns;
        row.modified_by = other.modified_by;
    }
    Ok((row != *local).then_some(row))
}

pub fn accept_dominates(local: &FileInfo, remote: &FileInfo) -> Result<FileInfo, VersionFull> {
    let mut row = remote.clone();
    row.version = local.version.pointwise_max(&remote.version)?;
    Ok(row)
}

pub fn winner<'a>(a: &'a FileInfo, b: &'a FileInfo) -> (&'a FileInfo, &'a FileInfo) {
    if a.deleted != b.deleted {
        return if a.deleted { (b, a) } else { (a, b) };
    }
    if (a.kind == Kind::Dir) != (b.kind == Kind::Dir) {
        return if a.kind == Kind::Dir { (a, b) } else { (b, a) };
    }
    if winner_key(a) >= winner_key(b) {
        (a, b)
    } else {
        (b, a)
    }
}

fn winner_key(row: &FileInfo) -> (i64, [u8; 32], [u8; 32], u8) {
    (
        row.mtime_ns,
        *row.modified_by.as_bytes(),
        row.hash.unwrap_or([0u8; 32]),
        u8::from(row.executable),
    )
}

pub fn conflict_copy_loser<'a>(winner: &'a FileInfo, loser: &'a FileInfo) -> Option<&'a FileInfo> {
    if loser.deleted || loser.hash.is_none() {
        return None;
    }
    let only_exec_differs = winner.kind == loser.kind
        && winner.hash == loser.hash
        && winner.symlink_target == loser.symlink_target;
    if only_exec_differs { None } else { Some(loser) }
}

#[cfg(test)]
mod tests;
