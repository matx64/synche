use super::*;
use crate::model::{Kind, Version};
use crate::util::paths::RelativePath;
use ed25519_dalek::SigningKey;
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{Row, SqlitePool};

struct KeySigner(SigningKey);

impl Signer for KeySigner {
    fn sign(&self, msg: &[u8]) -> [u8; 64] {
        ed25519_dalek::Signer::sign(&self.0, msg).to_bytes()
    }
}

fn key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

fn device(seed: u8) -> DeviceId {
    DeviceId::from_bytes(key(seed).verifying_key().to_bytes())
}

async fn open_at(dir: &Path, now_ms: i64) -> Store {
    Store::open(
        dir,
        device(1),
        Arc::new(KeySigner(key(1))),
        now_ms,
        StoreLimits::default(),
    )
    .await
    .unwrap()
}

fn signed(seed: u8, nonce: [u8; 16]) -> VerifiedRecord {
    VerifiedRecord::verify(ReplicaRecord::sign(&key(seed), nonce)).unwrap()
}

fn folder_row(folder_id: FolderId) -> FolderRow {
    FolderRow {
        folder_id,
        name: "docs".to_string(),
        adoption_id: 42,
        index_id: 7,
        max_seq: 0,
        generation: 3,
        root_dev: 1,
        restore_pending: false,
        rejections_overflow: false,
        state: "active".to_string(),
    }
}

fn file(path: &str, version: &[(u64, u64)], deleted: bool) -> FileInfo {
    let version = Version::from_pairs(version.to_vec());
    FileInfo {
        path: RelativePath::try_new(path).unwrap(),
        kind: Kind::File,
        size: 3,
        mtime_ns: 1_000,
        executable: false,
        hash: (!deleted).then_some([0xaa; 32]),
        symlink_target: None,
        deleted,
        version,
        modified_by: device(1),
        seq: 1,
    }
}

