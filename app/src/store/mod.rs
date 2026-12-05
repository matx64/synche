mod schema;

use crate::model::{
    DeviceId, FileInfo, FolderId, MAX_ISSUABLE_COUNTER, REPLICA_CAP, RecordError, ReplicaId,
    ReplicaRecord, UNTRUSTED_KEY_CAP, UNTRUSTED_RECORD_CAP,
};
use crate::util::hash::FileSignature;
use crate::util::paths::RelativePath;
use queries::{
    GenerationFile, collisions_of, connect, create_schema, enforce_untrusted_caps_tx,
    file_row_from_row, folder_to_blob, folder_version_axes, hold_off_for, insert_one_record,
    insert_records, insert_records_in_tx, kind_to_int, meta_int, meta_u64, meta_u64_in_tx,
    prepare_store_file, random_u64, read_generation, record_count, record_count_tx,
    replica_record_from_row, resync_pending_tx, set_meta, set_meta_generation_in_tx,
    set_meta_in_tx, set_meta_u64, set_meta_u64_in_tx, table_exists, u128_to_blob, write_generation,
};
use sqlx::{Pool, Row, Sqlite};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use thiserror::Error;
use tokio::sync::Mutex;

mod folder_ops;
pub use folder_ops::{FileWrite, NeedRow, NeedWrite};
mod queries;

pub const SCHEMA_VERSION: i64 = 1;
pub const REJECTION_LOG_CAP: usize = 4096;
pub const RESYNC_BACKOFF_START_MS: i64 = 60_000;
pub const RESYNC_BACKOFF_MAX_MS: i64 = 86_400_000;
pub const RESYNC_ROW_CAP: u64 = 4096;

const KEY_FLAG_RECORDS_MISSING: i64 = 2;

