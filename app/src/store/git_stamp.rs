use super::{Store, StoreError};
use crate::model::{DeviceId, FolderId};
use sqlx::Row;

pub struct KeptRules {
    pub path: String,
    pub rules: String,
    pub stored_at: i64,
    pub stale: bool,
}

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
        sqlx::query(
            "DELETE FROM git_ignores WHERE folder_id = ?1 AND NOT EXISTS (
               SELECT 1 FROM git_worktrees w WHERE w.folder_id = ?1 AND w.removed = 0
               AND git_ignores.path > w.path || '/' AND git_ignores.path < w.path || '0')",
        )
        .bind(folder.as_slice())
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

    pub async fn keep_ignore_rules(
        &self,
        folder_id: FolderId,
        path: &str,
        rules: &str,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT OR REPLACE INTO git_ignores (folder_id, path, rules, worktree, counter, seq, stored_at)
             SELECT ?1, ?2, ?3, w.path, w.counter, f.seq, ?4 FROM git_worktrees w
             JOIN files f ON f.folder_id = w.folder_id AND f.path = w.path
             WHERE w.folder_id = ?1 AND w.removed = 0
               AND ?2 > w.path || '/' AND ?2 < w.path || '0'
             ORDER BY length(w.path) DESC LIMIT 1",
        )
        .bind(super::queries::folder_to_blob(folder_id).as_slice())
        .bind(path)
        .bind(rules)
        .bind(now_ms)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn kept_ignore_rules(
        &self,
        folder_id: FolderId,
        me: &DeviceId,
        now_ms: i64,
        cutoff_ms: i64,
    ) -> Result<Vec<KeptRules>, StoreError> {
        sqlx::query(
            "UPDATE git_ignores AS g SET counter = w.counter, seq = f.seq, stored_at = ?3
             FROM git_worktrees w, files f
             WHERE g.folder_id = ?1
               AND w.folder_id = g.folder_id AND w.path = g.worktree
               AND w.removed = 0 AND w.counter > g.counter
               AND f.folder_id = g.folder_id AND f.path = g.worktree
               AND f.deleted = 0 AND f.modified_by <> ?2",
        )
        .bind(super::queries::folder_to_blob(folder_id).as_slice())
        .bind(me.as_bytes().as_slice())
        .bind(now_ms)
        .execute(&self.pool)
        .await?;
        let rows = sqlx::query(
            "SELECT g.path, g.rules, g.stored_at, g.stored_at < ? AND EXISTS (
               SELECT 1 FROM files f WHERE f.folder_id = g.folder_id AND f.path = g.worktree
               AND f.deleted = 0 AND f.seq = g.seq) AS stale
             FROM git_ignores g WHERE g.folder_id = ?",
        )
        .bind(cutoff_ms)
        .bind(super::queries::folder_to_blob(folder_id).as_slice())
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|row| {
                Ok(KeptRules {
                    path: row.try_get("path")?,
                    rules: row.try_get("rules")?,
                    stored_at: row.try_get("stored_at")?,
                    stale: row.try_get("stale")?,
                })
            })
            .collect()
    }

    pub async fn forget_ignore_rules(
        &self,
        folder_id: FolderId,
        path: &str,
    ) -> Result<(), StoreError> {
        sqlx::query("DELETE FROM git_ignores WHERE folder_id = ? AND path = ?")
            .bind(super::queries::folder_to_blob(folder_id).as_slice())
            .bind(path)
            .execute(&self.pool)
            .await?;
        Ok(())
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
            "INSERT OR REPLACE INTO git_worktrees (folder_id, repo, path, counter, removed)
             VALUES (?, ?, ?, ?, ?)",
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
        sqlx::query(
            "DELETE FROM git_ignores WHERE folder_id = ?1 AND NOT EXISTS (
               SELECT 1 FROM git_worktrees w WHERE w.folder_id = ?1 AND w.removed = 0
               AND git_ignores.path > w.path || '/' AND git_ignores.path < w.path || '0')",
        )
        .bind(folder.as_slice())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
}
