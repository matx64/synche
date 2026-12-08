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

    pub async fn git_remote_names(&self) -> Result<Vec<String>, StoreError> {
        let rows = sqlx::query("SELECT remote_name FROM git_remotes ORDER BY remote_name")
            .fetch_all(&self.pool)
            .await?;
        rows.into_iter()
            .map(|row| row.try_get("remote_name").map_err(Into::into))
            .collect()
    }

    pub async fn git_remote_devices(&self) -> Result<Vec<(DeviceId, String)>, StoreError> {
        let rows = sqlx::query("SELECT device, remote_name FROM git_remotes ORDER BY remote_name")
            .fetch_all(&self.pool)
            .await?;
        let mut devices = Vec::with_capacity(rows.len());
        for row in rows {
            let device: Vec<u8> = match row.try_get("device") {
                Ok(device) => device,
                Err(error) => {
                    tracing::warn!("skipping a malformed git remote row: {error}");
                    continue;
                }
            };
            let device = match <[u8; 32]>::try_from(device) {
                Ok(device) => DeviceId::from_bytes(device),
                Err(_) => {
                    tracing::warn!("skipping a git remote row with a malformed device key");
                    continue;
                }
            };
            match row.try_get::<String, _>("remote_name") {
                Ok(name) => devices.push((device, name)),
                Err(error) => tracing::warn!("skipping a malformed git remote row: {error}"),
            }
        }
        Ok(devices)
    }
}
