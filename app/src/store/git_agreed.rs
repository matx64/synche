use super::{Store, StoreError};
use crate::model::{DeviceId, FolderId};
use sqlx::Row;

impl Store {
    pub async fn agreed_head(
        &self,
        device: DeviceId,
        folder_id: FolderId,
        repo: &str,
    ) -> Result<Option<(String, String, String)>, StoreError> {
        let row = sqlx::query(
            "SELECT head_kind, head_name, oid FROM git_agreed
             WHERE device = ? AND folder_id = ? AND repo = ? AND branch = ''",
        )
        .bind(device.as_bytes().as_slice())
        .bind(super::queries::folder_to_blob(folder_id).as_slice())
        .bind(repo)
        .fetch_optional(&self.pool)
        .await?;
        row.map(|row| {
            Ok((
                row.try_get::<String, _>("head_kind")?,
                row.try_get::<String, _>("head_name")?,
                row.try_get::<String, _>("oid")?,
            ))
        })
        .transpose()
    }

    pub async fn agreed_branches(
        &self,
        device: DeviceId,
        folder_id: FolderId,
        repo: &str,
    ) -> Result<Vec<(String, String)>, StoreError> {
        let rows = sqlx::query(
            "SELECT branch, oid FROM git_agreed
             WHERE device = ? AND folder_id = ? AND repo = ? AND branch != ''",
        )
        .bind(device.as_bytes().as_slice())
        .bind(super::queries::folder_to_blob(folder_id).as_slice())
        .bind(repo)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|row| {
                Ok((
                    row.try_get::<String, _>("branch")?,
                    row.try_get::<String, _>("oid")?,
                ))
            })
            .collect()
    }

    pub async fn set_agreed_head(
        &self,
        device: DeviceId,
        folder_id: FolderId,
        repo: &str,
        kind: &str,
        name: &str,
        oid: &str,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO git_agreed (device, folder_id, repo, branch, oid, head_kind, head_name)
             VALUES (?, ?, ?, '', ?, ?, ?)
             ON CONFLICT(device, folder_id, repo, branch)
             DO UPDATE SET oid = excluded.oid, head_kind = excluded.head_kind,
                           head_name = excluded.head_name",
        )
        .bind(device.as_bytes().as_slice())
        .bind(super::queries::folder_to_blob(folder_id).as_slice())
        .bind(repo)
        .bind(oid)
        .bind(kind)
        .bind(name)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn set_agreed_branches(
        &self,
        device: DeviceId,
        folder_id: FolderId,
        repo: &str,
        rows: &[(String, String)],
    ) -> Result<(), StoreError> {
        let folder = super::queries::folder_to_blob(folder_id);
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "DELETE FROM git_agreed
             WHERE device = ? AND folder_id = ? AND repo = ? AND branch != ''",
        )
        .bind(device.as_bytes().as_slice())
        .bind(folder.as_slice())
        .bind(repo)
        .execute(&mut *tx)
        .await?;
        for (branch, oid) in rows {
            sqlx::query(
                "INSERT INTO git_agreed (device, folder_id, repo, branch, oid, head_kind, head_name)
                 VALUES (?, ?, ?, ?, ?, '', '')",
            )
            .bind(device.as_bytes().as_slice())
            .bind(folder.as_slice())
            .bind(repo)
            .bind(branch)
            .bind(oid)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn forget_agreed_peer(&self, device: DeviceId) -> Result<(), StoreError> {
        sqlx::query("DELETE FROM git_agreed WHERE device = ?")
            .bind(device.as_bytes().as_slice())
            .execute(&self.pool)
            .await?;
        sqlx::query("DELETE FROM git_offers WHERE device = ?")
            .bind(device.as_bytes().as_slice())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn forget_agreed_repo(
        &self,
        folder_id: FolderId,
        repo: &str,
    ) -> Result<(), StoreError> {
        let folder = super::queries::folder_to_blob(folder_id);
        sqlx::query("DELETE FROM git_agreed WHERE folder_id = ? AND repo = ?")
            .bind(folder.as_slice())
            .bind(repo)
            .execute(&self.pool)
            .await?;
        sqlx::query("DELETE FROM git_offers WHERE folder_id = ? AND repo = ?")
            .bind(folder.as_slice())
            .bind(repo)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn git_offers(
        &self,
        device: DeviceId,
        folder_id: FolderId,
        repo: &str,
    ) -> Result<Vec<(i64, String, String, String)>, StoreError> {
        let rows = sqlx::query(
            "SELECT seq, head_kind, head_name, oid FROM git_offers
             WHERE device = ? AND folder_id = ? AND repo = ? ORDER BY seq",
        )
        .bind(device.as_bytes().as_slice())
        .bind(super::queries::folder_to_blob(folder_id).as_slice())
        .bind(repo)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|row| {
                Ok((
                    row.try_get::<i64, _>("seq")?,
                    row.try_get::<String, _>("head_kind")?,
                    row.try_get::<String, _>("head_name")?,
                    row.try_get::<String, _>("oid")?,
                ))
            })
            .collect()
    }

    pub async fn record_git_offer(
        &self,
        device: DeviceId,
        folder_id: FolderId,
        repo: &str,
        kind: &str,
        name: &str,
        oid: &str,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO git_offers (device, folder_id, repo, seq, head_kind, head_name, oid)
             SELECT ?, ?, ?, COALESCE(MAX(seq), 0) + 1, ?, ?, ? FROM git_offers
             WHERE device = ? AND folder_id = ? AND repo = ?",
        )
        .bind(device.as_bytes().as_slice())
        .bind(super::queries::folder_to_blob(folder_id).as_slice())
        .bind(repo)
        .bind(kind)
        .bind(name)
        .bind(oid)
        .bind(device.as_bytes().as_slice())
        .bind(super::queries::folder_to_blob(folder_id).as_slice())
        .bind(repo)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn forget_git_offer(
        &self,
        device: DeviceId,
        folder_id: FolderId,
        repo: &str,
        seq: i64,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "DELETE FROM git_offers
             WHERE device = ? AND folder_id = ? AND repo = ? AND seq = ?",
        )
        .bind(device.as_bytes().as_slice())
        .bind(super::queries::folder_to_blob(folder_id).as_slice())
        .bind(repo)
        .bind(seq)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn forget_git_offers_through(
        &self,
        device: DeviceId,
        folder_id: FolderId,
        repo: &str,
        seq: i64,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "DELETE FROM git_offers
             WHERE device = ? AND folder_id = ? AND repo = ? AND seq <= ?",
        )
        .bind(device.as_bytes().as_slice())
        .bind(super::queries::folder_to_blob(folder_id).as_slice())
        .bind(repo)
        .bind(seq)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}
