use super::{Store, StoreError};
use crate::model::DeviceId;
use sqlx::Row;

impl Store {
    pub async fn git_remote_name(
        &self,
        device: &DeviceId,
        choose: impl FnOnce(&[String]) -> String + Send,
    ) -> Result<String, StoreError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let rows = sqlx::query("SELECT device, remote_name FROM git_remotes")
            .fetch_all(&mut *tx)
            .await?;
        let mut taken = Vec::with_capacity(rows.len());
        for row in rows {
            let name: String = row.try_get("remote_name")?;
            if row.try_get::<Vec<u8>, _>("device")? == device.as_bytes() {
                return Ok(name);
            }
            taken.push(name);
        }
        let name = choose(&taken);
        sqlx::query("INSERT INTO git_remotes (device, remote_name) VALUES (?, ?)")
            .bind(device.as_bytes().as_slice())
            .bind(&name)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(name)
    }
}
