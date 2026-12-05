use super::queries::folder_to_blob;
use super::{Store, StoreError};
use crate::model::FolderId;
use sqlx::Row;

const PRESENT: &str = "present";
const REMOVED: &str = "removed";

impl Store {
    pub async fn git_repos(&self, folder_id: FolderId) -> Result<Vec<(String, bool)>, StoreError> {
        let rows = sqlx::query("SELECT path, state FROM repos WHERE folder_id = ?")
            .bind(folder_to_blob(folder_id).as_slice())
            .fetch_all(&self.pool)
            .await?;
        rows.into_iter()
            .map(|row| {
                Ok((
                    row.try_get("path")?,
                    row.try_get::<String, _>("state")? == REMOVED,
                ))
            })
            .collect()
    }

    pub async fn knows_git_repo(
        &self,
        folder_id: FolderId,
        path: &str,
    ) -> Result<bool, StoreError> {
        let row = sqlx::query("SELECT 1 FROM repos WHERE folder_id = ? AND path = ?")
            .bind(folder_to_blob(folder_id).as_slice())
            .bind(path)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.is_some())
    }

    pub async fn save_git_repo(
        &self,
        folder_id: FolderId,
        path: &str,
        removed: bool,
    ) -> Result<bool, StoreError> {
        let folder = folder_to_blob(folder_id);
        let result = sqlx::query(
            "INSERT INTO repos (folder_id, path, state)
             SELECT ?, ?, ? WHERE EXISTS (SELECT 1 FROM folders WHERE folder_id = ?)
             ON CONFLICT(folder_id, path) DO UPDATE SET state = excluded.state",
        )
        .bind(folder.as_slice())
        .bind(path)
        .bind(if removed { REMOVED } else { PRESENT })
        .bind(folder.as_slice())
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }
}
