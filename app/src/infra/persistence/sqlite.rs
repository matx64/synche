use crate::{
    application::persistence::interface::{
        PersistenceError, PersistenceInterface, PersistenceResult,
    },
    domain::{EntryInfo, EntryKind},
};
use sqlx::{
    Error, Executor, FromRow, Pool, Row, Sqlite, SqlitePool,
    sqlite::{SqliteConnectOptions, SqliteRow},
};
use std::path::Path;

/// `sqlx`-backed SQLite adapter for `PersistenceInterface`.
///
/// Stores one row per `EntryInfo` and serializes the `VersionVector`
/// inline. Accepts `:memory:` as a path so tests can run against an
/// in-process database without touching disk.
pub struct SqliteDb {
    pool: Pool<Sqlite>,
}

impl SqliteDb {
    pub async fn new<P: AsRef<Path>>(path: P) -> Result<Self, Error> {
        let path_str = path.as_ref().to_string_lossy();

        let pool = if path_str == ":memory:" || path_str == "sqlite::memory:" {
            SqlitePool::connect("sqlite::memory:").await?
        } else {
            SqlitePool::connect_with(
                SqliteConnectOptions::new()
                    .filename(path)
                    .create_if_missing(true),
            )
            .await?
        };

        pool.execute(
            "CREATE TABLE IF NOT EXISTS entries (
                name TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                hash TEXT,
                version TEXT NOT NULL,
                deleted INTEGER NOT NULL DEFAULT 0,
                tombstoned_at INTEGER DEFAULT NULL
            )",
        )
        .await?;

        Self::migrate_deleted_column(&pool).await?;
        Self::migrate_tombstoned_at_column(&pool).await?;

        Ok(Self { pool })
    }

    /// One-time migration off the legacy `REMOVED_HASH` tombstone sentinel.
    /// Older databases encoded a tombstone by stamping the
    /// `hash` column with a 32-zero string and have no `deleted` column. If
    /// the column is missing, add it, then promote every legacy sentinel
    /// row to an explicit tombstone (`deleted = 1`) and clear the now-defunct
    /// sentinel from `hash`, so existing deletions survive the upgrade and
    /// keep propagating to peers. The promotion runs even when the column is
    /// already present, allowing startup to finish a migration that crashed
    /// after `ALTER TABLE`.
    async fn migrate_deleted_column(pool: &Pool<Sqlite>) -> Result<(), Error> {
        let columns = sqlx::query("PRAGMA table_info(entries)")
            .fetch_all(pool)
            .await?;
        let has_deleted = columns
            .iter()
            .filter_map(|row| row.try_get::<String, _>("name").ok())
            .any(|name| name == "deleted");

        if !has_deleted {
            pool.execute("ALTER TABLE entries ADD COLUMN deleted INTEGER NOT NULL DEFAULT 0")
                .await?;
        }

        sqlx::query("UPDATE entries SET deleted = 1 WHERE hash = ?")
            .bind(LEGACY_REMOVED_HASH)
            .execute(pool)
            .await?;

        pool.execute("UPDATE entries SET hash = NULL WHERE deleted != 0")
            .await?;

        Ok(())
    }

    /// One-time migration adding the `tombstoned_at` column.
    /// Tombstone rows carry the Unix-millis timestamp of when this device
    /// last persisted them as deleted; the periodic GC drops tombstones
    /// older than the retention window. If the column is missing, add it,
    /// then backfill every existing tombstone with the current time so
    /// pre-upgrade tombstones become GC-eligible starting at upgrade rather
    /// than being dropped immediately. The backfill runs even when the
    /// column already exists so startup can finish a migration that crashed
    /// after `ALTER TABLE`.
    async fn migrate_tombstoned_at_column(pool: &Pool<Sqlite>) -> Result<(), Error> {
        let columns = sqlx::query("PRAGMA table_info(entries)")
            .fetch_all(pool)
            .await?;
        let has_tombstoned_at = columns
            .iter()
            .filter_map(|row| row.try_get::<String, _>("name").ok())
            .any(|name| name == "tombstoned_at");

        if !has_tombstoned_at {
            pool.execute("ALTER TABLE entries ADD COLUMN tombstoned_at INTEGER DEFAULT NULL")
                .await?;
        }

        sqlx::query(
            "UPDATE entries SET tombstoned_at = ? WHERE deleted = 1 AND tombstoned_at IS NULL",
        )
        .bind(now_unix_millis())
        .execute(pool)
        .await?;

        Ok(())
    }
}

