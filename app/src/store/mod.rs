mod folder_ops;
mod folder_tx;
mod folders;
mod git_remotes;
mod git_repos;
mod git_stamp;
mod peers;
mod queries;
mod records;
mod schema;
mod worktree_links;

pub use folder_ops::{FileWrite, NeedRow, NeedWrite};
pub use folder_tx::FolderTx;
pub use git_stamp::KeptRules;
pub use records::resync_backoff_ms;

use crate::model::{
    Attested, DeviceId, FileInfo, FolderId, MAX_ISSUABLE_COUNTER, REPLICA_CAP, RecordError,
    ReplicaId, ReplicaRecord, UNTRUSTED_KEY_CAP, UNTRUSTED_RECORD_CAP,
};
use crate::util::hash::FileSignature;
use queries::{
    GenerationFile, connect, create_schema, hold_off_for, insert_records, meta_int, meta_u64,
    prepare_store_file, random_u64, read_generation, record_count, set_meta,
    set_meta_generation_in_tx, set_meta_in_tx, set_meta_u64, set_meta_u64_in_tx, table_exists,
    write_generation,
};
use sqlx::{Pool, Sqlite};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use thiserror::Error;
use tokio::sync::Mutex;

pub const SCHEMA_VERSION: i64 = 1;
pub const REJECTION_LOG_CAP: usize = 4096;
pub const RESYNC_BACKOFF_START_MS: i64 = 60_000;
pub const RESYNC_BACKOFF_MAX_MS: i64 = 86_400_000;
pub const RESYNC_ROW_CAP: u64 = 4096;
const KEY_FLAG_RECORDS_MISSING: i64 = 2;
const DB_FILE: &str = "data.db";
const GENERATION_FILE: &str = "generation";
const LEGACY_BAK_SUFFIX: &str = ".0.0.x.bak";
const CORRUPT_BAK_SUFFIX: &str = ".corrupt.bak";

pub trait Signer: Send + Sync {
    fn sign(&self, msg: &[u8]) -> [u8; 64];
}

#[derive(Debug, Clone, Copy)]
pub struct StoreLimits {
    pub replica_cap: u64,
    pub untrusted_key_cap: u64,
    pub untrusted_record_cap: u64,
    pub rejection_log_cap: usize,
}

