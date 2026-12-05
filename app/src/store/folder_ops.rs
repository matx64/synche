use super::queries::{file_row_from_row, folder_to_blob, kind_to_int, shape_error, u128_to_blob};
use super::{FileRow, FolderCounts, FolderRow, Store, StoreError};
use crate::model::{DeviceId, FileInfo, FolderId, ReplicaId};
use crate::util::hash::FileSignature;
use crate::util::paths::RelativePath;
use sqlx::sqlite::SqliteRow;
use sqlx::{Row, Sqlite, Transaction};

#[derive(Debug, Clone)]
pub struct FileWrite {
    pub file: FileInfo,
    pub local_sig: Option<FileSignature>,
    pub ignored: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct NeedWrite {
    pub path: RelativePath,
    pub state: String,
    pub target: FileInfo,
    pub copy_of: Option<RelativePath>,
    pub attempts: u32,
    pub next_retry_at: i64,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NeedRow {
    pub path: RelativePath,
    pub state: String,
    pub target: FileInfo,
    pub copy_of: Option<RelativePath>,
    pub attempts: u32,
    pub next_retry_at: i64,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ItemErrorRow {
    pub path: RelativePath,
    pub error: String,
    pub since: i64,
}

pub struct FolderTx {
    tx: Transaction<'static, Sqlite>,
    folder_id: FolderId,
}

fn need_row_from_row(row: &SqliteRow) -> Result<NeedRow, StoreError> {
    let path: String = row.try_get("path")?;
    let state: String = row.try_get("state")?;
    let target: Vec<u8> = row.try_get("target")?;
    let copy_of: Option<String> = row.try_get("copy_of")?;
    let attempts: i64 = row.try_get("attempts")?;
    let next_retry_at: i64 = row.try_get("next_retry_at")?;
    let last_error: Option<String> = row.try_get("last_error")?;
    Ok(NeedRow {
        path: RelativePath::try_from(path.as_str()).map_err(|_| StoreError::Io(shape_error()))?,
        state,
        target: decode_target(&target)?,
        copy_of: copy_of
            .map(|c| RelativePath::try_from(c.as_str()))
            .transpose()
            .map_err(|_| StoreError::Io(shape_error()))?,
        attempts: attempts as u32,
        next_retry_at,
        last_error,
    })
}

fn decode_target(bytes: &[u8]) -> Result<FileInfo, StoreError> {
    postcard::from_bytes(bytes).map_err(StoreError::Encoding)
}

fn encode_target(file: &FileInfo) -> Result<Vec<u8>, StoreError> {
    Ok(postcard::to_allocvec(file)?)
}

impl Store {
    pub async fn begin_folder_tx(&self, folder_id: FolderId) -> Result<FolderTx, StoreError> {
        let tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        Ok(FolderTx { tx, folder_id })
    }

    pub async fn folder_row(&self, folder_id: FolderId) -> Result<Option<FolderRow>, StoreError> {
        let row = sqlx::query(
            "SELECT folder_id, name, adoption_id, index_id, max_seq, generation, root_dev,
                    restore_pending, rejections_overflow, state
             FROM folders WHERE folder_id = ?",
        )
        .bind(folder_to_blob(folder_id).as_slice())
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let adoption: Vec<u8> = row.try_get("adoption_id")?;
        let adoption_bytes: [u8; 16] = adoption
            .try_into()
            .map_err(|_| StoreError::Io(shape_error()))?;
        Ok(Some(FolderRow {
            folder_id,
            name: row.try_get("name")?,
            adoption_id: u128::from_le_bytes(adoption_bytes),
            index_id: row.try_get::<i64, _>("index_id")? as u64,
            max_seq: row.try_get::<i64, _>("max_seq")? as u64,
            generation: row.try_get::<i64, _>("generation")? as u64,
            root_dev: row.try_get::<i64, _>("root_dev")? as u64,
            restore_pending: row.try_get::<i64, _>("restore_pending")? != 0,
            rejections_overflow: row.try_get::<i64, _>("rejections_overflow")? != 0,
            state: row.try_get("state")?,
        }))
    }

    pub async fn all_folders(&self) -> Result<Vec<FolderRow>, StoreError> {
        let rows = sqlx::query(
            "SELECT folder_id, name, adoption_id, index_id, max_seq, generation, root_dev,
                    restore_pending, rejections_overflow, state
             FROM folders ORDER BY folder_id",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let id_blob: Vec<u8> = row.try_get("folder_id")?;
            let id_bytes: [u8; 16] = id_blob
                .as_slice()
                .try_into()
                .map_err(|_| StoreError::Io(shape_error()))?;
            let folder_id = u128::from_le_bytes(id_bytes);
            let adoption: Vec<u8> = row.try_get("adoption_id")?;
            let adoption_bytes: [u8; 16] = adoption
                .try_into()
                .map_err(|_| StoreError::Io(shape_error()))?;
            out.push(FolderRow {
                folder_id,
                name: row.try_get("name")?,
                adoption_id: u128::from_le_bytes(adoption_bytes),
                index_id: row.try_get::<i64, _>("index_id")? as u64,
                max_seq: row.try_get::<i64, _>("max_seq")? as u64,
                generation: row.try_get::<i64, _>("generation")? as u64,
                root_dev: row.try_get::<i64, _>("root_dev")? as u64,
                restore_pending: row.try_get::<i64, _>("restore_pending")? != 0,
                rejections_overflow: row.try_get::<i64, _>("rejections_overflow")? != 0,
                state: row.try_get("state")?,
            });
        }
        Ok(out)
    }

    pub async fn purge_folder(&self, folder_id: FolderId) -> Result<(), StoreError> {
        let blob = folder_to_blob(folder_id);
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        for table in [
            "DELETE FROM files WHERE folder_id = ?",
            "DELETE FROM needs WHERE folder_id = ?",
            "DELETE FROM progress WHERE folder_id = ?",
            "DELETE FROM item_errors WHERE folder_id = ?",
            "DELETE FROM h2_rejections WHERE folder_id = ?",
            "DELETE FROM vouches WHERE folder_id = ?",
            "DELETE FROM index_sent WHERE folder_id = ?",
            "DELETE FROM shares WHERE folder_id = ?",
            "DELETE FROM folders WHERE folder_id = ?",
        ] {
            sqlx::query(table)
                .bind(blob.as_slice())
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn set_share(
        &self,
        folder_id: FolderId,
        device: DeviceId,
        on: bool,
    ) -> Result<(), StoreError> {
        if on {
            sqlx::query("INSERT OR IGNORE INTO shares (folder_id, device) VALUES (?, ?)")
                .bind(folder_to_blob(folder_id).as_slice())
                .bind(device.as_bytes().as_slice())
                .execute(&self.pool)
                .await?;
        } else {
            sqlx::query("DELETE FROM shares WHERE folder_id = ? AND device = ?")
                .bind(folder_to_blob(folder_id).as_slice())
                .bind(device.as_bytes().as_slice())
                .execute(&self.pool)
                .await?;
        }
        Ok(())
    }

    pub async fn shares_for(&self, folder_id: FolderId) -> Result<Vec<DeviceId>, StoreError> {
        let rows = sqlx::query("SELECT device FROM shares WHERE folder_id = ?")
            .bind(folder_to_blob(folder_id).as_slice())
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .into_iter()
            .filter_map(|row| row.try_get::<Vec<u8>, _>("device").ok())
            .filter_map(|bytes| {
                let array: [u8; 32] = bytes.as_slice().try_into().ok()?;
                Some(DeviceId::from_bytes(array))
            })
            .collect())
    }

    pub async fn all_shares(&self) -> Result<Vec<(FolderId, DeviceId)>, StoreError> {
        let rows = sqlx::query("SELECT folder_id, device FROM shares")
            .fetch_all(&self.pool)
            .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let folder_blob: Vec<u8> = row.try_get("folder_id")?;
            let device_blob: Vec<u8> = row.try_get("device")?;
            let (folder, device) = match (
                <[u8; 16]>::try_from(folder_blob.as_slice()),
                <[u8; 32]>::try_from(device_blob.as_slice()),
            ) {
                (Ok(folder), Ok(device)) => {
                    (u128::from_le_bytes(folder), DeviceId::from_bytes(device))
                }
                _ => continue,
            };
            out.push((folder, device));
        }
        Ok(out)
    }

    pub async fn folder_counts(&self, folder_id: FolderId) -> Result<FolderCounts, StoreError> {
        let row = sqlx::query(
            "SELECT
               (SELECT COUNT(*) FROM files WHERE folder_id = ? AND deleted = 0 AND ignored = 0) AS items,
               (SELECT COUNT(*) FROM needs WHERE folder_id = ?) AS needs,
               (SELECT COUNT(*) FROM item_errors WHERE folder_id = ?)
                 + (SELECT COUNT(*) FROM needs WHERE folder_id = ? AND state = 'failed') AS errors",
        )
        .bind(folder_to_blob(folder_id).as_slice())
        .bind(folder_to_blob(folder_id).as_slice())
        .bind(folder_to_blob(folder_id).as_slice())
        .bind(folder_to_blob(folder_id).as_slice())
        .fetch_one(&self.pool)
        .await?;
        Ok(FolderCounts {
            items: row.try_get::<i64, _>("items")? as u64,
            needs: row.try_get::<i64, _>("needs")? as u64,
            errors: row.try_get::<i64, _>("errors")? as u64,
        })
    }

    pub async fn conflict_rows(&self, folder_id: FolderId) -> Result<Vec<FileRow>, StoreError> {
        let rows = sqlx::query(
            "SELECT folder_id, path, kind, size, mtime_ns, executable, hash, symlink_target,
                    deleted, version, modified_by, seq, local_sig, ignored, tombstoned_at
             FROM files
             WHERE folder_id = ? AND deleted = 0 AND path LIKE '%\\_CONFLICT\\_%' ESCAPE '\\'
             ORDER BY seq",
        )
        .bind(folder_to_blob(folder_id).as_slice())
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|row| file_row_from_row(&row))
            .collect::<Result<Vec<_>, _>>()
    }

    pub async fn failed_needs(&self, folder_id: FolderId) -> Result<Vec<NeedRow>, StoreError> {
        Ok(self
            .needs_for_folder(folder_id)
            .await?
            .into_iter()
            .filter(|need| need.state == "failed")
            .collect())
    }

    pub async fn files_for_folder(&self, folder_id: FolderId) -> Result<Vec<FileRow>, StoreError> {
        self.files_above_seq(folder_id, 0, i64::MAX).await
    }

    pub async fn files_above_seq(
        &self,
        folder_id: FolderId,
        seq: u64,
        limit: i64,
    ) -> Result<Vec<FileRow>, StoreError> {
        let rows = sqlx::query(
            "SELECT path, kind, size, mtime_ns, executable, hash, symlink_target, deleted,
                    version, modified_by, seq, local_sig, ignored, tombstoned_at
             FROM files WHERE folder_id = ? AND seq > ? ORDER BY seq LIMIT ?",
        )
        .bind(folder_to_blob(folder_id).as_slice())
        .bind(seq as i64)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(file_row_from_row(row)?);
        }
        Ok(out)
    }

    pub async fn files_under_prefix(
        &self,
        folder_id: FolderId,
        prefix: &RelativePath,
    ) -> Result<Vec<FileRow>, StoreError> {
        let pattern = format!("{}/", prefix.as_str());
        let rows = sqlx::query(
            "SELECT path, kind, size, mtime_ns, executable, hash, symlink_target, deleted,
                    version, modified_by, seq, local_sig, ignored, tombstoned_at
             FROM files WHERE folder_id = ? AND path >= ? AND path < ?
               AND length(path) > ? AND substr(path, 1, ?) = ?",
        )
        .bind(folder_to_blob(folder_id).as_slice())
        .bind(&pattern)
        .bind(format!("{}0", prefix.as_str()))
        .bind(pattern.len() as i64)
        .bind(pattern.len() as i64)
        .bind(&pattern)
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(file_row_from_row(row)?);
        }
        Ok(out)
    }

