mod schema;

use crate::model::{
    DeviceId, FileInfo, FolderId, Kind, REPLICA_CAP, RecordError, ReplicaId, ReplicaRecord, Version,
};
use crate::util::hash::FileSignature;
use crate::util::paths::RelativePath;
use sqlx::{
    Pool, Row, Sqlite, SqlitePool, Transaction,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqliteRow, SqliteSynchronous},
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use thiserror::Error;
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;

pub const SCHEMA_VERSION: i64 = 1;

const DB_FILE: &str = "data.db";
const GENERATION_FILE: &str = "generation";
const LEGACY_BAK_SUFFIX: &str = ".0.0.x.bak";
const CORRUPT_BAK_SUFFIX: &str = ".corrupt.bak";
const UNCLEAN_THRESHOLD: i64 = 3;
const HOLD_OFF_BASE_MS: i64 = 60_000;
const HOLD_OFF_MAX_MS: i64 = 3_600_000;

pub trait Signer: Send + Sync {
    fn sign(&self, msg: &[u8]) -> [u8; 64];
}

#[derive(Debug, Clone, Copy)]
pub struct StoreLimits {
    pub replica_cap: u64,
}

impl Default for StoreLimits {
    fn default() -> Self {
        Self {
            replica_cap: REPLICA_CAP,
        }
    }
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

pub struct Store {
    pool: Pool<Sqlite>,
    device: DeviceId,
    signer: Arc<dyn Signer>,
    replica: Mutex<Option<ReplicaId>>,
    counter: AtomicU64,
    records_id: AtomicU64,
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

        let store_gen = meta_u64(&pool, "generation").await?.unwrap_or(0) as i64;
        let file_gen = read_generation(&data_dir.join(GENERATION_FILE))
            .await?
            .unwrap_or(store_gen as u64);
        let stored_records_id = meta_u64(&pool, "records_id").await?.unwrap_or(0);
        let rotate = file_gen > store_gen as u64 || stored_records_id == 0;
        let records_id = if rotate {
            random_u64().ok_or(StoreError::Entropy)?
        } else {
            stored_records_id
        };
        let generation = (store_gen.max(file_gen as i64) + 1) as u64;
        let unclean = meta_int(&pool, "unclean_opens").await?.unwrap_or(0) + 1;
        let hold_off_ms = hold_off_for(unclean);

        write_generation(&data_dir.join(GENERATION_FILE), generation).await?;

        let mut tx = pool.begin().await?;
        set_meta_in_tx(&mut tx, "unclean_opens", unclean).await?;
        set_meta_u64_in_tx(&mut tx, "generation", generation).await?;
        set_meta_u64_in_tx(&mut tx, "records_id", records_id).await?;
        tx.commit().await?;

        Ok(Store {
            pool,
            device,
            signer,
            replica: Mutex::new(None),
            counter: AtomicU64::new(1),
            records_id: AtomicU64::new(records_id),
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
        Ok(self.counter.fetch_add(1, Ordering::Relaxed))
    }

    pub async fn replica(&self) -> Option<ReplicaId> {
        *self.replica.lock().await
    }

    pub async fn insert_records(&self, records: &[VerifiedRecord]) -> Result<(), StoreError> {
        insert_records(&self.pool, records).await
    }

    pub async fn record(&self, replica_id: ReplicaId) -> Result<Option<ReplicaRecord>, StoreError> {
        let row = sqlx::query("SELECT device, nonce, sig FROM replicas WHERE replica = ?")
            .bind(replica_id as i64)
            .fetch_optional(&self.pool)
            .await?;
        match row {
            None => Ok(None),
            Some(row) => Ok(Some(replica_record_from_row(&row)?)),
        }
    }

    pub async fn record_count(&self, device: &DeviceId) -> Result<u64, StoreError> {
        record_count(&self.pool, device).await
    }

    pub async fn all_records(&self) -> Result<Vec<ReplicaRecord>, StoreError> {
        let rows = sqlx::query("SELECT device, nonce, sig FROM replicas ORDER BY rseq")
            .fetch_all(&self.pool)
            .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push(replica_record_from_row(&row)?);
        }
        Ok(out)
    }