/// Current Unix time in milliseconds, clamped into `i64` for SQLite.
fn now_unix_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

/// Legacy tombstone sentinel from before the explicit `deleted` flag. Used **only** by the
/// one-time `deleted`-column migration to recognize pre-upgrade tombstones;
/// it must never re-enter the live hash path.
const LEGACY_REMOVED_HASH: &str = "00000000000000000000000000000000";

#[async_trait::async_trait]
impl PersistenceInterface for SqliteDb {
    async fn insert_or_replace_entry(&self, entry: &EntryInfo) -> PersistenceResult<()> {
        let version_json = serde_json::to_string(&entry.version)?;

        // UPSERT (not INSERT OR REPLACE) so a re-persist of an existing
        // tombstone preserves its original `tombstoned_at` via COALESCE.
        // INSERT OR REPLACE deletes the prior row and would reset the
        // timestamp on every version bump / peer re-advertisement. A fresh
        // tombstone is stamped now; a row going live clears the timestamp.
        sqlx::query(
            "INSERT INTO entries (name, kind, hash, version, deleted, tombstoned_at)
                VALUES (?, ?, ?, ?, ?, CASE WHEN ? = 1 THEN ? ELSE NULL END)
                ON CONFLICT(name) DO UPDATE SET
                    kind = excluded.kind,
                    hash = excluded.hash,
                    version = excluded.version,
                    deleted = excluded.deleted,
                    tombstoned_at = CASE
                        WHEN excluded.deleted = 1
                            THEN COALESCE(entries.tombstoned_at, excluded.tombstoned_at)
                        ELSE NULL
                    END",
        )
        .bind(&*entry.name)
        .bind(entry.kind.to_string())
        .bind(entry.hash.clone())
        .bind(version_json)
        .bind(entry.deleted as i64)
        .bind(entry.deleted as i64)
        .bind(now_unix_millis())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn get_entry(&self, name: &str) -> PersistenceResult<Option<EntryInfo>> {
        let entry =
            sqlx::query_as("SELECT name, kind, hash, version, deleted FROM entries WHERE name = ?")
                .bind(name)
                .fetch_optional(&self.pool)
                .await?;

        Ok(entry)
    }

    async fn list_all_entries(&self) -> PersistenceResult<Vec<EntryInfo>> {
        let entries = sqlx::query_as("SELECT name, kind, hash, version, deleted FROM entries")
            .fetch_all(&self.pool)
            .await?;

        Ok(entries)
    }

    async fn delete_entry(&self, name: &str) -> PersistenceResult<()> {
        sqlx::query("DELETE FROM entries WHERE name = ?")
            .bind(name)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn gc_tombstones(&self, cutoff_ms: i64) -> PersistenceResult<u64> {
        let result = sqlx::query(
            "DELETE FROM entries
                WHERE deleted = 1 AND tombstoned_at IS NOT NULL AND tombstoned_at < ?",
        )
        .bind(cutoff_ms)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }
}

impl std::fmt::Display for EntryKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EntryKind::File => f.write_str("F"),
            EntryKind::Directory => f.write_str("D"),
        }
    }
}

impl FromRow<'_, SqliteRow> for EntryInfo {
    fn from_row(row: &SqliteRow) -> sqlx::Result<Self> {
        let name: String = row.try_get("name")?;
        let hash: Option<String> = row.try_get("hash")?;
        let deleted: i64 = row.try_get("deleted")?;

        let version_json: String = row.try_get("version")?;
        let version =
            serde_json::from_str(&version_json).map_err(|err| Error::Decode(Box::new(err)))?;

        let kind_str: String = row.try_get("kind")?;
        let kind = match kind_str.as_str() {
            "F" => EntryKind::File,
            "D" => EntryKind::Directory,
            other => {
                return Err(Error::Decode(
                    format!("Unknown entry kind: {}", other).into(),
                ));
            }
        };

        Ok(EntryInfo {
            name: name.into(),
            kind,
            version,
            hash,
            deleted: deleted != 0,
        })
    }
}