pub fn resync_backoff_ms(attempts: u32) -> i64 {
    if attempts <= 1 {
        return RESYNC_BACKOFF_START_MS;
    }
    let shift = (attempts - 1).min(20);
    RESYNC_BACKOFF_START_MS
        .saturating_mul(1i64 << shift)
        .min(RESYNC_BACKOFF_MAX_MS)
}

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

    pub async fn insert_records(
        &self,
        records: &[VerifiedRecord],
    ) -> Result<Vec<ReplicaId>, StoreError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let collisions = insert_records_in_tx(&mut tx, records).await?;
        tx.commit().await?;
        Ok(collisions)
    }

    pub async fn enforce_untrusted_caps(
        &self,
        trusted: &std::collections::HashSet<DeviceId>,
        now_ms: i64,
    ) -> Result<Vec<DeviceId>, StoreError> {
        let floor = self
            .limits
            .untrusted_key_cap
            .min(self.limits.untrusted_record_cap);
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM replicas")
            .fetch_one(&self.pool)
            .await?;
        if total as u64 <= floor {
            return Ok(Vec::new());
        }
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let evicted = enforce_untrusted_caps_tx(&mut tx, trusted, self.limits, now_ms).await?;
        tx.commit().await?;
        Ok(evicted)
    }

    pub async fn flag_records_missing(&self, keys: &[DeviceId]) -> Result<(), StoreError> {
        for key in keys {
            sqlx::query(
                "INSERT INTO key_flags (device, flags) VALUES (?, ?)
                 ON CONFLICT(device) DO UPDATE SET flags = flags | ?",
            )
            .bind(key.as_bytes().as_slice())
            .bind(KEY_FLAG_RECORDS_MISSING)
            .bind(KEY_FLAG_RECORDS_MISSING)
            .execute(&self.pool)
            .await?;
        }
        Ok(())
    }

    pub async fn clear_records_missing(&self, keys: &[DeviceId]) -> Result<(), StoreError> {
        for key in keys {
            sqlx::query(
                "UPDATE key_flags SET flags = flags & ~? WHERE device = ? AND (flags & ?) != 0",
            )
            .bind(KEY_FLAG_RECORDS_MISSING)
            .bind(key.as_bytes().as_slice())
            .bind(KEY_FLAG_RECORDS_MISSING)
            .execute(&self.pool)
            .await?;
        }
        Ok(())
    }

    pub async fn records_missing_keys(&self) -> Result<Vec<DeviceId>, StoreError> {
        let rows = sqlx::query("SELECT device FROM key_flags WHERE (flags & ?) != 0")
            .bind(KEY_FLAG_RECORDS_MISSING)
            .fetch_all(&self.pool)
            .await?;
        let mut out = Vec::new();
        for row in rows {
            let bytes: Vec<u8> = row.try_get("device")?;
            if let Ok(bytes) = <[u8; 32]>::try_from(bytes.as_slice()) {
                out.push(DeviceId::from_bytes(bytes));
            }
        }
        Ok(out)
    }

    pub async fn key_records_missing(&self, key: &DeviceId) -> Result<bool, StoreError> {
        let row = sqlx::query("SELECT flags FROM key_flags WHERE device = ?")
            .bind(key.as_bytes().as_slice())
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.is_some_and(|row| {
            row.try_get::<i64, _>("flags")
                .is_ok_and(|f| f & KEY_FLAG_RECORDS_MISSING != 0)
        }))
    }

    pub async fn over_cap_replica_device(
        &self,
        replica: ReplicaId,
    ) -> Result<Option<DeviceId>, StoreError> {
        let row = sqlx::query("SELECT device FROM over_cap_replicas WHERE replica = ?")
            .bind(replica as i64)
            .fetch_optional(&self.pool)
            .await?;
        match row {
            None => Ok(None),
            Some(row) => {
                let bytes: Vec<u8> = row.try_get("device")?;
                Ok(<[u8; 32]>::try_from(bytes.as_slice())
                    .ok()
                    .map(DeviceId::from_bytes))
            }
        }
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

    pub async fn resync_decision(
        &self,
        peer: &DeviceId,
        replica: ReplicaId,
        now_ms: i64,
    ) -> Result<ResyncDecision, StoreError> {
        let rows: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM missing_resync WHERE peer = ? AND lacks != 0")
                .bind(peer.as_bytes().as_slice())
                .fetch_one(&self.pool)
                .await?;
        if rows as u64 >= RESYNC_ROW_CAP {
            return Ok(ResyncDecision::Overflow);
        }
        let row = sqlx::query(
            "SELECT attempts, next_allowed, lacks FROM missing_resync WHERE peer = ? AND replica = ?",
        )
        .bind(peer.as_bytes().as_slice())
        .bind(replica as i64)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            None => Ok(ResyncDecision::Allowed),
            Some(row) => {
                let lacks: i64 = row.try_get("lacks")?;
                if lacks != 0 {
                    return Ok(ResyncDecision::Lacks);
                }
                let next_allowed: i64 = row.try_get("next_allowed")?;
                if next_allowed > now_ms {
                    return Ok(ResyncDecision::BackedOff {
                        wait_ms: next_allowed - now_ms,
                    });
                }
                Ok(ResyncDecision::Allowed)
            }
        }
    }

    pub async fn complete_resend_from(
        &self,
        peer: &DeviceId,
        keys: &[DeviceId],
    ) -> Result<(), StoreError> {
        let rows = sqlx::query("SELECT replica, lacks FROM missing_resync WHERE peer = ?")
            .bind(peer.as_bytes().as_slice())
            .fetch_all(&self.pool)
            .await?;
        for row in rows {
            let replica: i64 = row.try_get("replica")?;
            let stored = sqlx::query("SELECT 1 FROM replicas WHERE replica = ?")
                .bind(replica)
                .fetch_optional(&self.pool)
                .await?
                .is_some();
            if stored {
                sqlx::query("DELETE FROM missing_resync WHERE peer = ? AND replica = ?")
                    .bind(peer.as_bytes().as_slice())
                    .bind(replica)
                    .execute(&self.pool)
                    .await?;
            } else {
                sqlx::query("UPDATE missing_resync SET lacks = 1 WHERE peer = ? AND replica = ?")
                    .bind(peer.as_bytes().as_slice())
                    .bind(replica)
                    .execute(&self.pool)
                    .await?;
            }
        }
        self.clear_records_missing(keys).await?;
        Ok(())
    }

    pub async fn clear_missing_resync_replica(
        &self,
        replica: ReplicaId,
    ) -> Result<u64, StoreError> {
        let result = sqlx::query("DELETE FROM missing_resync WHERE replica = ?")
            .bind(replica as i64)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected())
    }

    pub async fn clear_resync_lacks(&self) -> Result<(), StoreError> {
        sqlx::query("DELETE FROM missing_resync WHERE lacks != 0")
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn has_resync_pending(&self, device: &DeviceId) -> Result<bool, StoreError> {
        let row: Option<i64> = sqlx::query_scalar("SELECT 1 FROM resync_pending WHERE device = ?")
            .bind(device.as_bytes().as_slice())
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.is_some())
    }

    pub async fn clear_resync_pending(&self, device: &DeviceId) -> Result<(), StoreError> {
        sqlx::query("DELETE FROM resync_pending WHERE device = ?")
            .bind(device.as_bytes().as_slice())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn mark_replicas_resync(
        &self,
        device: &DeviceId,
        attempt: Option<(ReplicaId, i64)>,
    ) -> Result<(), StoreError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query("DELETE FROM replicas_have WHERE device = ?")
            .bind(device.as_bytes().as_slice())
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT OR IGNORE INTO resync_pending (device) VALUES (?)")
            .bind(device.as_bytes().as_slice())
            .execute(&mut *tx)
            .await?;
        if let Some((replica, now_ms)) = attempt {
            let attempts = sqlx::query_scalar(
                "SELECT attempts FROM missing_resync WHERE peer = ? AND replica = ?",
            )
            .bind(device.as_bytes().as_slice())
            .bind(replica as i64)
            .fetch_optional(&mut *tx)
            .await?
            .unwrap_or(0i64);
            let next = attempts as u32 + 1;
            sqlx::query(
                "INSERT INTO missing_resync (peer, replica, attempts, next_allowed, lacks)
                 VALUES (?, ?, ?, ?, 0)
                 ON CONFLICT(peer, replica) DO UPDATE SET
                    attempts = excluded.attempts,
                    next_allowed = excluded.next_allowed,
                    lacks = 0",
            )
            .bind(device.as_bytes().as_slice())
            .bind(replica as i64)
            .bind(next as i64)
            .bind(now_ms.saturating_add(resync_backoff_ms(next)))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn vouches_version(&self) -> Result<u64, StoreError> {
        Ok(meta_u64(&self.pool, "vouches_version").await?.unwrap_or(0))
    }

    pub async fn ingest_records(
        &self,
        device: &DeviceId,
        records_id: u64,
        rseq: u64,
        records: &[VerifiedRecord],
    ) -> Result<Ingested, StoreError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let mut out = Ingested::default();
        let mut counts: std::collections::HashMap<DeviceId, u64> = std::collections::HashMap::new();
        for verified in records {
            let key = verified.record().device;
            let count = match counts.get(&key) {
                Some(count) => *count,
                None => record_count_tx(&mut tx, &key).await?,
            };
            if count >= self.limits.replica_cap {
                let stored_ids: i64 =
                    sqlx::query_scalar("SELECT COUNT(*) FROM over_cap_replicas WHERE device = ?")
                        .bind(key.as_bytes().as_slice())
                        .fetch_one(&mut *tx)
                        .await?;
                if (stored_ids as u64) < self.limits.replica_cap {
                    sqlx::query(
                        "INSERT INTO over_cap_replicas (replica, device) VALUES (?, ?)
                         ON CONFLICT(replica) DO NOTHING",
                    )
                    .bind(verified.replica_id() as i64)
                    .bind(key.as_bytes().as_slice())
                    .execute(&mut *tx)
                    .await?;
                }
                continue;
            }
            let inserted = insert_one_record(&mut tx, verified).await?;
            if inserted {
                counts.insert(key, count + 1);
                out.replicas.push(verified.replica_id());
                if !out.keys.contains(&key) {
                    out.keys.push(key);
                }
            }
        }
        out.collisions = collisions_of(&mut tx, records).await?;
        let resync_held = resync_pending_tx(&mut tx, device).await?;
        if !resync_held {
            sqlx::query(
                "INSERT INTO replicas_have (device, records_id, rseq) VALUES (?, ?, ?)
                 ON CONFLICT(device) DO UPDATE SET records_id = excluded.records_id, rseq = excluded.rseq",
            )
            .bind(device.as_bytes().as_slice())
            .bind(records_id as i64)
            .bind(rseq as i64)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(out)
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

    pub async fn records_for_send(
        &self,
        above_rseq: u64,
    ) -> Result<Vec<(ReplicaRecord, u64)>, StoreError> {
        let rows = sqlx::query(
            "SELECT device, nonce, sig, rseq FROM replicas WHERE rseq > ? ORDER BY rseq",
        )
        .bind(above_rseq as i64)
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push((
                replica_record_from_row(&row)?,
                row.try_get::<i64, _>("rseq")? as u64,
            ));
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

    pub async fn note_device_seen(
        &self,
        device: &DeviceId,
        last_seen_ms: i64,
        last_addr: &str,
        tailscale_id: Option<&str>,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO device_seen (device, last_seen, last_addr, tailscale_id) VALUES (?, ?, ?, ?)
             ON CONFLICT(device) DO UPDATE SET
                last_seen = excluded.last_seen,
                last_addr = excluded.last_addr,
                tailscale_id = COALESCE(excluded.tailscale_id, device_seen.tailscale_id)",
        )
        .bind(device.as_bytes().as_slice())
        .bind(last_seen_ms)
        .bind(last_addr)
        .bind(tailscale_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn clear_device_addr(&self, device: &DeviceId) -> Result<(), StoreError> {
        sqlx::query("UPDATE device_seen SET last_seen = NULL, last_addr = NULL WHERE device = ?")
            .bind(device.as_bytes().as_slice())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn clear_device_tailscale(&self, device: &DeviceId) -> Result<(), StoreError> {
        sqlx::query("UPDATE device_seen SET tailscale_id = NULL WHERE device = ?")
            .bind(device.as_bytes().as_slice())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn all_device_seen(&self) -> Result<Vec<DeviceSeen>, StoreError> {
        let rows =
            sqlx::query("SELECT device, last_seen, last_addr, tailscale_id FROM device_seen")
                .fetch_all(&self.pool)
                .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let bytes: Vec<u8> = row.try_get("device")?;
            let Ok(bytes) = <[u8; 32]>::try_from(bytes.as_slice()) else {
                continue;
            };
            out.push(DeviceSeen {
                device: DeviceId::from_bytes(bytes),
                last_seen_ms: row.try_get("last_seen")?,
                last_addr: row.try_get("last_addr")?,
                tailscale_id: row.try_get("tailscale_id")?,
            });
        }
        Ok(out)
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

    pub async fn set_vouches(
        &self,
        folder_id: FolderId,
        vouches: &[crate::identity::Vouch],
    ) -> Result<(), StoreError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query("DELETE FROM vouches WHERE folder_id = ?")
            .bind(folder_to_blob(folder_id).as_slice())
            .execute(&mut *tx)
            .await?;
        for vouch in vouches {
            sqlx::query("INSERT INTO vouches (folder_id, device, revoked) VALUES (?, ?, ?)")
                .bind(folder_to_blob(folder_id).as_slice())
                .bind(vouch.device.as_bytes().as_slice())
                .bind(u8::from(vouch.revoked))
                .execute(&mut *tx)
                .await?;
        }
        let version = meta_u64_in_tx(&mut tx, "vouches_version")
            .await?
            .unwrap_or(0)
            + 1;
        set_meta_u64_in_tx(&mut tx, "vouches_version", version).await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn any_revoked_vouch(&self, device: &DeviceId) -> Result<bool, StoreError> {
        let row =
            sqlx::query("SELECT 1 AS one FROM vouches WHERE device = ? AND revoked = 1 LIMIT 1")
                .bind(device.as_bytes().as_slice())
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.is_some())
    }

    pub async fn rotate_index_id(&self, folder_id: FolderId) -> Result<u64, StoreError> {
        let index_id = random_u64().ok_or(StoreError::Entropy)?;
        sqlx::query("UPDATE folders SET index_id = ? WHERE folder_id = ?")
            .bind(index_id as i64)
            .bind(folder_to_blob(folder_id).as_slice())
            .execute(&self.pool)
            .await?;
        Ok(index_id)
    }

    pub async fn folder_index_id(&self, folder_id: FolderId) -> Result<Option<u64>, StoreError> {
        let row = sqlx::query("SELECT index_id FROM folders WHERE folder_id = ?")
            .bind(folder_to_blob(folder_id).as_slice())
            .fetch_optional(&self.pool)
            .await?;
        match row {
            None => Ok(None),
            Some(row) => Ok(Some(row.try_get::<i64, _>("index_id")? as u64)),
        }
    }

    pub async fn vouches_for(
        &self,
        folder_id: FolderId,
    ) -> Result<Vec<crate::identity::Vouch>, StoreError> {
        let rows = sqlx::query("SELECT device, revoked FROM vouches WHERE folder_id = ?")
            .bind(folder_to_blob(folder_id).as_slice())
            .fetch_all(&self.pool)
            .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let device: Vec<u8> = row.try_get("device")?;
            let revoked: i64 = row.try_get("revoked")?;
            out.push(crate::identity::Vouch {
                device: DeviceId::from_bytes(device.try_into().map_err(|_| {
                    StoreError::Sql(sqlx::Error::ColumnDecode {
                        index: "device".into(),
                        source: "vouch device must be 32 bytes".into(),
                    })
                })?),
                revoked: revoked != 0,
            });
        }
        Ok(out)
    }

    pub async fn clear_vouches(&self, folder_id: FolderId) -> Result<u64, StoreError> {
        let result = sqlx::query("DELETE FROM vouches WHERE folder_id = ?")
            .bind(folder_to_blob(folder_id).as_slice())
            .execute(&self.pool)
            .await?;
        let version = meta_u64(&self.pool, "vouches_version").await?.unwrap_or(0) + 1;
        set_meta_u64(&self.pool, "vouches_version", version).await?;
        Ok(result.rows_affected())
    }

    pub async fn h2_rejections(
        &self,
        folder_id: FolderId,
    ) -> Result<Vec<(ReplicaId, Option<DeviceId>)>, StoreError> {
        let rows = sqlx::query(
            "SELECT replica, device FROM h2_rejections WHERE folder_id = ? ORDER BY replica",
        )
        .bind(folder_to_blob(folder_id).as_slice())
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let replica = row.try_get::<i64, _>("replica")? as u64;
            let device = row
                .try_get::<Option<Vec<u8>>, _>("device")?
                .and_then(|bytes| <[u8; 32]>::try_from(bytes.as_slice()).ok())
                .map(DeviceId::from_bytes);
            out.push((replica, device));
        }
        Ok(out)
    }

    pub async fn referenced_devices(
        &self,
        folder_id: FolderId,
    ) -> Result<Vec<DeviceId>, StoreError> {
        let mut out = std::collections::BTreeSet::new();
        let rows = sqlx::query(
            "SELECT DISTINCT modified_by FROM files WHERE folder_id = ? AND deleted = 0",
        )
        .bind(folder_to_blob(folder_id).as_slice())
        .fetch_all(&self.pool)
        .await?;
        for row in rows {
            let device: Vec<u8> = row.try_get("modified_by")?;
            if let Ok(bytes) = <[u8; 32]>::try_from(device.as_slice()) {
                out.insert(DeviceId::from_bytes(bytes));
            }
        }
        let rejection_rows = sqlx::query(
            "SELECT device FROM h2_rejections WHERE folder_id = ? AND device IS NOT NULL",
        )
        .bind(folder_to_blob(folder_id).as_slice())
        .fetch_all(&self.pool)
        .await?;
        for row in rejection_rows {
            let device: Vec<u8> = row.try_get("device")?;
            if let Ok(bytes) = <[u8; 32]>::try_from(device.as_slice()) {
                out.insert(DeviceId::from_bytes(bytes));
            }
        }
        for replica_id in folder_version_axes(&self.pool, folder_id).await? {
            if let Some(record) = self.record(replica_id).await? {
                out.insert(record.device);
            }
        }
        Ok(out.into_iter().collect())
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

    pub async fn gc_tombstones(
        &self,
        folder_id: FolderId,
        cutoff_ms: i64,
    ) -> Result<u64, StoreError> {
        let result = sqlx::query(
            "DELETE FROM files WHERE folder_id = ? AND deleted = 1 AND tombstoned_at IS NOT NULL AND tombstoned_at < ?",
        )
        .bind(folder_to_blob(folder_id).as_slice())
        .bind(cutoff_ms)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    pub async fn close(&self) {
        self.pool.close().await;
    }
}

pub struct DeviceSeen {
    pub device: DeviceId,
    pub last_seen_ms: Option<i64>,
    pub last_addr: Option<String>,
    pub tailscale_id: Option<String>,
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FolderCounts {
    pub items: u64,
    pub needs: u64,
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