    pub async fn set_replicas_have(
        &self,
        device: &DeviceId,
        records_id: u64,
        rseq: u64,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO replicas_have (device, records_id, rseq) VALUES (?, ?, ?)
             ON CONFLICT(device) DO UPDATE SET records_id = excluded.records_id, rseq = excluded.rseq",
        )
        .bind(device.as_bytes().as_slice())
        .bind(records_id as i64)
        .bind(rseq as i64)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn replicas_have(&self, device: &DeviceId) -> Result<Option<(u64, u64)>, StoreError> {
        let row = sqlx::query("SELECT records_id, rseq FROM replicas_have WHERE device = ?")
            .bind(device.as_bytes().as_slice())
            .fetch_optional(&self.pool)
            .await?;
        match row {
            None => Ok(None),
            Some(row) => Ok(Some((
                row.try_get::<i64, _>("records_id")? as u64,
                row.try_get::<i64, _>("rseq")? as u64,
            ))),
        }
    }

    pub async fn mark_records_sent(
        &self,
        device: &DeviceId,
        records_id: u64,
        rseq: u64,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO records_sent (device, records_id, rseq) VALUES (?, ?, ?)
             ON CONFLICT(device) DO UPDATE SET
                records_id = excluded.records_id,
                rseq = CASE WHEN records_sent.records_id = excluded.records_id
                    THEN MAX(records_sent.rseq, excluded.rseq)
                    ELSE excluded.rseq END",
        )
        .bind(device.as_bytes().as_slice())
        .bind(records_id as i64)
        .bind(rseq as i64)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn records_sent(&self, device: &DeviceId) -> Result<Option<(u64, u64)>, StoreError> {
        let row = sqlx::query("SELECT records_id, rseq FROM records_sent WHERE device = ?")
            .bind(device.as_bytes().as_slice())
            .fetch_optional(&self.pool)
            .await?;
        match row {
            None => Ok(None),
            Some(row) => Ok(Some((
                row.try_get::<i64, _>("records_id")? as u64,
                row.try_get::<i64, _>("rseq")? as u64,
            ))),
        }
    }

    pub async fn mark_index_sent(
        &self,
        folder_id: FolderId,
        device: &DeviceId,
        index_id: u64,
        seq: u64,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO index_sent (folder_id, device, index_id, seq) VALUES (?, ?, ?, ?)
             ON CONFLICT(folder_id, device) DO UPDATE SET
                index_id = excluded.index_id,
                seq = CASE WHEN index_sent.index_id = excluded.index_id
                    THEN MAX(index_sent.seq, excluded.seq)
                    ELSE excluded.seq END",
        )
        .bind(folder_to_blob(folder_id).as_slice())
        .bind(device.as_bytes().as_slice())
        .bind(index_id as i64)
        .bind(seq as i64)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn index_sent(
        &self,
        folder_id: FolderId,
        device: &DeviceId,
    ) -> Result<Option<(u64, u64)>, StoreError> {
        let row =
            sqlx::query("SELECT index_id, seq FROM index_sent WHERE folder_id = ? AND device = ?")
                .bind(folder_to_blob(folder_id).as_slice())
                .bind(device.as_bytes().as_slice())
                .fetch_optional(&self.pool)
                .await?;
        match row {
            None => Ok(None),
            Some(row) => Ok(Some((
                row.try_get::<i64, _>("index_id")? as u64,
                row.try_get::<i64, _>("seq")? as u64,
            ))),
        }
    }

    pub async fn upsert_folder(&self, row: &FolderRow) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO folders (folder_id, name, adoption_id, index_id, max_seq, generation, root_dev,
                                  restore_pending, rejections_overflow, state)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(folder_id) DO UPDATE SET
                name = excluded.name,
                adoption_id = excluded.adoption_id,
                index_id = excluded.index_id,
                max_seq = MAX(folders.max_seq, excluded.max_seq),
                generation = MAX(folders.generation, excluded.generation),
                root_dev = excluded.root_dev,
                restore_pending = excluded.restore_pending,
                rejections_overflow = excluded.rejections_overflow,
                state = excluded.state",
        )
        .bind(folder_to_blob(row.folder_id).as_slice())
        .bind(&row.name)
        .bind(u128_to_blob(row.adoption_id).as_slice())
        .bind(row.index_id as i64)
        .bind(row.max_seq as i64)
        .bind(row.generation as i64)
        .bind(row.root_dev as i64)
        .bind(row.restore_pending)
        .bind(row.rejections_overflow)
        .bind(&row.state)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn folder_max_seq(&self, folder_id: FolderId) -> Result<Option<u64>, StoreError> {
        let row = sqlx::query("SELECT max_seq FROM folders WHERE folder_id = ?")
            .bind(folder_to_blob(folder_id).as_slice())
            .fetch_optional(&self.pool)
            .await?;
        match row {
            None => Ok(None),
            Some(row) => Ok(Some(row.try_get::<i64, _>("max_seq")? as u64)),
        }
    }