#[tokio::test]
async fn store_contract() {
    let dir = tempfile::tempdir().unwrap();

    {
        let store = open_at(dir.path(), 1_000).await;
        let folder: FolderId = 0x11;
        store.upsert_folder(&folder_row(folder)).await.unwrap();

        store
            .put_file(folder, &file("docs/a.txt", &[(1, 1)], false), None, 1_000)
            .await
            .unwrap();
        let dead = file("docs/a.txt", &[(1, 2)], true);
        store.put_file(folder, &dead, None, 5_000).await.unwrap();
        let row = store
            .get_file(folder, &RelativePath::try_new("docs/a.txt").unwrap())
            .await
            .unwrap()
            .unwrap();
        assert!(row.file.deleted, "tombstone persisted");
        assert_eq!(row.tombstoned_at, Some(5_000), "fresh tombstone is stamped");

        store.put_file(folder, &dead, None, 9_000).await.unwrap();
        let row = store
            .get_file(folder, &RelativePath::try_new("docs/a.txt").unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            row.tombstoned_at,
            Some(5_000),
            "re-persisting a tombstone keeps its stamp"
        );

        let peer = device(2);
        store.insert_records(&[signed(2, [3u8; 16])]).await.unwrap();
        store
            .set_replicas_have(&peer, store.records_id(), 7)
            .await
            .unwrap();
        store.close().await;
    }

    {
        let store = open_at(dir.path(), 2_000).await;
        let folder: FolderId = 0x11;
        let row = store
            .get_file(folder, &RelativePath::try_new("docs/a.txt").unwrap())
            .await
            .unwrap()
            .unwrap();
        assert!(row.file.deleted, "tombstone survives restart");
        assert_eq!(row.tombstoned_at, Some(5_000), "stamp survives restart");
        let peer = device(2);
        let records = store.all_records().await.unwrap();
        assert_eq!(records.len(), 1, "foreign record survives restart");
        assert_eq!(
            store.replicas_have(&peer).await.unwrap(),
            Some((store.records_id(), 7)),
            "replicas_have survives restart"
        );
        let previous_records_id = store.records_id();
        let previous_generation = store.generation();
        store.close().await;

        std::fs::write(
            dir.path().join("generation"),
            format!("{}\n", previous_generation + 5),
        )
        .unwrap();

        let store = open_at(dir.path(), 3_000).await;
        assert_ne!(
            store.records_id(),
            previous_records_id,
            "generation file ahead of the store rotates records_id"
        );
        let on_disk = std::fs::read_to_string(dir.path().join("generation")).unwrap();
        assert_eq!(
            on_disk.trim(),
            store.generation().to_string(),
            "copies agree after open"
        );
        let rotated = store.rotate_records_id().await.unwrap();
        store.close().await;
        let store = open_at(dir.path(), 3_500).await;
        assert_eq!(
            store.records_id(),
            rotated,
            "an explicit records_id rotation persists"
        );
        store.close().await;

        std::fs::write(dir.path().join("generation"), "not a number\n").unwrap();
        let store = open_at(dir.path(), 4_000).await;
        assert_ne!(
            store.records_id(),
            rotated,
            "an unparseable generation file counts as ahead and rotates records_id"
        );
        let after_garbage_generation = store.generation();
        let after_garbage_records_id = store.records_id();
        assert!(
            after_garbage_generation < u64::MAX,
            "generation stays finite after an unparseable file"
        );
        let on_disk = std::fs::read_to_string(dir.path().join("generation")).unwrap();
        assert!(
            on_disk.trim().parse::<u64>().is_ok(),
            "the rewritten generation file is numeric"
        );
        store.close().await;

        std::fs::write(
            dir.path().join("generation"),
            format!("{}\n", after_garbage_generation + 5),
        )
        .unwrap();
        let store = open_at(dir.path(), 4_500).await;
        assert_ne!(
            store.records_id(),
            after_garbage_records_id,
            "a store older than the file is still detected after the recovery"
        );
        store.close().await;
    }

    {
        let dir = tempfile::tempdir().unwrap();
        let limits = StoreLimits {
            replica_cap: 8,
            ..StoreLimits::default()
        };
        let store = Store::open(
            dir.path(),
            device(1),
            Arc::new(KeySigner(key(1))),
            1_000,
            limits,
        )
        .await
        .unwrap();
        let bulk: Vec<VerifiedRecord> = (0..8u64)
            .map(|i| signed(1, i.to_le_bytes().repeat(2).try_into().unwrap()))
            .collect();
        store.insert_records(&bulk).await.unwrap();
        assert_eq!(
            store.record_count(&device(1)).await.unwrap(),
            8,
            "own record count at the cap"
        );
        let err = store.author_counter(10_000).await.unwrap_err();
        assert!(
            matches!(err, StoreError::ReplicaLimit),
            "no new replica at the cap, got {err:?}"
        );
        assert!(store.replica().await.is_none(), "no replica created");
        store.close().await;
    }

    {
        let dir = tempfile::tempdir().unwrap();
        let store = open_at(dir.path(), 1_000).await;
        let revoked = device(5);
        store.insert_records(&[signed(5, [9u8; 16])]).await.unwrap();
        assert_eq!(
            store.record_count(&revoked).await.unwrap(),
            1,
            "records of any key are stored whatever its trust"
        );
        let collisions = store
            .insert_records(&[signed(5, [9u8; 16]), signed(5, [10u8; 16])])
            .await
            .unwrap();
        assert!(
            collisions.is_empty(),
            "a duplicate in a batch is skipped, not reported as a collision"
        );
        assert_eq!(store.record_count(&revoked).await.unwrap(), 2);
        store.close().await;
    }

    {
        let dir = tempfile::tempdir().unwrap();
        let store = open_at(dir.path(), 1_000).await;
        let forged = signed(5, [20u8; 16]);
        let colliding_id = forged.replica_id();
        let pool = SqlitePool::connect_with(
            SqliteConnectOptions::new()
                .filename(dir.path().join("data.db"))
                .create_if_missing(false),
        )
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO replicas (replica, device, nonce, sig, rseq, last_ref)
             VALUES (?, ?, ?, ?, 1, NULL)",
        )
        .bind(colliding_id as i64)
        .bind([0xeeu8; 32].as_slice())
        .bind([0xffu8; 16].as_slice())
        .bind([0u8; 64].as_slice())
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;

        let mut unsigned = ReplicaRecord::sign(&key(5), [22u8; 16]);
        unsigned.sig[0] ^= 0x01;
        assert!(
            VerifiedRecord::verify(unsigned).is_err(),
            "a store only takes records whose signature checks out"
        );

        let valid = signed(5, [21u8; 16]);
        let collisions = store.insert_records(&[forged, valid]).await.unwrap();
        assert_eq!(
            collisions,
            vec![colliding_id],
            "the colliding record is reported without failing the batch"
        );
        assert_eq!(
            store.record_count(&device(5)).await.unwrap(),
            1,
            "the valid record of the batch is stored"
        );
        store.close().await;
    }

    {
        let dir = tempfile::tempdir().unwrap();
        let store = open_at(dir.path(), 1_000).await;
        store.close().await;
        let store = open_at(dir.path(), 2_000).await;
        store.close().await;
        let store = open_at(dir.path(), 3_000).await;
        store.close().await;
        let store = open_at(dir.path(), 4_000).await;
        assert_eq!(
            store.authoring_hold_off(),
            60_000,
            "fourth unclean open holds off"
        );
        let err = store.author_counter(4_000 + 30_000).await.unwrap_err();
        assert!(
            matches!(err, StoreError::HeldOff { .. }),
            "no replica during the holdoff"
        );
        assert!(store.replica().await.is_none());
        store.author_counter(4_000 + 61_000).await.unwrap();
        assert!(store.replica().await.is_some());
        store.shutdown_clean().await.unwrap();
        store.close().await;

        let store = open_at(dir.path(), 5_000).await;
        assert_eq!(
            store.authoring_hold_off(),
            0,
            "a clean shutdown resets the unclean counter"
        );
        store.mark_healthy().await.unwrap();
        store.close().await;
        let store = open_at(dir.path(), 6_000).await;
        assert_eq!(store.authoring_hold_off(), 0, "still clean after shutdown");
        store.close().await;
    }

    {
        let dir = tempfile::tempdir().unwrap();
        let store = open_at(dir.path(), 1_000).await;
        let folder: FolderId = 0x22;
        store.upsert_folder(&folder_row(folder)).await.unwrap();

        let mut seq_ten = file("a", &[(1, 10)], false);
        seq_ten.seq = 10;
        store.put_file(folder, &seq_ten, None, 1_000).await.unwrap();
        assert_eq!(store.folder_max_seq(folder).await.unwrap(), Some(10));
        let mut seq_seven = file("b", &[(1, 7)], false);
        seq_seven.seq = 7;
        store
            .put_file(folder, &seq_seven, None, 1_000)
            .await
            .unwrap();
        assert_eq!(
            store.folder_max_seq(folder).await.unwrap(),
            Some(10),
            "max_seq never decreases"
        );

        let peer = device(3);
        store.mark_records_sent(&peer, 100, 5).await.unwrap();
        store.mark_records_sent(&peer, 100, 3).await.unwrap();
        assert_eq!(
            store.records_sent(&peer).await.unwrap(),
            Some((100, 5)),
            "records_sent keeps the maximum"
        );
        store.mark_records_sent(&peer, 200, 2).await.unwrap();
        assert_eq!(
            store.records_sent(&peer).await.unwrap(),
            Some((200, 2)),
            "a different records_id replaces instead of maxing"
        );
        store.mark_index_sent(folder, &peer, 300, 9).await.unwrap();
        store.mark_index_sent(folder, &peer, 300, 4).await.unwrap();
        assert_eq!(
            store.index_sent(folder, &peer).await.unwrap(),
            Some((300, 9)),
            "index_sent keeps the maximum"
        );
        store.mark_index_sent(folder, &peer, 400, 1).await.unwrap();
        assert_eq!(
            store.index_sent(folder, &peer).await.unwrap(),
            Some((400, 1)),
            "a different index_id replaces instead of maxing"
        );
        store.close().await;
    }

    {
        let dir = tempfile::tempdir().unwrap();
        let store = open_at(dir.path(), 1_000).await;
        let folder: FolderId = 0x33;
        store.upsert_folder(&folder_row(folder)).await.unwrap();
        store
            .put_file(folder, &file("live", &[(1, 1)], false), None, 1_000)
            .await
            .unwrap();
        store
            .put_file(folder, &file("young", &[(1, 2)], true), None, 5_000)
            .await
            .unwrap();
        store
            .put_file(folder, &file("old", &[(1, 3)], true), None, 100)
            .await
            .unwrap();

        let deleted = store.gc_tombstones(folder, 1_000).await.unwrap();
        assert_eq!(deleted, 1, "GC deletes only tombstones past retention");
        let path = RelativePath::try_new;
        assert!(
            store
                .get_file(folder, &path("live").unwrap())
                .await
                .unwrap()
                .is_some(),
            "live rows survive GC"
        );
        let young = store
            .get_file(folder, &path("young").unwrap())
            .await
            .unwrap()
            .unwrap();
        assert!(young.file.deleted, "young tombstones survive GC");
        assert!(
            store
                .get_file(folder, &path("old").unwrap())
                .await
                .unwrap()
                .is_none(),
            "old tombstones are deleted"
        );
        store.close().await;
    }

    {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("data.db");
        let options = SqliteConnectOptions::new()
            .filename(&db_path)
            .create_if_missing(true);
        let pool = SqlitePool::connect_with(options).await.unwrap();
        sqlx::query("CREATE TABLE entries (name TEXT PRIMARY KEY)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO entries (name) VALUES ('legacy')")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;

        let store = open_at(dir.path(), 1_000).await;
        let bak = dir.path().join("data.db.0.0.x.bak");
        assert!(bak.exists(), "backup written");
        let pool = SqlitePool::connect_with(
            SqliteConnectOptions::new()
                .filename(&bak)
                .create_if_missing(false),
        )
        .await
        .unwrap();
        let legacy: i64 = sqlx::query("SELECT COUNT(*) AS n FROM entries")
            .fetch_one(&pool)
            .await
            .unwrap()
            .try_get("n")
            .unwrap();
        assert_eq!(legacy, 1, "the 0.0.x rows moved with the file");
        pool.close().await;
        assert_eq!(store.generation(), 1, "fresh store starts a new generation");
        store.close().await;

        let pool = SqlitePool::connect_with(
            SqliteConnectOptions::new()
                .filename(&db_path)
                .create_if_missing(false),
        )
        .await
        .unwrap();
        let fresh_entries: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'entries'",
        )
        .fetch_optional(&pool)
        .await
        .unwrap();
        let fresh_generation = store.generation();
        store.close().await;
        assert!(
            fresh_entries.is_none() && fresh_generation == 1,
            "the fresh store has no 0.0.x entries table and starts a new generation"
        );
        pool.close().await;
    }

    {
        let dir = tempfile::tempdir().unwrap();
        let store = open_at(dir.path(), 1_000).await;
        store.close().await;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let db_path = dir.path().join("data.db");
            std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o000)).unwrap();
            let err = Store::open(
                dir.path(),
                device(1),
                Arc::new(KeySigner(key(1))),
                2_000,
                StoreLimits::default(),
            )
            .await
            .unwrap_err();
            assert!(
                matches!(err, StoreError::Sql(_) | StoreError::Io(_)),
                "an unreadable store is an error, got {err:?}"
            );
            assert!(db_path.exists(), "the store stays in place");
            assert!(
                !dir.path().join("data.db.corrupt.bak").exists(),
                "no move-aside for permission errors"
            );
            std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
    }

    {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("data.db"), b"definitely not a sqlite file").unwrap();
        let store = open_at(dir.path(), 1_000).await;
        assert!(
            dir.path().join("data.db.corrupt.bak").exists(),
            "an unreadable data.db moves aside and a fresh store opens"
        );
        assert_eq!(
            store.generation(),
            1,
            "fresh store after the corrupt db moved aside"
        );
        store.close().await;
    }

    {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("generation.tmp")).unwrap();
        let err = Store::open(
            dir.path(),
            device(1),
            Arc::new(KeySigner(key(1))),
            1_000,
            StoreLimits::default(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, StoreError::Io(_)),
            "a failed outside write fails the open, got {err:?}"
        );
        assert!(
            !dir.path().join("generation").exists(),
            "the failed open writes no generation file"
        );
        let pool = SqlitePool::connect_with(
            SqliteConnectOptions::new()
                .filename(dir.path().join("data.db"))
                .create_if_missing(false),
        )
        .await
        .unwrap();
        for key in ["generation", "records_id", "unclean_opens"] {
            let row: Option<i64> = sqlx::query_scalar("SELECT 1 FROM meta WHERE key = ?")
                .bind(key)
                .fetch_optional(&pool)
                .await
                .unwrap();
            assert!(
                row.is_none(),
                "meta key {key} is not committed past a failed outside write"
            );
        }
        pool.close().await;
    }

    {
        let dir = tempfile::tempdir().unwrap();
        let store = open_at(dir.path(), 1_000).await;
        store.close().await;
        let db_path = dir.path().join("data.db");
        let mut bytes = std::fs::read(&db_path).unwrap();
        assert!(bytes.len() > 4096, "the store spans more than one page");
        for byte in &mut bytes[4096..] {
            *byte = 0xff;
        }
        std::fs::write(&db_path, &bytes).unwrap();

        let store = open_at(dir.path(), 2_000).await;
        assert!(
            dir.path().join("data.db.corrupt.bak").exists(),
            "corruption beyond page 1 moves the store aside"
        );
        assert_eq!(
            store.generation(),
            2,
            "a fresh store opens over it, ahead of the leftover generation file"
        );
        store.close().await;
    }

    {
        let dir = tempfile::tempdir().unwrap();
        let store = open_at(dir.path(), 1_000).await;
        let generation = store.generation();
        store.close().await;

        let db_path = dir.path().join("data.db");
        let pool = SqlitePool::connect_with(
            SqliteConnectOptions::new()
                .filename(&db_path)
                .create_if_missing(false),
        )
        .await
        .unwrap();
        let newer = SCHEMA_VERSION + 1;
        sqlx::query(
            "INSERT INTO meta (key, value) VALUES ('schema_version', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(newer)
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;

        let err = Store::open(
            dir.path(),
            device(1),
            Arc::new(KeySigner(key(1))),
            2_000,
            StoreLimits::default(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, StoreError::NewerSchema { found, .. } if found == newer),
            "newer schema_version is fatal, got {err:?}"
        );
        let on_disk = std::fs::read_to_string(dir.path().join("generation")).unwrap();
        assert_eq!(
            on_disk.trim(),
            generation.to_string(),
            "the fatal open leaves the generation file untouched"
        );
    }
}
