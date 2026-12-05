use super::queries::folder_to_blob;
use super::{DeviceSeen, Store, StoreError};
use crate::model::{DeviceId, FolderId};
use sqlx::Row;

impl Store {
    pub async fn set_replicas_have(
        &self,
        device: &DeviceId,
        records_id: u64,
        rseq: u64,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO replicas_have (device, records_id, rseq) VALUES (?, ?, ?)
             ON CONFLICT(device) DO UPDATE SET records_id = excluded.records_id, rseq = excluded.rseq",
        )
        .bind(device.as_bytes().as_slice())
        .bind(records_id as i64)
        .bind(rseq as i64)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn replicas_have(&self, device: &DeviceId) -> Result<Option<(u64, u64)>, StoreError> {
        let row = sqlx::query("SELECT records_id, rseq FROM replicas_have WHERE device = ?")
            .bind(device.as_bytes().as_slice())
            .fetch_optional(&self.pool)
            .await?;
        match row {
            None => Ok(None),
            Some(row) => Ok(Some((
                row.try_get::<i64, _>("records_id")? as u64,
                row.try_get::<i64, _>("rseq")? as u64,
            ))),
        }
    }

    pub async fn note_device_seen(
        &self,
        device: &DeviceId,
        last_seen_ms: i64,
        last_addr: &str,
        tailscale_id: Option<&str>,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO device_seen (device, last_seen, last_addr, tailscale_id) VALUES (?, ?, ?, ?)
             ON CONFLICT(device) DO UPDATE SET
                last_seen = excluded.last_seen,
                last_addr = excluded.last_addr,
                tailscale_id = COALESCE(excluded.tailscale_id, device_seen.tailscale_id)",
        )
        .bind(device.as_bytes().as_slice())
        .bind(last_seen_ms)
        .bind(last_addr)
        .bind(tailscale_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn clear_device_addr(&self, device: &DeviceId) -> Result<(), StoreError> {
        sqlx::query("UPDATE device_seen SET last_seen = NULL, last_addr = NULL WHERE device = ?")
            .bind(device.as_bytes().as_slice())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn clear_device_tailscale(&self, device: &DeviceId) -> Result<(), StoreError> {
        sqlx::query("UPDATE device_seen SET tailscale_id = NULL WHERE device = ?")
            .bind(device.as_bytes().as_slice())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn all_device_seen(&self) -> Result<Vec<DeviceSeen>, StoreError> {
        let rows =
            sqlx::query("SELECT device, last_seen, last_addr, tailscale_id FROM device_seen")
                .fetch_all(&self.pool)
                .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let bytes: Vec<u8> = row.try_get("device")?;
            let Ok(bytes) = <[u8; 32]>::try_from(bytes.as_slice()) else {
                continue;
            };
            out.push(DeviceSeen {
                device: DeviceId::from_bytes(bytes),
                last_seen_ms: row.try_get("last_seen")?,
                last_addr: row.try_get("last_addr")?,
                tailscale_id: row.try_get("tailscale_id")?,
            });
        }
        Ok(out)
    }

    pub async fn mark_records_sent(
        &self,
        device: &DeviceId,
        records_id: u64,
        rseq: u64,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO records_sent (device, records_id, rseq) VALUES (?, ?, ?)
             ON CONFLICT(device) DO UPDATE SET
                records_id = excluded.records_id,
                rseq = CASE WHEN records_sent.records_id = excluded.records_id
                    THEN MAX(records_sent.rseq, excluded.rseq)
                    ELSE excluded.rseq END",
        )
        .bind(device.as_bytes().as_slice())
        .bind(records_id as i64)
        .bind(rseq as i64)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn records_sent(&self, device: &DeviceId) -> Result<Option<(u64, u64)>, StoreError> {
        let row = sqlx::query("SELECT records_id, rseq FROM records_sent WHERE device = ?")
            .bind(device.as_bytes().as_slice())
            .fetch_optional(&self.pool)
            .await?;
        match row {
            None => Ok(None),
            Some(row) => Ok(Some((
                row.try_get::<i64, _>("records_id")? as u64,
                row.try_get::<i64, _>("rseq")? as u64,
            ))),
        }
    }

    pub async fn mark_index_sent(
        &self,
        folder_id: FolderId,
        device: &DeviceId,
        index_id: u64,
        seq: u64,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO index_sent (folder_id, device, index_id, seq) VALUES (?, ?, ?, ?)
             ON CONFLICT(folder_id, device) DO UPDATE SET
                index_id = excluded.index_id,
                seq = CASE WHEN index_sent.index_id = excluded.index_id
                    THEN MAX(index_sent.seq, excluded.seq)
                    ELSE excluded.seq END",
        )
        .bind(folder_to_blob(folder_id).as_slice())
        .bind(device.as_bytes().as_slice())
        .bind(index_id as i64)
        .bind(seq as i64)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn index_sent(
        &self,
        folder_id: FolderId,
        device: &DeviceId,
    ) -> Result<Option<(u64, u64)>, StoreError> {
        let row =
            sqlx::query("SELECT index_id, seq FROM index_sent WHERE folder_id = ? AND device = ?")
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
}
