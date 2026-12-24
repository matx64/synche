use super::queries::{
    file_row_from_row, folder_to_blob, folder_version_axes, kind_to_int, meta_u64, meta_u64_in_tx,
    random_u64, set_meta_u64, set_meta_u64_in_tx, u128_to_blob,
};
use super::{FileRow, FolderRow, Store, StoreError};
use crate::model::{DeviceId, FileInfo, FolderId, Kind, ReplicaId};
use crate::util::hash::FileSignature;
use crate::util::paths::RelativePath;
use sqlx::Row;

impl Store {
    pub async fn vouches_version(&self) -> Result<u64, StoreError> {
        Ok(meta_u64(&self.pool, "vouches_version").await?.unwrap_or(0))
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
        let axes = folder_version_axes(&self.pool, folder_id).await?;
        let replica_rows = sqlx::query("SELECT replica, device FROM replicas")
            .fetch_all(&self.pool)
            .await?;
        for row in replica_rows {
            let replica = row.try_get::<i64, _>("replica")? as ReplicaId;
            let device: Vec<u8> = row.try_get("device")?;
            if axes.contains(&replica)
                && let Ok(bytes) = <[u8; 32]>::try_from(device.as_slice())
            {
                out.insert(DeviceId::from_bytes(bytes));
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
            "DELETE FROM files WHERE folder_id = ? AND deleted = 1
             AND tombstoned_at IS NOT NULL AND tombstoned_at < ?
             AND NOT EXISTS (SELECT 1 FROM git_worktrees w WHERE w.folder_id = files.folder_id
                             AND w.removed = 0 AND files.kind = ?
                             AND (w.path = files.path
                               OR (files.path > w.path || '/' AND files.path < w.path || '0')))",
        )
        .bind(folder_to_blob(folder_id).as_slice())
        .bind(cutoff_ms)
        .bind(kind_to_int(Kind::Dir))
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }
}
