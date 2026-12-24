use super::schema;
use super::{
    CORRUPT_BAK_SUFFIX, FileRow, KEY_FLAG_RECORDS_MISSING, LEGACY_BAK_SUFFIX, StoreError,
    StoreLimits, VerifiedRecord,
};
use crate::model::{DeviceId, FileInfo, FolderId, Kind, ReplicaId, ReplicaRecord, Version};
use crate::util::hash::FileSignature;
use crate::util::paths::RelativePath;
use sqlx::{
    Pool, Row, Sqlite, SqlitePool, Transaction,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqliteRow, SqliteSynchronous},
};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use tokio::io::AsyncWriteExt;

pub(super) const UNCLEAN_THRESHOLD: i64 = 3;
pub(super) const HOLD_OFF_BASE_MS: i64 = 60_000;
pub(super) const HOLD_OFF_MAX_MS: i64 = 3_600_000;

pub(super) enum GenerationFile {
    Missing,
    Unparseable,
    Value(u64),
}

pub(super) async fn connect(path: &Path) -> Result<Pool<Sqlite>, sqlx::Error> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Full)
        .foreign_keys(true);
    SqlitePool::connect_with(options).await
}

pub(super) async fn prepare_store_file(db_path: &Path) -> Result<(), StoreError> {
    if !db_path.exists() {
        return Ok(());
    }
    let options = SqliteConnectOptions::new().filename(db_path);
    let pool = match SqlitePool::connect_with(options).await {
        Ok(pool) => pool,
        Err(e) if is_sqlite_corruption(&e) => {
            move_store_aside(
                db_path,
                CORRUPT_BAK_SUFFIX,
                &format!("existing data.db is corrupt ({e}); starting a fresh store"),
            )
            .await?;
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    };
    let unclean_opens = sqlx::query("SELECT value FROM meta WHERE key = 'unclean_opens'")
        .fetch_optional(&pool)
        .await
        .ok()
        .and_then(|row| row)
        .and_then(|row| row.try_get::<i64, _>(0).ok())
        .unwrap_or(0);
    if unclean_opens > 0 {
        let quick_check = sqlx::query("PRAGMA quick_check").fetch_one(&pool).await;
        match quick_check {
            Ok(row) => {
                let healthy = row
                    .try_get::<String, _>(0)
                    .map(|verdict| verdict == "ok")
                    .unwrap_or(false);
                if !healthy {
                    pool.close().await;
                    move_store_aside(
                        db_path,
                        CORRUPT_BAK_SUFFIX,
                        "existing data.db fails the integrity check; starting a fresh store",
                    )
                    .await?;
                    return Ok(());
                }
            }
            Err(e) if is_sqlite_corruption(&e) => {
                pool.close().await;
                move_store_aside(
                    db_path,
                    CORRUPT_BAK_SUFFIX,
                    &format!("existing data.db is corrupt ({e}); starting a fresh store"),
                )
                .await?;
                return Ok(());
            }
            Err(_) => {}
        }
    }
    let probe =
        sqlx::query("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'entries'")
            .fetch_optional(&pool)
            .await;
    let is_legacy = match probe {
        Ok(row) => row.is_some(),
        Err(e) => {
            pool.close().await;
            if is_sqlite_corruption(&e) {
                move_store_aside(
                    db_path,
                    CORRUPT_BAK_SUFFIX,
                    &format!("existing data.db is corrupt ({e}); starting a fresh store"),
                )
                .await?;
                return Ok(());
            }
            return Err(e.into());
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
            std::fs::rename(&side, PathBuf::from(format!("{}{sidecar}", bak.display())))?;
        }
    }
    Ok(())
}

fn is_sqlite_corruption(err: &sqlx::Error) -> bool {
    match err {
        sqlx::Error::Database(db) => db
            .code()
            .and_then(|code| code.parse::<i64>().ok())
            .is_some_and(|code| code & 0xff == 11 || code & 0xff == 26),
        _ => false,
    }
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

pub(super) async fn table_exists(pool: &Pool<Sqlite>, name: &str) -> Result<bool, sqlx::Error> {
    let row = sqlx::query("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?")
        .bind(name)
        .fetch_optional(pool)
        .await?;
    Ok(row.is_some())
}

pub(super) async fn create_schema(pool: &Pool<Sqlite>) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(schema::SCHEMA_SQL).execute(pool).await?;
    Ok(())
}

pub(super) async fn meta_int(pool: &Pool<Sqlite>, key: &str) -> Result<Option<i64>, sqlx::Error> {
    let row = sqlx::query("SELECT value FROM meta WHERE key = ?")
        .bind(key)
        .fetch_optional(pool)
        .await?;
    match row {
        None => Ok(None),
        Some(row) => Ok(Some(row.try_get::<i64, _>("value")?)),
    }
}

pub(super) async fn set_meta(pool: &Pool<Sqlite>, key: &str, value: i64) -> Result<(), StoreError> {
    let mut tx = pool.begin().await?;
    set_meta_in_tx(&mut tx, key, value).await?;
    tx.commit().await?;
    Ok(())
}

pub(super) async fn set_meta_in_tx(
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

pub(super) async fn meta_u64(pool: &Pool<Sqlite>, key: &str) -> Result<Option<u64>, sqlx::Error> {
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

pub(super) async fn set_meta_u64(
    pool: &Pool<Sqlite>,
    key: &str,
    value: u64,
) -> Result<(), StoreError> {
    let mut tx = pool.begin().await?;
    set_meta_u64_in_tx(&mut tx, key, value).await?;
    tx.commit().await?;
    Ok(())
}

pub(super) async fn set_meta_generation_in_tx(
    tx: &mut Transaction<'_, Sqlite>,
    value: u64,
) -> Result<(), StoreError> {
    let stored = meta_u64_in_tx(tx, "generation").await?.unwrap_or(0);
    set_meta_u64_in_tx(tx, "generation", stored.max(value)).await
}

pub(super) async fn set_meta_u64_in_tx(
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

pub(crate) async fn meta_u64_in_tx(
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

pub(super) fn hold_off_for(unclean: i64) -> i64 {
    if unclean <= UNCLEAN_THRESHOLD {
        return 0;
    }
    let steps = (unclean - UNCLEAN_THRESHOLD - 1).clamp(0, 30) as u32;
    HOLD_OFF_BASE_MS
        .saturating_mul(1i64 << steps)
        .min(HOLD_OFF_MAX_MS)
}

pub(super) async fn record_count(
    pool: &Pool<Sqlite>,
    device: &DeviceId,
) -> Result<u64, StoreError> {
    let row = sqlx::query("SELECT COUNT(*) AS n FROM replicas WHERE device = ?")
        .bind(device.as_bytes().as_slice())
        .fetch_one(pool)
        .await?;
    Ok(row.try_get::<i64, _>("n")? as u64)
}

pub(super) async fn insert_records(
    pool: &Pool<Sqlite>,
    records: &[VerifiedRecord],
) -> Result<Vec<ReplicaId>, StoreError> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let collisions = insert_records_in_tx(&mut tx, records).await?;
    tx.commit().await?;
    Ok(collisions)
}

pub(super) async fn insert_records_in_tx(
    tx: &mut sqlx::Transaction<'_, Sqlite>,
    records: &[VerifiedRecord],
) -> Result<Vec<ReplicaId>, StoreError> {
    let table_max: i64 = sqlx::query("SELECT COALESCE(MAX(rseq), 0) AS max_rseq FROM replicas")
        .fetch_one(&mut **tx)
        .await?
        .try_get("max_rseq")?;
    let stored = meta_u64_in_tx(tx, "rseq").await?.unwrap_or(0) as i64;
    let mut next = table_max.max(stored) + 1;
    let mut collisions = Vec::new();
    for verified in records {
        let record = verified.record();
        let existing = sqlx::query("SELECT device, nonce FROM replicas WHERE replica = ?")
            .bind(verified.replica_id() as i64)
            .fetch_optional(&mut **tx)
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
            collisions.push(verified.replica_id());
            continue;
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
        .execute(&mut **tx)
        .await?;
        next += 1;
    }
    set_meta_u64_in_tx(tx, "rseq", (next - 1).max(0) as u64).await?;
    Ok(collisions)
}

pub(super) async fn record_count_tx(
    tx: &mut sqlx::Transaction<'_, Sqlite>,
    device: &DeviceId,
) -> Result<u64, StoreError> {
    let row = sqlx::query("SELECT COUNT(*) AS n FROM replicas WHERE device = ?")
        .bind(device.as_bytes().as_slice())
        .fetch_one(&mut **tx)
        .await?;
    Ok(row.try_get::<i64, _>("n")? as u64)
}

pub(super) async fn insert_one_record(
    tx: &mut sqlx::Transaction<'_, Sqlite>,
    verified: &VerifiedRecord,
) -> Result<bool, StoreError> {
    let record = verified.record();
    let existing = sqlx::query("SELECT device, nonce FROM replicas WHERE replica = ?")
        .bind(verified.replica_id() as i64)
        .fetch_optional(&mut **tx)
        .await?;
    if let Some(row) = existing {
        let device: Vec<u8> = row.try_get("device")?;
        let nonce: Vec<u8> = row.try_get("nonce")?;
        let same = device.as_slice() == record.device.as_bytes().as_slice()
            && nonce.as_slice() == record.nonce.as_slice();
        if !same {
            tracing::warn!(
                "replica id {:x} collision: stored (device, nonce) differs from the incoming record; rejected",
                verified.replica_id()
            );
        }
        return Ok(false);
    }
    let table_max: i64 = sqlx::query("SELECT COALESCE(MAX(rseq), 0) AS max_rseq FROM replicas")
        .fetch_one(&mut **tx)
        .await?
        .try_get("max_rseq")?;
    let stored = meta_u64_in_tx(tx, "rseq").await?.unwrap_or(0) as i64;
    let next = table_max.max(stored) + 1;
    sqlx::query(
        "INSERT INTO replicas (replica, device, nonce, sig, rseq, last_ref)
         VALUES (?, ?, ?, ?, ?, NULL)",
    )
    .bind(record.replica_id() as i64)
    .bind(record.device.as_bytes().as_slice())
    .bind(record.nonce.as_slice())
    .bind(record.sig.as_slice())
    .bind(next)
    .execute(&mut **tx)
    .await?;
    set_meta_u64_in_tx(tx, "rseq", next.max(0) as u64).await?;
    Ok(true)
}

pub(super) async fn collisions_of(
    tx: &mut sqlx::Transaction<'_, Sqlite>,
    records: &[VerifiedRecord],
) -> Result<Vec<ReplicaId>, StoreError> {
    let mut collisions = Vec::new();
    for verified in records {
        let record = verified.record();
        let row = sqlx::query("SELECT device, nonce FROM replicas WHERE replica = ?")
            .bind(verified.replica_id() as i64)
            .fetch_optional(&mut **tx)
            .await?;
        let Some(row) = row else { continue };
        let device: Vec<u8> = row.try_get("device")?;
        let nonce: Vec<u8> = row.try_get("nonce")?;
        let same = device.as_slice() == record.device.as_bytes().as_slice()
            && nonce.as_slice() == record.nonce.as_slice();
        if !same {
            collisions.push(verified.replica_id());
        }
    }
    Ok(collisions)
}

pub(super) async fn enforce_untrusted_caps_tx(
    tx: &mut sqlx::Transaction<'_, Sqlite>,
    trusted: &std::collections::HashSet<DeviceId>,
    limits: StoreLimits,
    _now_ms: i64,
) -> Result<Vec<DeviceId>, StoreError> {
    let rows = sqlx::query(
        "SELECT r.device, COUNT(*) AS n, MAX(r.last_ref) AS newest
         FROM replicas r
         WHERE NOT EXISTS (SELECT 1 FROM vouches v WHERE v.device = r.device)
         GROUP BY r.device",
    )
    .fetch_all(&mut **tx)
    .await?;
    let mut candidates: Vec<(DeviceId, u64, i64)> = Vec::new();
    for row in rows {
        let bytes: Vec<u8> = row.try_get("device")?;
        let Ok(bytes) = <[u8; 32]>::try_from(bytes.as_slice()) else {
            continue;
        };
        let device = DeviceId::from_bytes(bytes);
        if trusted.contains(&device) {
            continue;
        }
        let n: i64 = row.try_get("n")?;
        let newest: Option<i64> = row.try_get("newest")?;
        candidates.push((device, n as u64, newest.unwrap_or(i64::MIN)));
    }
    let mut evicted = Vec::new();
    while candidates.len() as u64 > limits.untrusted_key_cap
        || candidates.iter().map(|(_, n, _)| n).sum::<u64>() > limits.untrusted_record_cap
    {
        let Some(index) = candidates
            .iter()
            .enumerate()
            .min_by_key(|(_, (_, _, rank))| *rank)
            .map(|(index, _)| index)
        else {
            break;
        };
        let (victim, _, _) = candidates.remove(index);
        sqlx::query("DELETE FROM replicas WHERE device = ?")
            .bind(victim.as_bytes().as_slice())
            .execute(&mut **tx)
            .await?;
        sqlx::query(
            "INSERT INTO key_flags (device, flags) VALUES (?, ?)
             ON CONFLICT(device) DO UPDATE SET flags = flags | ?",
        )
        .bind(victim.as_bytes().as_slice())
        .bind(KEY_FLAG_RECORDS_MISSING)
        .bind(KEY_FLAG_RECORDS_MISSING)
        .execute(&mut **tx)
        .await?;
        evicted.push(victim);
    }
    Ok(evicted)
}

pub(super) async fn resync_pending_tx(
    tx: &mut sqlx::Transaction<'_, Sqlite>,
    device: &DeviceId,
) -> Result<bool, StoreError> {
    let row = sqlx::query("SELECT 1 FROM resync_pending WHERE device = ?")
        .bind(device.as_bytes().as_slice())
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.is_some())
}

pub(super) async fn read_generation(path: &Path) -> Result<GenerationFile, std::io::Error> {
    match tokio::fs::read_to_string(path).await {
        Ok(text) => Ok(match text.trim().parse::<u64>() {
            Ok(u64::MAX) | Err(_) => GenerationFile::Unparseable,
            Ok(value) => GenerationFile::Value(value),
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(GenerationFile::Missing),
        Err(e) => Err(e),
    }
}

pub(super) async fn write_generation(path: &Path, generation: u64) -> Result<(), StoreError> {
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

pub(super) fn random_u64() -> Option<u64> {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).ok()?;
    let value = u64::from_le_bytes(bytes);
    Some(if value == 0 { 1 } else { value })
}

pub(super) fn folder_to_blob(folder_id: FolderId) -> Vec<u8> {
    folder_id.to_le_bytes().to_vec()
}

pub(super) fn u128_to_blob(value: u128) -> Vec<u8> {
    value.to_le_bytes().to_vec()
}

pub(super) fn kind_to_int(kind: Kind) -> u8 {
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

pub(super) fn shape_error() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "stored column shape does not match the schema",
    )
}

pub(super) fn replica_record_from_row(row: &SqliteRow) -> Result<ReplicaRecord, StoreError> {
    let device: Vec<u8> = row.try_get("device")?;
    let nonce: Vec<u8> = row.try_get("nonce")?;
    let sig: Vec<u8> = row.try_get("sig")?;
    Ok(ReplicaRecord {
        device: DeviceId::from_bytes(device.try_into().map_err(|_| shape_error())?),
        nonce: nonce.try_into().map_err(|_| shape_error())?,
        sig: sig.try_into().map_err(|_| shape_error())?,
    })
}

pub(super) fn file_row_from_row(row: &SqliteRow) -> Result<FileRow, StoreError> {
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
            path: RelativePath::from_str(path.as_str()).map_err(|_| shape_error())?,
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

pub(super) async fn folder_version_axes(
    pool: &Pool<Sqlite>,
    folder_id: FolderId,
) -> Result<std::collections::BTreeSet<ReplicaId>, StoreError> {
    let rows = sqlx::query("SELECT version FROM files WHERE folder_id = ?")
        .bind(folder_to_blob(folder_id).as_slice())
        .fetch_all(pool)
        .await?;
    let mut out = std::collections::BTreeSet::new();
    for row in rows {
        let version: Vec<u8> = row.try_get("version")?;
        let pairs: Vec<(u64, u64)> = postcard::from_bytes(&version)?;
        for (replica, _) in pairs {
            out.insert(replica);
        }
    }
    Ok(out)
}
