use super::queries::{folder_to_blob, shape_error};
use super::{Store, StoreError};
use crate::folder::links::{Link, LinkState};
use crate::model::FolderId;
use sqlx::Row;
use sqlx::sqlite::SqliteRow;

fn folder(row: &SqliteRow, column: &str) -> Result<FolderId, StoreError> {
    let blob: Vec<u8> = row.try_get(column)?;
    let bytes: [u8; 16] = blob
        .as_slice()
        .try_into()
        .map_err(|_| StoreError::Io(shape_error()))?;
    Ok(u128::from_le_bytes(bytes))
}

pub(super) async fn write_link(
    target: impl sqlx::SqliteExecutor<'_>,
    link: &Link,
) -> Result<(), StoreError> {
    let path = link.path.to_str().ok_or(StoreError::Io(shape_error()))?;
    sqlx::query(
        "INSERT OR REPLACE INTO worktree_links
           (folder_id, parent, repo, path, state, changed_at) VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(folder_to_blob(link.folder).as_slice())
    .bind(folder_to_blob(link.parent).as_slice())
    .bind(&link.repo)
    .bind(path)
    .bind(link.state.text())
    .bind(link.changed_at)
    .execute(target)
    .await?;
    Ok(())
}

impl Store {
    pub async fn worktree_links(&self) -> Result<Vec<Link>, StoreError> {
        sqlx::query("SELECT folder_id, parent, repo, path, state, changed_at FROM worktree_links")
            .fetch_all(&self.pool)
            .await?
            .iter()
            .map(|row| {
                let state: String = row.try_get("state")?;
                Ok(Link {
                    folder: folder(row, "folder_id")?,
                    parent: folder(row, "parent")?,
                    repo: row.try_get("repo")?,
                    path: row.try_get::<String, _>("path")?.into(),
                    state: LinkState::parse(&state).ok_or(StoreError::Io(shape_error()))?,
                    changed_at: row.try_get("changed_at")?,
                })
            })
            .collect()
    }

    pub async fn save_worktree_link(&self, link: &Link) -> Result<(), StoreError> {
        write_link(&self.pool, link).await
    }

    pub async fn forget_worktree_link(&self, folder: FolderId) -> Result<(), StoreError> {
        sqlx::query("DELETE FROM worktree_links WHERE folder_id = ?")
            .bind(folder_to_blob(folder).as_slice())
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}
