use super::{Store, StoreError};
use crate::model::{DeviceId, FolderId};
use sqlx::Row;

impl Store {
    pub async fn git_stamp(
        &self,
        folder_id: FolderId,
        repo: &str,
    ) -> Result<Option<(i64, Vec<u8>, String, String)>, StoreError> {
        let row = sqlx::query(
            "SELECT counter, device, head_kind, head_name FROM git_stamps
             WHERE folder_id = ? AND repo = ?",
        )
        .bind(super::queries::folder_to_blob(folder_id).as_slice())
        .bind(repo)
        .fetch_optional(&self.pool)
        .await?;
        row.map(|row| {
            Ok((
                row.try_get::<i64, _>("counter")?,
                row.try_get::<Vec<u8>, _>("device")?,
                row.try_get::<String, _>("head_kind")?,
                row.try_get::<String, _>("head_name")?,
            ))
        })
        .transpose()
    }

    pub async fn set_git_stamp(
        &self,
        folder_id: FolderId,
        repo: &str,
        counter: i64,
        device: &[u8],
        kind: &str,
        name: &str,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO git_stamps (folder_id, repo, counter, device, head_kind, head_name)
             VALUES (?, ?, ?, ?, ?, ?)
             ON CONFLICT(folder_id, repo)
             DO UPDATE SET counter = excluded.counter, device = excluded.device,
                           head_kind = excluded.head_kind, head_name = excluded.head_name",
        )
        .bind(super::queries::folder_to_blob(folder_id).as_slice())
        .bind(repo)
        .bind(counter)
        .bind(device)
        .bind(kind)
        .bind(name)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn git_deleted(
        &self,
        folder_id: FolderId,
        repo: &str,
    ) -> Result<Vec<String>, StoreError> {
        let rows = sqlx::query(
            "SELECT branch FROM git_deleted WHERE folder_id = ? AND repo = ? ORDER BY branch",
        )
        .bind(super::queries::folder_to_blob(folder_id).as_slice())
        .bind(repo)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|row| row.try_get::<String, _>("branch").map_err(Into::into))
            .collect()
    }

    pub async fn record_git_deleted(
        &self,
        folder_id: FolderId,
        repo: &str,
        branch: &str,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO git_deleted (folder_id, repo, branch) VALUES (?, ?, ?)
             ON CONFLICT(folder_id, repo, branch) DO NOTHING",
        )
        .bind(super::queries::folder_to_blob(folder_id).as_slice())
        .bind(repo)
        .bind(branch)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn forget_git_deleted(
        &self,
        folder_id: FolderId,
        repo: &str,
        branch: &str,
    ) -> Result<(), StoreError> {
        sqlx::query("DELETE FROM git_deleted WHERE folder_id = ? AND repo = ? AND branch = ?")
            .bind(super::queries::folder_to_blob(folder_id).as_slice())
            .bind(repo)
            .bind(branch)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn forget_git_repo(&self, folder_id: FolderId, repo: &str) -> Result<(), StoreError> {
        let folder = super::queries::folder_to_blob(folder_id);
        sqlx::query("DELETE FROM git_stamps WHERE folder_id = ? AND repo = ?")
            .bind(folder.as_slice())
            .bind(repo)
            .execute(&self.pool)
            .await?;
        sqlx::query("DELETE FROM git_deleted WHERE folder_id = ? AND repo = ?")
            .bind(folder.as_slice())
            .bind(repo)
            .execute(&self.pool)
            .await?;
        sqlx::query("DELETE FROM git_worktrees WHERE folder_id = ? AND repo = ?")
            .bind(folder.as_slice())
            .bind(repo)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn git_worktree_marks(
        &self,
        folder_id: FolderId,
        repo: &str,
    ) -> Result<Vec<(String, i64, bool)>, StoreError> {
        let rows = sqlx::query(
            "SELECT path, counter, removed FROM git_worktrees WHERE folder_id = ? AND repo = ?",
        )
        .bind(super::queries::folder_to_blob(folder_id).as_slice())
        .bind(repo)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|row| {
                Ok((
                    row.try_get("path")?,
                    row.try_get("counter")?,
                    row.try_get("removed")?,
                ))
            })
            .collect()
    }

    pub async fn worktrees_removed_by_peers(
        &self,
        folder_id: FolderId,
        me: &DeviceId,
    ) -> Result<Vec<String>, StoreError> {
        let rows = sqlx::query(
            "SELECT w.path FROM git_worktrees w
             JOIN files f ON f.folder_id = w.folder_id AND f.path = w.path
             WHERE w.folder_id = ? AND w.removed = 0
               AND f.deleted = 1 AND f.seq > w.seq AND f.modified_by <> ?",
        )
        .bind(super::queries::folder_to_blob(folder_id).as_slice())
        .bind(me.as_bytes().as_slice())
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|row| row.try_get("path").map_err(Into::into))
            .collect()
    }

    pub async fn set_git_worktree_mark(
        &self,
        folder_id: FolderId,
        repo: &str,
        path: &str,
        counter: i64,
        removed: bool,
        keep_removed: usize,
    ) -> Result<(), StoreError> {
        let folder = super::queries::folder_to_blob(folder_id);
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query(
            "INSERT OR REPLACE INTO git_worktrees (folder_id, repo, path, counter, removed, seq)
             VALUES (?1, ?2, ?3, ?4, ?5,
               (SELECT COALESCE(MAX(seq), 0) FROM files WHERE folder_id = ?1 AND ignored = 0))",
        )
        .bind(folder.as_slice())
        .bind(repo)
        .bind(path)
        .bind(counter)
        .bind(removed)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "DELETE FROM git_worktrees WHERE rowid IN (
               SELECT rowid FROM git_worktrees WHERE folder_id = ? AND repo = ? AND removed = 1
               ORDER BY rowid DESC LIMIT -1 OFFSET ?)",
        )
        .bind(folder.as_slice())
        .bind(repo)
        .bind(keep_removed as i64)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
}