    pub async fn put_file(
        &self,
        folder_id: FolderId,
        file: &FileInfo,
        local_sig: Option<FileSignature>,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let version = postcard::to_allocvec(&file.version.to_pairs())?;
        let local_sig = match local_sig {
            Some(sig) => Some(postcard::to_allocvec(&sig)?),
            None => None,
        };
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "INSERT INTO files (folder_id, path, kind, size, mtime_ns, executable, hash,
                                symlink_target, deleted, version, modified_by, seq, local_sig,
                                ignored, tombstoned_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0, CASE WHEN ? THEN ? ELSE NULL END)
             ON CONFLICT(folder_id, path) DO UPDATE SET
                kind = excluded.kind,
                size = excluded.size,
                mtime_ns = excluded.mtime_ns,
                executable = excluded.executable,
                hash = excluded.hash,
                symlink_target = excluded.symlink_target,
                deleted = excluded.deleted,
                version = excluded.version,
                modified_by = excluded.modified_by,
                seq = excluded.seq,
                local_sig = excluded.local_sig,
                tombstoned_at = CASE WHEN excluded.deleted != 0
                    THEN COALESCE(files.tombstoned_at, excluded.tombstoned_at)
                    ELSE NULL END",
        )
        .bind(folder_to_blob(folder_id).as_slice())
        .bind(file.path.as_str())
        .bind(kind_to_int(file.kind))
        .bind(file.size as i64)
        .bind(file.mtime_ns)
        .bind(file.executable)
        .bind(file.hash.as_ref().map(|h| h.as_slice()))
        .bind(file.symlink_target.as_deref())
        .bind(file.deleted)
        .bind(version.as_slice())
        .bind(file.modified_by.as_bytes().as_slice())
        .bind(file.seq as i64)
        .bind(local_sig.as_deref())
        .bind(file.deleted)
        .bind(now_ms)
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE folders SET max_seq = MAX(max_seq, ?) WHERE folder_id = ?")
            .bind(file.seq as i64)
            .bind(folder_to_blob(folder_id).as_slice())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn get_file(
        &self,
        folder_id: FolderId,
        path: &RelativePath,
    ) -> Result<Option<FileRow>, StoreError> {
        let row = sqlx::query(
            "SELECT path, kind, size, mtime_ns, executable, hash, symlink_target, deleted,
                    version, modified_by, seq, local_sig, ignored, tombstoned_at
             FROM files WHERE folder_id = ? AND path = ?",
        )
        .bind(folder_to_blob(folder_id).as_slice())
        .bind(path.as_str())
        .fetch_optional(&self.pool)
        .await?;
        match row {
            None => Ok(None),
            Some(row) => Ok(Some(file_row_from_row(&row)?)),
        }
    }

    pub async fn gc_tombstones(&self, cutoff_ms: i64) -> Result<u64, StoreError> {
        let result = sqlx::query(
            "DELETE FROM files WHERE deleted = 1 AND tombstoned_at IS NOT NULL AND tombstoned_at < ?",
        )
        .bind(cutoff_ms)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    pub async fn close(&self) {
        self.pool.close().await;
    }
}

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
    let mut nonce = [0u8; 16];
    getrandom::fill(&mut nonce).map_err(|_| StoreError::Entropy)?;
    let mut record = ReplicaRecord {
        device: store.device,
        nonce,
        sig: [0u8; 64],
    };
    record.sig = store.signer.sign(&record.signing_message());
    let verified = VerifiedRecord::verify(record).map_err(|_| StoreError::BadOwnRecord)?;
    insert_records(&store.pool, std::slice::from_ref(&verified)).await?;
    *slot = Some(verified.replica_id());
    Ok(())
}