impl From<Error> for PersistenceError {
    fn from(e: Error) -> Self {
        PersistenceError::Failure(e.to_string())
    }
}

impl From<serde_json::Error> for PersistenceError {
    fn from(e: serde_json::Error) -> Self {
        PersistenceError::Failure(e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{EntryKind, VersionVector};
    use std::collections::HashMap;
    use tempfile::tempdir;
    use uuid::Uuid;

    async fn create_test_db() -> SqliteDb {
        SqliteDb::new(":memory:").await.unwrap()
    }

    fn create_test_entry(name: &str, kind: EntryKind, hash: Option<String>) -> EntryInfo {
        let mut version = VersionVector::new();
        let device_id = Uuid::new_v4();
        version.insert(device_id, 1);

        EntryInfo {
            name: name.into(),
            kind,
            hash,
            version,
            deleted: false,
        }
    }

    #[tokio::test]
    async fn entry_row_round_trip() {
        let db = create_test_db().await;
        let long_hash = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

        let mut tombstone =
            create_test_entry("dir/gone.txt", EntryKind::File, Some("abc".to_string()));
        tombstone.mark_removed();

        let cases = [
            (
                "file kind",
                create_test_entry("file.txt", EntryKind::File, Some("hash".to_string())),
            ),
            (
                "directory kind without hash",
                create_test_entry("mydir", EntryKind::Directory, None),
            ),
            (
                "long hash",
                create_test_entry("long.txt", EntryKind::File, Some(long_hash.to_string())),
            ),
            ("multi-axis version vector", {
                let mut entry =
                    create_test_entry("multi.txt", EntryKind::File, Some("h".to_string()));
                entry.version = VersionVector::from([
                    (Uuid::new_v4(), 10),
                    (Uuid::new_v4(), 25),
                    (Uuid::new_v4(), 3),
                ]);
                entry
            }),
            ("empty version vector", {
                let mut entry =
                    create_test_entry("empty.txt", EntryKind::File, Some("h".to_string()));
                entry.version = HashMap::new();
                entry
            }),
            ("tombstone", tombstone),
        ];

        for (label, entry) in cases {
            db.insert_or_replace_entry(&entry).await.unwrap();

            let retrieved = db.get_entry(&entry.name).await.unwrap().unwrap();
            assert_eq!(&*retrieved.name, &*entry.name, "{label}");
            assert_eq!(retrieved.kind, entry.kind, "{label}");
            assert_eq!(retrieved.hash, entry.hash, "{label}");
            assert_eq!(retrieved.version, entry.version, "{label}");
            assert_eq!(retrieved.is_removed(), entry.is_removed(), "{label}");
        }
    }

    #[tokio::test]
    async fn legacy_removed_hash_migration() {
        // A pre-`deleted`-column database has no `deleted` column and
        // encodes tombstones with the all-zeros sentinel in `hash`. Opening
        // it through `SqliteDb::new` must add the column, promote the
        // sentinel row to an explicit tombstone, and clear the hash —
        // both for point reads and for list reads.
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("legacy.db");

        let legacy_pool = SqlitePool::connect_with(
            SqliteConnectOptions::new()
                .filename(&db_path)
                .create_if_missing(true),
        )
        .await
        .unwrap();

        legacy_pool
            .execute(
                "CREATE TABLE entries (
                    name TEXT PRIMARY KEY,
                    kind TEXT NOT NULL,
                    hash TEXT,
                    version TEXT NOT NULL
                )",
            )
            .await
            .unwrap();

        // One legacy tombstone (sentinel hash) and one live file.
        sqlx::query("INSERT INTO entries (name, kind, hash, version) VALUES (?, ?, ?, ?)")
            .bind("dir/gone.txt")
            .bind("F")
            .bind(LEGACY_REMOVED_HASH)
            .bind("{}")
            .execute(&legacy_pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO entries (name, kind, hash, version) VALUES (?, ?, ?, ?)")
            .bind("dir/live.txt")
            .bind("F")
            .bind("abc123")
            .bind("{}")
            .execute(&legacy_pool)
            .await
            .unwrap();
        legacy_pool.close().await;

        let db = SqliteDb::new(&db_path).await.unwrap();

        let tombstone = db.get_entry("dir/gone.txt").await.unwrap().unwrap();
        assert!(
            tombstone.is_removed(),
            "legacy sentinel must become a tombstone"
        );
        assert_eq!(tombstone.hash, None, "legacy sentinel hash must be cleared");

        let live = db.get_entry("dir/live.txt").await.unwrap().unwrap();
        assert!(!live.is_removed());
        assert_eq!(live.hash, Some("abc123".to_string()));

        // `EntryInfo` maps only domain columns; persistence-only migration
        // columns such as `tombstoned_at` must not affect list reads.
        let mut entries = db.list_all_entries().await.unwrap();
        entries.sort_by(|left, right| left.name.cmp(&right.name));

        assert_eq!(entries.len(), 2);
        assert_eq!(&*entries[0].name, "dir/gone.txt");
        assert!(entries[0].is_removed());
        assert_eq!(entries[0].hash, None);
        assert_eq!(&*entries[1].name, "dir/live.txt");
        assert!(!entries[1].is_removed());
        assert_eq!(entries[1].hash, Some("abc123".to_string()));
    }

    #[tokio::test]
    async fn test_migration_finishes_when_deleted_column_already_exists() {
        // If a previous startup crashed after adding the `deleted` column but
        // before promoting/clearing legacy sentinel rows, opening the DB again
        // must complete those data fixes instead of returning early.
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("partial_legacy.db");

        let legacy_pool = SqlitePool::connect_with(
            SqliteConnectOptions::new()
                .filename(&db_path)
                .create_if_missing(true),
        )
        .await
        .unwrap();

        legacy_pool
            .execute(
                "CREATE TABLE entries (
                    name TEXT PRIMARY KEY,
                    kind TEXT NOT NULL,
                    hash TEXT,
                    version TEXT NOT NULL,
                    deleted INTEGER NOT NULL DEFAULT 0
                )",
            )
            .await
            .unwrap();

        sqlx::query(
            "INSERT INTO entries (name, kind, hash, version, deleted) VALUES (?, ?, ?, ?, ?)",
        )
        .bind("dir/gone-after-alter.txt")
        .bind("F")
        .bind(LEGACY_REMOVED_HASH)
        .bind("{}")
        .bind(0_i64)
        .execute(&legacy_pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO entries (name, kind, hash, version, deleted) VALUES (?, ?, ?, ?, ?)",
        )
        .bind("dir/dirty-deleted.txt")
        .bind("F")
        .bind("stale-hash")
        .bind("{}")
        .bind(1_i64)
        .execute(&legacy_pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO entries (name, kind, hash, version, deleted) VALUES (?, ?, ?, ?, ?)",
        )
        .bind("dir/live.txt")
        .bind("F")
        .bind("abc123")
        .bind("{}")
        .bind(0_i64)
        .execute(&legacy_pool)
        .await
        .unwrap();
        legacy_pool.close().await;

        let db = SqliteDb::new(&db_path).await.unwrap();

        let promoted = db
            .get_entry("dir/gone-after-alter.txt")
            .await
            .unwrap()
            .unwrap();
        assert!(promoted.is_removed());
        assert_eq!(promoted.hash, None);

        let cleared = db
            .get_entry("dir/dirty-deleted.txt")
            .await
            .unwrap()
            .unwrap();
        assert!(cleared.is_removed());
        assert_eq!(cleared.hash, None);

        let live = db.get_entry("dir/live.txt").await.unwrap().unwrap();
        assert!(!live.is_removed());
        assert_eq!(live.hash, Some("abc123".to_string()));
    }

    /// Reads the raw `tombstoned_at` column for a row (tests live in-module
    /// so they can reach `db.pool` directly to inspect/age the timestamp).
    async fn tombstoned_at(db: &SqliteDb, name: &str) -> Option<i64> {
        let row = sqlx::query("SELECT tombstoned_at FROM entries WHERE name = ?")
            .bind(name)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        row.try_get::<Option<i64>, _>("tombstoned_at").unwrap()
    }

    #[tokio::test]
    async fn test_tombstoned_at_set_preserved_and_cleared() {
        let db = create_test_db().await;

        // Live entry: no timestamp.
        let mut entry = create_test_entry("dir/file.txt", EntryKind::File, Some("abc".into()));
        db.insert_or_replace_entry(&entry).await.unwrap();
        assert_eq!(tombstoned_at(&db, "dir/file.txt").await, None);

        // Becomes a tombstone: stamped now.
        entry.mark_removed();
        db.insert_or_replace_entry(&entry).await.unwrap();
        let first = tombstoned_at(&db, "dir/file.txt").await;
        assert!(first.is_some(), "tombstone must carry a timestamp");

        // Re-persisting the tombstone (e.g. a peer re-advertisement) must
        // preserve the original stamp, not reset it.
        db.insert_or_replace_entry(&entry).await.unwrap();
        assert_eq!(tombstoned_at(&db, "dir/file.txt").await, first);

        // Resurrecting the entry to live clears the timestamp.
        entry.deleted = false;
        entry.hash = Some("def".into());
        db.insert_or_replace_entry(&entry).await.unwrap();
        assert_eq!(tombstoned_at(&db, "dir/file.txt").await, None);
    }

    #[tokio::test]
    async fn test_gc_tombstones_removes_only_aged_tombstones() {
        let db = create_test_db().await;

        let mut old = create_test_entry("dir/old.txt", EntryKind::File, Some("a".into()));
        old.mark_removed();
        db.insert_or_replace_entry(&old).await.unwrap();

        let mut recent = create_test_entry("dir/recent.txt", EntryKind::File, Some("b".into()));
        recent.mark_removed();
        db.insert_or_replace_entry(&recent).await.unwrap();

        let live = create_test_entry("dir/live.txt", EntryKind::File, Some("c".into()));
        db.insert_or_replace_entry(&live).await.unwrap();

        // Age the old tombstone well into the past.
        sqlx::query("UPDATE entries SET tombstoned_at = 1000 WHERE name = ?")
            .bind("dir/old.txt")
            .execute(&db.pool)
            .await
            .unwrap();

        let removed = db.gc_tombstones(10_000).await.unwrap();
        assert_eq!(removed, 1);

        assert!(db.get_entry("dir/old.txt").await.unwrap().is_none());
        assert!(db.get_entry("dir/recent.txt").await.unwrap().is_some());
        assert!(db.get_entry("dir/live.txt").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn test_migration_backfills_tombstoned_at_for_existing_tombstones() {
        // A pre-`tombstoned_at` database has the `deleted` column but
        // no `tombstoned_at`. Opening it must add the column and stamp every
        // existing tombstone so it becomes GC-eligible from upgrade time.
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("pre_43.db");

        let legacy_pool = SqlitePool::connect_with(
            SqliteConnectOptions::new()
                .filename(&db_path)
                .create_if_missing(true),
        )
        .await
        .unwrap();

        legacy_pool
            .execute(
                "CREATE TABLE entries (
                    name TEXT PRIMARY KEY,
                    kind TEXT NOT NULL,
                    hash TEXT,
                    version TEXT NOT NULL,
                    deleted INTEGER NOT NULL DEFAULT 0
                )",
            )
            .await
            .unwrap();

        sqlx::query(
            "INSERT INTO entries (name, kind, hash, version, deleted) VALUES (?, ?, ?, ?, ?)",
        )
        .bind("dir/gone.txt")
        .bind("F")
        .bind(Option::<String>::None)
        .bind("{}")
        .bind(1_i64)
        .execute(&legacy_pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO entries (name, kind, hash, version, deleted) VALUES (?, ?, ?, ?, ?)",
        )
        .bind("dir/live.txt")
        .bind("F")
        .bind("abc123")
        .bind("{}")
        .bind(0_i64)
        .execute(&legacy_pool)
        .await
        .unwrap();
        legacy_pool.close().await;

        let db = SqliteDb::new(&db_path).await.unwrap();

        assert!(
            tombstoned_at(&db, "dir/gone.txt").await.is_some(),
            "existing tombstone must be backfilled with a timestamp"
        );
        assert_eq!(
            tombstoned_at(&db, "dir/live.txt").await,
            None,
            "live entries must not be stamped"
        );
    }
}
