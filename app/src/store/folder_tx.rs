use super::folder_ops::{FileWrite, NeedWrite};
use super::queries::{folder_to_blob, kind_to_int, u128_to_blob};
use super::{Store, StoreError};
use crate::model::{DeviceId, FileInfo, FolderId, ReplicaId};
use crate::util::hash::FileSignature;
use crate::util::paths::RelativePath;
use sqlx::{Sqlite, Transaction};

pub struct FolderTx {
    tx: Transaction<'static, Sqlite>,
    folder_id: FolderId,
}

fn encode_target(file: &FileInfo) -> Result<Vec<u8>, StoreError> {
    Ok(postcard::to_allocvec(file)?)
}

impl Store {
    pub async fn begin_folder_tx(&self, folder_id: FolderId) -> Result<FolderTx, StoreError> {
        let tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        Ok(FolderTx { tx, folder_id })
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

    pub async fn save_worktree_link(
        &mut self,
        link: &crate::folder::links::Link,
    ) -> Result<(), StoreError> {
        super::worktree_links::write_link(&mut *self.tx, link).await
    }

    pub async fn set_folder_root(&mut self, path: Option<&str>) -> Result<(), StoreError> {
        let blob = folder_to_blob(self.folder_id);
        sqlx::query("DELETE FROM folder_roots WHERE folder_id = ?")
            .bind(blob.as_slice())
            .execute(&mut *self.tx)
            .await?;
        if let Some(path) = path {
            sqlx::query("INSERT INTO folder_roots (folder_id, path) VALUES (?, ?)")
                .bind(blob.as_slice())
                .bind(path)
                .execute(&mut *self.tx)
                .await?;
        }
        Ok(())
    }

    pub async fn commit(self) -> Result<(), StoreError> {
        self.tx.commit().await?;
        Ok(())
    }
}