async fn connect(path: &Path) -> Result<Pool<Sqlite>, sqlx::Error> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Full)
        .foreign_keys(true);
    SqlitePool::connect_with(options).await
}

async fn prepare_store_file(db_path: &Path) -> Result<(), StoreError> {
    if !db_path.exists() {
        return Ok(());
    }
    let options = SqliteConnectOptions::new().filename(db_path);
    let pool = match SqlitePool::connect_with(options).await {
        Ok(pool) => pool,
        Err(e) => {
            move_store_aside(
                db_path,
                CORRUPT_BAK_SUFFIX,
                &format!("existing data.db cannot be opened ({e}); starting a fresh store"),
            )
            .await?;
            return Ok(());
        }
    };
    let probe =
        sqlx::query("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'entries'")
            .fetch_optional(&pool)
            .await;
    let is_legacy = match probe {
        Ok(row) => row.is_some(),
        Err(e) => {
            pool.close().await;
            move_store_aside(
                db_path,
                CORRUPT_BAK_SUFFIX,
                &format!("existing data.db cannot be read ({e}); starting a fresh store"),
            )
            .await?;
            return Ok(());
        }
    };
    pool.close().await;
    if !is_legacy {
        return Ok(());
    }
    move_store_aside(db_path, LEGACY_BAK_SUFFIX, "0.0.x store found").await
}

async fn move_store_aside(db_path: &Path, suffix: &str, reason: &str) -> Result<(), StoreError> {
    let bak = free_backup_path(db_path, suffix);
    tracing::warn!(
        "{}; moving {} to {}",
        reason,
        db_path.display(),
        bak.display()
    );
    std::fs::rename(db_path, &bak)?;
    for sidecar in ["-wal", "-shm"] {
        let side = PathBuf::from(format!("{}{sidecar}", db_path.display()));
        if side.exists() {
            let _ = std::fs::rename(&side, PathBuf::from(format!("{}{sidecar}", bak.display())));
        }
    }
    Ok(())
}

fn free_backup_path(path: &Path, suffix: &str) -> PathBuf {
    let first = PathBuf::from(format!("{}{suffix}", path.display()));
    if !first.exists() {
        return first;
    }
    let mut n = 1u32;
    loop {
        let candidate = PathBuf::from(format!("{}{suffix}.{n}", path.display()));
        if !candidate.exists() {
            return candidate;
        }
        n += 1;
    }
}

async fn table_exists(pool: &Pool<Sqlite>, name: &str) -> Result<bool, sqlx::Error> {
    let row = sqlx::query("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?")
        .bind(name)
        .fetch_optional(pool)
        .await?;
    Ok(row.is_some())
}

async fn create_schema(pool: &Pool<Sqlite>) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(schema::SCHEMA_SQL).execute(pool).await?;
    Ok(())
}

async fn meta_int(pool: &Pool<Sqlite>, key: &str) -> Result<Option<i64>, sqlx::Error> {
    let row = sqlx::query("SELECT value FROM meta WHERE key = ?")
        .bind(key)
        .fetch_optional(pool)
        .await?;
    match row {
        None => Ok(None),
        Some(row) => Ok(Some(row.try_get::<i64, _>("value")?)),
    }
}

async fn set_meta(pool: &Pool<Sqlite>, key: &str, value: i64) -> Result<(), StoreError> {
    let mut tx = pool.begin().await?;
    set_meta_in_tx(&mut tx, key, value).await?;
    tx.commit().await?;
    Ok(())
}