impl Default for StoreLimits {
    fn default() -> Self {
        Self {
            replica_cap: REPLICA_CAP,
            untrusted_key_cap: UNTRUSTED_KEY_CAP,
            untrusted_record_cap: UNTRUSTED_RECORD_CAP,
            rejection_log_cap: REJECTION_LOG_CAP,
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct Ingested {
    pub collisions: Vec<ReplicaId>,
    pub replicas: Vec<ReplicaId>,
    pub keys: Vec<DeviceId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResyncDecision {
    Allowed,
    BackedOff { wait_ms: i64 },
    Lacks,
    Overflow,
}

#[derive(Error, Debug)]
pub enum StoreError {
    #[error("store schema version {found} is newer than this binary supports ({supported})")]
    NewerSchema { found: i64, supported: i64 },
    #[error("own replica record signature failed verification")]
    BadOwnRecord,
    #[error("replica id {0:x} is already stored with a different (device, nonce) record")]
    RecordCollision(ReplicaId),
    #[error("replica limit reached")]
    ReplicaLimit,
    #[error("authoring held off for another {ms} ms")]
    HeldOff { ms: i64 },
    #[error(transparent)]
    Sql(#[from] sqlx::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Encoding(#[from] postcard::Error),
    #[error("authoring counter reached the poison floor; no further counters can be issued")]
    CounterExhausted,
    #[error("entropy source unavailable")]
    Entropy,
}

pub struct VerifiedRecord {
    record: ReplicaRecord,
    replica_id: ReplicaId,
}

impl VerifiedRecord {
    pub fn verify(record: ReplicaRecord) -> Result<Self, RecordError> {
        let replica_id = record.verify()?;
        Ok(Self { record, replica_id })
    }

    pub fn replica_id(&self) -> ReplicaId {
        self.replica_id
    }

    pub fn record(&self) -> &ReplicaRecord {
        &self.record
    }
}

impl Attested for VerifiedRecord {
    fn attested(&self) -> &ReplicaRecord {
        &self.record
    }
}

pub struct Store {
    pool: Pool<Sqlite>,
    device: DeviceId,
    signer: Arc<dyn Signer>,
    replica: Mutex<Option<ReplicaId>>,
    counter: AtomicU64,
    records_id: AtomicU64,
    records_id_lock: Mutex<()>,
    generation: u64,
    opened_at_ms: i64,
    hold_off_ms: i64,
    limits: StoreLimits,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store")
            .field("records_id", &self.records_id.load(Ordering::Relaxed))
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

impl Store {
    pub async fn open(
        data_dir: &Path,
        device: DeviceId,
        signer: Arc<dyn Signer>,
        now_ms: i64,
        limits: StoreLimits,
    ) -> Result<Store, StoreError> {
        let db_path = data_dir.join(DB_FILE);
        prepare_store_file(&db_path).await?;

        let pool = connect(&db_path).await?;

        if table_exists(&pool, "meta").await?
            && let Some(found) = meta_int(&pool, "schema_version").await?
            && found > SCHEMA_VERSION
        {
            pool.close().await;
            return Err(StoreError::NewerSchema {
                found,
                supported: SCHEMA_VERSION,
            });
        }

        create_schema(&pool).await?;
        set_meta(&pool, "schema_version", SCHEMA_VERSION).await?;

        let store_gen = meta_u64(&pool, "generation").await?.unwrap_or(0);
        let file_gen = match read_generation(&data_dir.join(GENERATION_FILE)).await? {
            GenerationFile::Value(value) => value,
            GenerationFile::Missing => store_gen,
            GenerationFile::Unparseable => store_gen.saturating_add(1),
        };
        let stored_records_id = meta_u64(&pool, "records_id").await?.unwrap_or(0);
        let rotate = file_gen > store_gen || stored_records_id == 0;
        let records_id = if rotate {
            random_u64().ok_or(StoreError::Entropy)?
        } else {
            stored_records_id
        };
        let generation = store_gen.max(file_gen).saturating_add(1);
        let unclean = meta_int(&pool, "unclean_opens").await?.unwrap_or(0) + 1;
        let hold_off_ms = hold_off_for(unclean);

        write_generation(&data_dir.join(GENERATION_FILE), generation).await?;

        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        set_meta_in_tx(&mut tx, "unclean_opens", unclean).await?;
        set_meta_generation_in_tx(&mut tx, generation).await?;
        set_meta_u64_in_tx(&mut tx, "records_id", records_id).await?;
        tx.commit().await?;

        Ok(Store {
            pool,
            device,
            signer,
            replica: Mutex::new(None),
            counter: AtomicU64::new(1),
            records_id: AtomicU64::new(records_id),
            records_id_lock: Mutex::new(()),
            generation,
            opened_at_ms: now_ms,
            hold_off_ms,
            limits,
        })
    }

    pub fn records_id(&self) -> u64 {
        self.records_id.load(Ordering::Relaxed)
    }

    pub async fn rotate_records_id(&self) -> Result<u64, StoreError> {
        let records_id = random_u64().ok_or(StoreError::Entropy)?;
        let _guard = self.records_id_lock.lock().await;
        set_meta_u64(&self.pool, "records_id", records_id).await?;
        self.records_id.store(records_id, Ordering::Relaxed);
        Ok(records_id)
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn authoring_hold_off(&self) -> i64 {
        self.hold_off_ms
    }

    pub async fn issued_max(&self) -> Option<u64> {
        if self.replica.lock().await.is_none() {
            return None;
        }
        Some(self.counter.load(Ordering::Relaxed) - 1)
    }

    pub async fn mark_healthy(&self) -> Result<(), StoreError> {
        set_meta(&self.pool, "unclean_opens", 0).await?;
        Ok(())
    }

    pub async fn shutdown_clean(&self) -> Result<(), StoreError> {
        self.mark_healthy().await
    }

    pub async fn author_counter(&self, now_ms: i64) -> Result<u64, StoreError> {
        let mut slot = self.replica.lock().await;
        if slot.is_none() {
            create_replica(self, &mut slot, now_ms).await?;
        }
        let next = self.counter.load(Ordering::SeqCst);
        if next > MAX_ISSUABLE_COUNTER {
            return Err(StoreError::CounterExhausted);
        }
        self.counter.store(next + 1, Ordering::SeqCst);
        Ok(next)
    }

    pub async fn replica(&self) -> Option<ReplicaId> {
        *self.replica.lock().await
    }

    #[cfg(test)]
    pub async fn test_exec(&self, sql: &'static str, binds: &[&[u8]]) -> u64 {
        let mut q = sqlx::query(sql);
        for b in binds {
            q = q.bind(b.to_vec());
        }
        q.execute(&self.pool)
            .await
            .expect("test store exec")
            .rows_affected()
    }

    #[cfg(test)]
    pub async fn test_count(&self, sql: &'static str, binds: &[&[u8]]) -> i64 {
        let mut q = sqlx::query_scalar(sql);
        for b in binds {
            q = q.bind(b.to_vec());
        }
        q.fetch_one(&self.pool).await.expect("test store count")
    }

    pub async fn close(&self) {
        self.pool.close().await;
    }

    #[cfg(all(test, unix))]
    pub(crate) fn test_pool(&self) -> &Pool<Sqlite> {
        &self.pool
    }
}

pub struct DeviceSeen {
    pub device: DeviceId,
    pub last_seen_ms: Option<i64>,
    pub last_addr: Option<String>,
    pub tailscale_id: Option<String>,
}

#[derive(Clone)]
pub struct FolderRow {
    pub folder_id: FolderId,
    pub name: String,
    pub adoption_id: u128,
    pub index_id: u64,
    pub max_seq: u64,
    pub generation: u64,
    pub root_dev: u64,
    pub restore_pending: bool,
    pub rejections_overflow: bool,
    pub state: String,
}

pub struct FileRow {
    pub file: FileInfo,
    pub ignored: bool,
    pub tombstoned_at: Option<i64>,
    pub local_sig: Option<FileSignature>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FolderCounts {
    pub items: u64,
    pub needs: u64,
    pub pending: u64,
    pub errors: u64,
}

async fn create_replica(
    store: &Store,
    slot: &mut Option<ReplicaId>,
    now_ms: i64,
) -> Result<(), StoreError> {
    let hold_off_until = store.opened_at_ms + store.hold_off_ms;
    if now_ms < hold_off_until {
        return Err(StoreError::HeldOff {
            ms: hold_off_until - now_ms,
        });
    }
    let own_records = record_count(&store.pool, &store.device).await?;
    if own_records >= store.limits.replica_cap {
        return Err(StoreError::ReplicaLimit);
    }
    let mut last_collision: Option<ReplicaId> = None;
    for _ in 0..3 {
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce).map_err(|_| StoreError::Entropy)?;
        let mut record = ReplicaRecord {
            device: store.device,
            nonce,
            sig: [0u8; 64],
        };
        record.sig = store.signer.sign(&record.signing_message());
        let verified = VerifiedRecord::verify(record).map_err(|_| StoreError::BadOwnRecord)?;
        let collisions = insert_records(&store.pool, std::slice::from_ref(&verified)).await?;
        if let Some(&id) = collisions.first() {
            last_collision = Some(id);
        } else {
            *slot = Some(verified.replica_id());
            return Ok(());
        }
    }
    Err(StoreError::RecordCollision(
        last_collision.unwrap_or_default(),
    ))
}

#[cfg(test)]
mod tests;
