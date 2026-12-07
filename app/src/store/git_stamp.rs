use super::{Store, StoreError};
use crate::model::FolderId;
use sqlx::Row;

impl Store {
    pub async fn git_stamp(
        &self,
        folder_id: FolderId,
        repo: &str,
    ) -> Result<Option<(i64, Vec<u8>, String, String, String)>, StoreError> {
        let row = sqlx::query(
            "SELECT counter, device, head_kind, head_name, oid FROM git_stamps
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
                row.try_get::<String, _>("oid")?,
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
        head: (String, String, String),
    ) -> Result<(), StoreError> {
        let (kind, name, oid) = head;
        sqlx::query(
            "INSERT INTO git_stamps (folder_id, repo, counter, device, head_kind, head_name, oid)
             VALUES (?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(folder_id, repo)
             DO UPDATE SET counter = excluded.counter, device = excluded.device,
                           head_kind = excluded.head_kind, head_name = excluded.head_name,
                           oid = excluded.oid",
        )
        .bind(super::queries::folder_to_blob(folder_id).as_slice())
        .bind(repo)
        .bind(counter)
        .bind(device)
        .bind(kind)
        .bind(name)
        .bind(oid)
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

    pub async fn git_seen(
        &self,
        folder_id: FolderId,
        repo: &str,
    ) -> Result<Vec<String>, StoreError> {
        let folder = super::queries::folder_to_blob(folder_id);
        let rows = sqlx::query(
            "SELECT branch FROM git_seen WHERE folder_id = ? AND repo = ? ORDER BY branch",
        )
        .bind(folder.as_slice())
        .bind(repo)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .filter_map(|row| row.try_get(0).ok())
            .collect())
    }

    pub async fn remember_git_seen(
        &self,
        folder_id: FolderId,
        repo: &str,
        branches: &[String],
    ) -> Result<(), StoreError> {
        let folder = super::queries::folder_to_blob(folder_id);
        let mut transaction = self.pool.begin().await?;
        for branch in branches {
            sqlx::query(
                "INSERT OR IGNORE INTO git_seen (folder_id, repo, branch) VALUES (?, ?, ?)",
            )
            .bind(folder.as_slice())
            .bind(repo)
            .bind(branch)
            .execute(transaction.as_mut())
            .await?;
        }
        transaction.commit().await?;
        Ok(())
    }

    pub async fn forget_git_seen(&self, folder_id: FolderId, repo: &str) -> Result<(), StoreError> {
        let folder = super::queries::folder_to_blob(folder_id);
        sqlx::query("DELETE FROM git_seen WHERE folder_id = ? AND repo = ?")
            .bind(folder.as_slice())
            .bind(repo)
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
        sqlx::query("DELETE FROM git_seen WHERE folder_id = ? AND repo = ?")
            .bind(folder.as_slice())
            .bind(repo)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}