async fn set_meta_in_tx(
    tx: &mut Transaction<'_, Sqlite>,
    key: &str,
    value: i64,
) -> Result<(), StoreError> {
    sqlx::query(
        "INSERT INTO meta (key, value) VALUES (?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(key)
    .bind(value)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn meta_u64(pool: &Pool<Sqlite>, key: &str) -> Result<Option<u64>, sqlx::Error> {
    let row = sqlx::query("SELECT value FROM meta WHERE key = ?")
        .bind(key)
        .fetch_optional(pool)
        .await?;
    match row {
        None => Ok(None),
        Some(row) => {
            let bytes: Vec<u8> = row.try_get("value")?;
            Ok(Some(u64::from_le_bytes(
                bytes.try_into().map_err(|_| shape_error())?,
            )))
        }
    }
}

async fn set_meta_u64(pool: &Pool<Sqlite>, key: &str, value: u64) -> Result<(), StoreError> {
    let mut tx = pool.begin().await?;
    set_meta_u64_in_tx(&mut tx, key, value).await?;
    tx.commit().await?;
    Ok(())
}

async fn set_meta_u64_in_tx(
    tx: &mut Transaction<'_, Sqlite>,
    key: &str,
    value: u64,
) -> Result<(), StoreError> {
    sqlx::query(
        "INSERT INTO meta (key, value) VALUES (?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(key)
    .bind(value.to_le_bytes().as_slice())
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn meta_u64_in_tx(
    tx: &mut Transaction<'_, Sqlite>,
    key: &str,
) -> Result<Option<u64>, StoreError> {
    let row = sqlx::query("SELECT value FROM meta WHERE key = ?")
        .bind(key)
        .fetch_optional(&mut **tx)
        .await?;
    match row {
        None => Ok(None),
        Some(row) => {
            let bytes: Vec<u8> = row.try_get("value")?;
            Ok(Some(u64::from_le_bytes(
                bytes.try_into().map_err(|_| shape_error())?,
            )))
        }
    }
}

fn hold_off_for(unclean: i64) -> i64 {
    if unclean <= UNCLEAN_THRESHOLD {
        return 0;
    }
    let steps = (unclean - UNCLEAN_THRESHOLD - 1).clamp(0, 30) as u32;
    HOLD_OFF_BASE_MS
        .saturating_mul(1i64 << steps)
        .min(HOLD_OFF_MAX_MS)
}

async fn record_count(pool: &Pool<Sqlite>, device: &DeviceId) -> Result<u64, StoreError> {
    let row = sqlx::query("SELECT COUNT(*) AS n FROM replicas WHERE device = ?")
        .bind(device.as_bytes().as_slice())
        .fetch_one(pool)
        .await?;
    Ok(row.try_get::<i64, _>("n")? as u64)
}

async fn insert_records(pool: &Pool<Sqlite>, records: &[VerifiedRecord]) -> Result<(), StoreError> {
    let mut tx = pool.begin().await?;
    let table_max: i64 = sqlx::query("SELECT COALESCE(MAX(rseq), 0) AS max_rseq FROM replicas")
        .fetch_one(&mut *tx)
        .await?
        .try_get("max_rseq")?;
    let stored = meta_u64_in_tx(&mut tx, "rseq").await?.unwrap_or(0) as i64;
    let mut next = table_max.max(stored) + 1;
    for verified in records {
        let record = verified.record();
        let existing = sqlx::query("SELECT device, nonce FROM replicas WHERE replica = ?")
            .bind(verified.replica_id() as i64)
            .fetch_optional(&mut *tx)
            .await?;
        if let Some(row) = existing {
            let device: Vec<u8> = row.try_get("device")?;
            let nonce: Vec<u8> = row.try_get("nonce")?;
            let same = device.as_slice() == record.device.as_bytes().as_slice()
                && nonce.as_slice() == record.nonce.as_slice();
            if same {
                continue;
            }
            tracing::warn!(
                "replica id {:x} collision: stored (device, nonce) differs from the incoming record; rejected",
                verified.replica_id()
            );
            return Err(StoreError::RecordCollision(verified.replica_id()));
        }
        sqlx::query(
            "INSERT INTO replicas (replica, device, nonce, sig, rseq, last_ref)
             VALUES (?, ?, ?, ?, ?, NULL)",
        )
        .bind(record.replica_id() as i64)
        .bind(record.device.as_bytes().as_slice())
        .bind(record.nonce.as_slice())
        .bind(record.sig.as_slice())
        .bind(next)
        .execute(&mut *tx)
        .await?;
        next += 1;
    }
    set_meta_u64_in_tx(&mut tx, "rseq", (next - 1).max(0) as u64).await?;
    tx.commit().await?;
    Ok(())
}

async fn read_generation(path: &Path) -> Result<Option<u64>, std::io::Error> {
    match tokio::fs::read_to_string(path).await {
        Ok(text) => Ok(text.trim().parse::<u64>().ok()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

async fn write_generation(path: &Path, generation: u64) -> Result<(), StoreError> {
    let tmp = PathBuf::from(format!("{}.tmp", path.display()));
    {
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)
            .await?;
        file.write_all(format!("{generation}\n").as_bytes()).await?;
        file.sync_all().await?;
    }
    tokio::fs::rename(&tmp, path).await?;
    #[cfg(unix)]
    if let Some(dir) = path.parent() {
        let dir_handle = tokio::fs::File::open(dir).await?;
        dir_handle.sync_all().await?;
    }
    Ok(())
}

fn random_u64() -> Option<u64> {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).ok()?;
    let value = u64::from_le_bytes(bytes);
    Some(if value == 0 { 1 } else { value })
}

fn folder_to_blob(folder_id: FolderId) -> Vec<u8> {
    folder_id.to_le_bytes().to_vec()
}

fn u128_to_blob(value: u128) -> Vec<u8> {
    value.to_le_bytes().to_vec()
}

fn kind_to_int(kind: Kind) -> u8 {
    match kind {
        Kind::File => 0,
        Kind::Dir => 1,
        Kind::Symlink => 2,
    }
}

fn kind_from_int(value: i64) -> Option<Kind> {
    match value {
        0 => Some(Kind::File),
        1 => Some(Kind::Dir),
        2 => Some(Kind::Symlink),
        _ => None,
    }
}

fn shape_error() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "stored column shape does not match the schema",
    )
}

fn replica_record_from_row(row: &SqliteRow) -> Result<ReplicaRecord, StoreError> {
    let device: Vec<u8> = row.try_get("device")?;
    let nonce: Vec<u8> = row.try_get("nonce")?;
    let sig: Vec<u8> = row.try_get("sig")?;
    Ok(ReplicaRecord {
        device: DeviceId::from_bytes(device.try_into().map_err(|_| shape_error())?),
        nonce: nonce.try_into().map_err(|_| shape_error())?,
        sig: sig.try_into().map_err(|_| shape_error())?,
    })
}

fn file_row_from_row(row: &SqliteRow) -> Result<FileRow, StoreError> {
    let path: String = row.try_get("path")?;
    let kind: i64 = row.try_get("kind")?;
    let size: i64 = row.try_get("size")?;
    let mtime_ns: i64 = row.try_get("mtime_ns")?;
    let executable: bool = row.try_get("executable")?;
    let hash: Option<Vec<u8>> = row.try_get("hash")?;
    let symlink_target: Option<String> = row.try_get("symlink_target")?;
    let deleted: bool = row.try_get("deleted")?;
    let version: Vec<u8> = row.try_get("version")?;
    let modified_by: Vec<u8> = row.try_get("modified_by")?;
    let seq: i64 = row.try_get("seq")?;
    let local_sig: Option<Vec<u8>> = row.try_get("local_sig")?;
    let ignored: bool = row.try_get("ignored")?;
    let tombstoned_at: Option<i64> = row.try_get("tombstoned_at")?;

    let kind = kind_from_int(kind).ok_or_else(shape_error)?;
    let version_pairs: Vec<(u64, u64)> = postcard::from_bytes(&version)?;
    let local_sig = match local_sig {
        Some(bytes) => Some(postcard::from_bytes::<FileSignature>(&bytes)?),
        None => None,
    };

    Ok(FileRow {
        file: FileInfo {
            path: RelativePath::try_new(&path).map_err(|_| shape_error())?,
            kind,
            size: size as u64,
            mtime_ns,
            executable,
            hash: hash
                .map(|h| <[u8; 32]>::try_from(h).map_err(|_| shape_error()))
                .transpose()?,
            symlink_target,
            deleted,
            version: Version::from_pairs(version_pairs),
            modified_by: DeviceId::from_bytes(modified_by.try_into().map_err(|_| shape_error())?),
            seq: seq as u64,
        },
        ignored,
        tombstoned_at,
        local_sig,
    })
}

#[cfg(test)]
mod tests;