    pub async fn live_files_with_hash(
        &self,
        folder_id: FolderId,
        hash: &[u8; 32],
        limit: i64,
    ) -> Result<Vec<(RelativePath, Option<FileSignature>, u64)>, StoreError> {
        let rows = sqlx::query(
            "SELECT path, local_sig, size FROM files
             WHERE folder_id = ? AND hash = ? AND deleted = 0 AND ignored = 0
             ORDER BY seq LIMIT ?",
        )
        .bind(folder_to_blob(folder_id).as_slice())
        .bind(hash.as_slice())
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            let path: String = row.try_get("path")?;
            let size: i64 = row.try_get("size")?;
            let local_sig: Option<Vec<u8>> = row.try_get("local_sig")?;
            out.push((
                RelativePath::try_from(path.as_str()).map_err(|_| StoreError::Io(shape_error()))?,
                local_sig
                    .map(|bytes| postcard::from_bytes::<FileSignature>(&bytes))
                    .transpose()?,
                size as u64,
            ));
        }
        Ok(out)
    }

    pub async fn live_descendants(
        &self,
        folder_id: FolderId,
        dir: &RelativePath,
        limit: usize,
    ) -> Result<Vec<String>, StoreError> {
        let prefix = format!("{}/", dir.as_str());
        let len = prefix.len() as i64 + 1;
        let rows = sqlx::query(
            "SELECT path FROM files
             WHERE folder_id = ? AND deleted = 0 AND ignored = 0
               AND length(path) >= ? AND substr(path, 1, ?) = ?
             LIMIT ?",
        )
        .bind(folder_to_blob(folder_id).as_slice())
        .bind(len)
        .bind(prefix.len() as i64)
        .bind(&prefix)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| row.try_get::<String, _>("path").map_err(StoreError::from))
            .collect()
    }

    pub async fn needs_for_folder(&self, folder_id: FolderId) -> Result<Vec<NeedRow>, StoreError> {
        let rows = sqlx::query(
            "SELECT path, state, target, copy_of, attempts, next_retry_at, last_error
             FROM needs WHERE folder_id = ? ORDER BY path",
        )
        .bind(folder_to_blob(folder_id).as_slice())
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(need_row_from_row(row)?);
        }
        Ok(out)
    }

    pub async fn item_errors_for_folder(
        &self,
        folder_id: FolderId,
    ) -> Result<Vec<ItemErrorRow>, StoreError> {
        let rows = sqlx::query("SELECT path, error, since FROM item_errors WHERE folder_id = ?")
            .bind(folder_to_blob(folder_id).as_slice())
            .fetch_all(&self.pool)
            .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            let path: String = row.try_get("path")?;
            out.push(ItemErrorRow {
                path: RelativePath::try_from(path.as_str())
                    .map_err(|_| StoreError::Io(shape_error()))?,
                error: row.try_get("error")?,
                since: row.try_get("since")?,
            });
        }
        Ok(out)
    }

    pub async fn progress_for(
        &self,
        folder_id: FolderId,
        device: &DeviceId,
    ) -> Result<Option<(u64, u64)>, StoreError> {
        let row =
            sqlx::query("SELECT index_id, seq FROM progress WHERE folder_id = ? AND device = ?")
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

    pub async fn set_progress(
        &self,
        folder_id: FolderId,
        device: &DeviceId,
        index_id: u64,
        seq: u64,
    ) -> Result<(), StoreError> {
        let mut tx = self.begin_folder_tx(folder_id).await?;
        tx.set_progress(device, index_id, seq).await?;
        tx.commit().await
    }

    pub async fn log_h2_rejection(
        &self,
        folder_id: FolderId,
        replica: ReplicaId,
        device: Option<&DeviceId>,
    ) -> Result<(), StoreError> {
        let cap = self.limits.rejection_log_cap;
        let mut tx = self.begin_folder_tx(folder_id).await?;
        tx.log_rejection(replica, device, cap).await?;
        tx.commit().await
    }

    pub async fn live_files_under_prefix(
        &self,
        folder_id: FolderId,
        prefix: &RelativePath,
    ) -> Result<Vec<FileInfo>, StoreError> {
        let pattern = format!("{}/", prefix.as_str());
        let rows = sqlx::query(
            "SELECT path, kind, size, mtime_ns, executable, hash, symlink_target, deleted,
                    version, modified_by, seq, local_sig, ignored, tombstoned_at
             FROM files WHERE folder_id = ? AND deleted = 0
               AND (path = ? OR (length(path) >= ? AND substr(path, 1, ?) = ?))",
        )
        .bind(folder_to_blob(folder_id).as_slice())
        .bind(prefix.as_str())
        .bind(pattern.len() as i64)
        .bind(pattern.len() as i64)
        .bind(&pattern)
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(file_row_from_row(row)?.file);
        }
        Ok(out)
    }

    pub async fn live_files_in_dir(
        &self,
        folder_id: FolderId,
        dir: Option<&RelativePath>,
    ) -> Result<Vec<FileInfo>, StoreError> {
        let prefix = dir.map(|d| format!("{}/", d.as_str())).unwrap_or_default();
        let rows = sqlx::query(
            "SELECT path, kind, size, mtime_ns, executable, hash, symlink_target, deleted,
                    version, modified_by, seq, local_sig, ignored, tombstoned_at
             FROM files WHERE folder_id = ? AND deleted = 0
               AND substr(path, 1, ?) = ? AND instr(substr(path, ? + 1), '/') = 0",
        )
        .bind(folder_to_blob(folder_id).as_slice())
        .bind(prefix.len() as i64)
        .bind(&prefix)
        .bind(prefix.len() as i64)
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(file_row_from_row(row)?.file);
        }
        Ok(out)
    }

    pub async fn set_folder_state_now(
        &self,
        folder_id: FolderId,
        state: &str,
    ) -> Result<(), StoreError> {
        sqlx::query("UPDATE folders SET state = ? WHERE folder_id = ?")
            .bind(state)
            .bind(folder_to_blob(folder_id).as_slice())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn touch_replicas(
        &self,
        replicas: &[ReplicaId],
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        for replica in replicas {
            sqlx::query("UPDATE replicas SET last_ref = ? WHERE replica = ? AND last_ref IS NULL")
                .bind(now_ms)
                .bind(*replica as i64)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

impl FolderTx {
    pub async fn put_files(
        &mut self,
        writes: &[FileWrite],
        seqs: &[u64],
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let folder = folder_to_blob(self.folder_id);
        for (write, &seq) in writes.iter().zip(seqs) {
            let file = &write.file;
            let version = postcard::to_allocvec(&file.version.to_pairs())?;
            let local_sig = match write.local_sig {
                Some(sig) => Some(postcard::to_allocvec(&sig)?),
                None => None,
            };
            sqlx::query(
                "INSERT INTO files (folder_id, path, kind, size, mtime_ns, executable, hash,
                                    symlink_target, deleted, version, modified_by, seq, local_sig,
                                    ignored, tombstoned_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, COALESCE(?, 0),
                         CASE WHEN ? THEN ? ELSE NULL END)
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
                    ignored = CASE WHEN excluded.ignored IS NULL
                        THEN COALESCE(files.ignored, 0) ELSE excluded.ignored END,
                    tombstoned_at = CASE WHEN excluded.deleted != 0
                        THEN COALESCE(files.tombstoned_at, excluded.tombstoned_at)
                        ELSE NULL END",
            )
            .bind(folder.as_slice())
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
            .bind(seq as i64)
            .bind(local_sig.as_deref())
            .bind(write.ignored.map(|f| f as i64))
            .bind(file.deleted)
            .bind(now_ms)
            .execute(&mut *self.tx)
            .await?;
            sqlx::query("UPDATE folders SET max_seq = MAX(max_seq, ?) WHERE folder_id = ?")
                .bind(seq as i64)
                .bind(folder.as_slice())
                .execute(&mut *self.tx)
                .await?;
        }
        Ok(())
    }

    pub async fn set_local_sigs(
        &mut self,
        sigs: &[(RelativePath, FileSignature)],
    ) -> Result<(), StoreError> {
        let folder = folder_to_blob(self.folder_id);
        for (path, sig) in sigs {
            let bytes = postcard::to_allocvec(sig)?;
            sqlx::query("UPDATE files SET local_sig = ? WHERE folder_id = ? AND path = ?")
                .bind(bytes.as_slice())
                .bind(folder.as_slice())
                .bind(path.as_str())
                .execute(&mut *self.tx)
                .await?;
        }
        Ok(())
    }

    pub async fn set_ignored(
        &mut self,
        paths: &[RelativePath],
        ignored: bool,
    ) -> Result<(), StoreError> {
        let folder = folder_to_blob(self.folder_id);
        for path in paths {
            sqlx::query("UPDATE files SET ignored = ? WHERE folder_id = ? AND path = ?")
                .bind(ignored)
                .bind(folder.as_slice())
                .bind(path.as_str())
                .execute(&mut *self.tx)
                .await?;
        }
        Ok(())
    }

    pub async fn drop_rows(&mut self, paths: &[RelativePath]) -> Result<(), StoreError> {
        let folder = folder_to_blob(self.folder_id);
        for path in paths {
            sqlx::query("DELETE FROM files WHERE folder_id = ? AND path = ?")
                .bind(folder.as_slice())
                .bind(path.as_str())
                .execute(&mut *self.tx)
                .await?;
        }
        Ok(())
    }

    pub async fn put_need(&mut self, need: &NeedWrite) -> Result<(), StoreError> {
        let target = encode_target(&need.target)?;
        sqlx::query(
            "INSERT INTO needs (folder_id, path, state, target, copy_of, attempts, next_retry_at, last_error)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(folder_id, path) DO UPDATE SET
                state = excluded.state,
                target = excluded.target,
                copy_of = excluded.copy_of,
                attempts = excluded.attempts,
                next_retry_at = excluded.next_retry_at,
                last_error = excluded.last_error",
        )
        .bind(folder_to_blob(self.folder_id).as_slice())
        .bind(need.path.as_str())
        .bind(&need.state)
        .bind(target.as_slice())
        .bind(need.copy_of.as_ref().map(|p| p.as_str()))
        .bind(need.attempts as i64)
        .bind(need.next_retry_at)
        .bind(need.last_error.as_deref())
        .execute(&mut *self.tx)
        .await?;
        Ok(())
    }

    pub async fn delete_need(&mut self, path: &RelativePath) -> Result<(), StoreError> {
        sqlx::query("DELETE FROM needs WHERE folder_id = ? AND path = ?")
            .bind(folder_to_blob(self.folder_id).as_slice())
            .bind(path.as_str())
            .execute(&mut *self.tx)
            .await?;
        Ok(())
    }

    pub async fn put_item_error(
        &mut self,
        path: &RelativePath,
        error: &str,
        since: i64,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO item_errors (folder_id, path, error, since) VALUES (?, ?, ?, ?)
             ON CONFLICT(folder_id, path) DO UPDATE SET error = excluded.error, since = excluded.since",
        )
        .bind(folder_to_blob(self.folder_id).as_slice())
        .bind(path.as_str())
        .bind(error)
        .bind(since)
        .execute(&mut *self.tx)
        .await?;
        Ok(())
    }

    pub async fn delete_item_error(&mut self, path: &RelativePath) -> Result<(), StoreError> {
        sqlx::query("DELETE FROM item_errors WHERE folder_id = ? AND path = ?")
            .bind(folder_to_blob(self.folder_id).as_slice())
            .bind(path.as_str())
            .execute(&mut *self.tx)
            .await?;
        Ok(())
    }

    pub async fn set_progress(
        &mut self,
        device: &DeviceId,
        index_id: u64,
        seq: u64,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO progress (folder_id, device, index_id, seq) VALUES (?, ?, ?, ?)
             ON CONFLICT(folder_id, device) DO UPDATE SET
                index_id = excluded.index_id, seq = excluded.seq",
        )
        .bind(folder_to_blob(self.folder_id).as_slice())
        .bind(device.as_bytes().as_slice())
        .bind(index_id as i64)
        .bind(seq as i64)
        .execute(&mut *self.tx)
        .await?;
        Ok(())
    }

    pub async fn delete_progress(&mut self) -> Result<(), StoreError> {
        sqlx::query("DELETE FROM progress WHERE folder_id = ?")
            .bind(folder_to_blob(self.folder_id).as_slice())
            .execute(&mut *self.tx)
            .await?;
        Ok(())
    }

    pub async fn log_rejection(
        &mut self,
        replica: ReplicaId,
        device: Option<&DeviceId>,
        cap: usize,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO h2_rejections (folder_id, replica, device) VALUES (?, ?, ?)
             ON CONFLICT(folder_id, replica) DO UPDATE SET device = excluded.device",
        )
        .bind(folder_to_blob(self.folder_id).as_slice())
        .bind(replica as i64)
        .bind(device.map(|d| d.as_bytes().as_slice()))
        .execute(&mut *self.tx)
        .await?;
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM h2_rejections WHERE folder_id = ?")
                .bind(folder_to_blob(self.folder_id).as_slice())
                .fetch_one(&mut *self.tx)
                .await?;
        if count as usize > cap {
            sqlx::query("DELETE FROM h2_rejections WHERE folder_id = ?")
                .bind(folder_to_blob(self.folder_id).as_slice())
                .execute(&mut *self.tx)
                .await?;
            sqlx::query("UPDATE folders SET rejections_overflow = 1 WHERE folder_id = ?")
                .bind(folder_to_blob(self.folder_id).as_slice())
                .execute(&mut *self.tx)
                .await?;
        }
        Ok(())
    }

    pub async fn clear_rejections(&mut self) -> Result<(), StoreError> {
        sqlx::query("DELETE FROM h2_rejections WHERE folder_id = ?")
            .bind(folder_to_blob(self.folder_id).as_slice())
            .execute(&mut *self.tx)
            .await?;
        Ok(())
    }

    pub async fn clear_rejections_overflow(&mut self) -> Result<(), StoreError> {
        sqlx::query("UPDATE folders SET rejections_overflow = 0 WHERE folder_id = ?")
            .bind(folder_to_blob(self.folder_id).as_slice())
            .execute(&mut *self.tx)
            .await?;
        Ok(())
    }

    pub async fn set_folder_state(&mut self, state: &str) -> Result<(), StoreError> {
        sqlx::query("UPDATE folders SET state = ? WHERE folder_id = ?")
            .bind(state)
            .bind(folder_to_blob(self.folder_id).as_slice())
            .execute(&mut *self.tx)
            .await?;
        Ok(())
    }

    pub async fn set_folder_flags(
        &mut self,
        restore_pending: bool,
        root_dev: Option<u64>,
        generation: Option<u64>,
        index_id: Option<u64>,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "UPDATE folders SET
                restore_pending = ?,
                root_dev = COALESCE(?, root_dev),
                generation = MAX(generation, COALESCE(?, 0)),
                index_id = COALESCE(?, index_id)
             WHERE folder_id = ?",
        )
        .bind(restore_pending as i64)
        .bind(root_dev.map(|d| d as i64))
        .bind(generation.map(|g| g as i64))
        .bind(index_id.map(|i| i as i64))
        .bind(folder_to_blob(self.folder_id).as_slice())
        .execute(&mut *self.tx)
        .await?;
        Ok(())
    }

    pub async fn replace_folder_identity(
        &mut self,
        adoption_id: u128,
        index_id: u64,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "UPDATE folders SET adoption_id = ?, index_id = ?, restore_pending = 0,
                                rejections_overflow = 0 WHERE folder_id = ?",
        )
        .bind(u128_to_blob(adoption_id).as_slice())
        .bind(index_id as i64)
        .bind(folder_to_blob(self.folder_id).as_slice())
        .execute(&mut *self.tx)
        .await?;
        sqlx::query("DELETE FROM files WHERE folder_id = ?")
            .bind(folder_to_blob(self.folder_id).as_slice())
            .execute(&mut *self.tx)
            .await?;
        sqlx::query("DELETE FROM needs WHERE folder_id = ?")
            .bind(folder_to_blob(self.folder_id).as_slice())
            .execute(&mut *self.tx)
            .await?;
        sqlx::query("DELETE FROM progress WHERE folder_id = ?")
            .bind(folder_to_blob(self.folder_id).as_slice())
            .execute(&mut *self.tx)
            .await?;
        sqlx::query("DELETE FROM item_errors WHERE folder_id = ?")
            .bind(folder_to_blob(self.folder_id).as_slice())
            .execute(&mut *self.tx)
            .await?;
        sqlx::query("DELETE FROM h2_rejections WHERE folder_id = ?")
            .bind(folder_to_blob(self.folder_id).as_slice())
            .execute(&mut *self.tx)
            .await?;
        Ok(())
    }

    pub async fn ensure_folder_row(&mut self, name: &str) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO folders (folder_id, name, adoption_id, index_id, max_seq, generation, root_dev,
                                  restore_pending, rejections_overflow, state)
             VALUES (?, ?, x'00000000000000000000000000000000', 0, 0, 0, 0, 0, 0, 'scanning')
             ON CONFLICT(folder_id) DO NOTHING",
        )
        .bind(folder_to_blob(self.folder_id).as_slice())
        .bind(name)
        .execute(&mut *self.tx)
        .await?;
        Ok(())
    }

    pub async fn commit(self) -> Result<(), StoreError> {
        self.tx.commit().await?;
        Ok(())
    }
}
