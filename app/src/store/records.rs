use super::queries::{
    collisions_of, enforce_untrusted_caps_tx, insert_one_record, insert_records_in_tx,
    record_count, record_count_tx, replica_record_from_row, resync_pending_tx,
};
use super::{
    Ingested, KEY_FLAG_RECORDS_MISSING, RESYNC_BACKOFF_MAX_MS, RESYNC_BACKOFF_START_MS,
    RESYNC_ROW_CAP, ResyncDecision, Store, StoreError, VerifiedRecord,
};
use crate::model::{DeviceId, ReplicaId, ReplicaRecord};
use sqlx::Row;

pub fn resync_backoff_ms(attempts: u32) -> i64 {
    if attempts <= 1 {
        return RESYNC_BACKOFF_START_MS;
    }
    let shift = (attempts - 1).min(20);
    RESYNC_BACKOFF_START_MS
        .saturating_mul(1i64 << shift)
        .min(RESYNC_BACKOFF_MAX_MS)
}

impl Store {
    pub async fn insert_records(
        &self,
        records: &[VerifiedRecord],
    ) -> Result<Vec<ReplicaId>, StoreError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let collisions = insert_records_in_tx(&mut tx, records).await?;
        tx.commit().await?;
        Ok(collisions)
    }

    pub async fn enforce_untrusted_caps(
        &self,
        trusted: &std::collections::HashSet<DeviceId>,
        now_ms: i64,
    ) -> Result<Vec<DeviceId>, StoreError> {
        let floor = self
            .limits
            .untrusted_key_cap
            .min(self.limits.untrusted_record_cap);
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM replicas")
            .fetch_one(&self.pool)
            .await?;
        if total as u64 <= floor {
            return Ok(Vec::new());
        }
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let evicted = enforce_untrusted_caps_tx(&mut tx, trusted, self.limits, now_ms).await?;
        tx.commit().await?;
        Ok(evicted)
    }

    pub async fn flag_records_missing(&self, keys: &[DeviceId]) -> Result<(), StoreError> {
        for key in keys {
            sqlx::query(
                "INSERT INTO key_flags (device, flags) VALUES (?, ?)
                 ON CONFLICT(device) DO UPDATE SET flags = flags | ?",
            )
            .bind(key.as_bytes().as_slice())
            .bind(KEY_FLAG_RECORDS_MISSING)
            .bind(KEY_FLAG_RECORDS_MISSING)
            .execute(&self.pool)
            .await?;
        }
        Ok(())
    }

    pub async fn clear_records_missing(&self, keys: &[DeviceId]) -> Result<(), StoreError> {
        for key in keys {
            sqlx::query(
                "UPDATE key_flags SET flags = flags & ~? WHERE device = ? AND (flags & ?) != 0",
            )
            .bind(KEY_FLAG_RECORDS_MISSING)
            .bind(key.as_bytes().as_slice())
            .bind(KEY_FLAG_RECORDS_MISSING)
            .execute(&self.pool)
            .await?;
        }
        Ok(())
    }

    pub async fn records_missing_keys(&self) -> Result<Vec<DeviceId>, StoreError> {
        let rows = sqlx::query("SELECT device FROM key_flags WHERE (flags & ?) != 0")
            .bind(KEY_FLAG_RECORDS_MISSING)
            .fetch_all(&self.pool)
            .await?;
        let mut out = Vec::new();
        for row in rows {
            let bytes: Vec<u8> = row.try_get("device")?;
            if let Ok(bytes) = <[u8; 32]>::try_from(bytes.as_slice()) {
                out.push(DeviceId::from_bytes(bytes));
            }
        }
        Ok(out)
    }

    pub async fn key_records_missing(&self, key: &DeviceId) -> Result<bool, StoreError> {
        let row = sqlx::query("SELECT flags FROM key_flags WHERE device = ?")
            .bind(key.as_bytes().as_slice())
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.is_some_and(|row| {
            row.try_get::<i64, _>("flags")
                .is_ok_and(|f| f & KEY_FLAG_RECORDS_MISSING != 0)
        }))
    }

    pub async fn over_cap_replica_device(
        &self,
        replica: ReplicaId,
    ) -> Result<Option<DeviceId>, StoreError> {
        let row = sqlx::query("SELECT device FROM over_cap_replicas WHERE replica = ?")
            .bind(replica as i64)
            .fetch_optional(&self.pool)
            .await?;
        match row {
            None => Ok(None),
            Some(row) => {
                let bytes: Vec<u8> = row.try_get("device")?;
                Ok(<[u8; 32]>::try_from(bytes.as_slice())
                    .ok()
                    .map(DeviceId::from_bytes))
            }
        }
    }

    pub async fn resync_decision(
        &self,
        peer: &DeviceId,
        replica: ReplicaId,
        now_ms: i64,
    ) -> Result<ResyncDecision, StoreError> {
        let rows: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM missing_resync WHERE peer = ? AND lacks != 0")
                .bind(peer.as_bytes().as_slice())
                .fetch_one(&self.pool)
                .await?;
        if rows as u64 >= RESYNC_ROW_CAP {
            return Ok(ResyncDecision::Overflow);
        }
        let row = sqlx::query(
            "SELECT attempts, next_allowed, lacks FROM missing_resync WHERE peer = ? AND replica = ?",
        )
        .bind(peer.as_bytes().as_slice())
        .bind(replica as i64)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            None => Ok(ResyncDecision::Allowed),
            Some(row) => {
                let lacks: i64 = row.try_get("lacks")?;
                if lacks != 0 {
                    return Ok(ResyncDecision::Lacks);
                }
                let next_allowed: i64 = row.try_get("next_allowed")?;
                if next_allowed > now_ms {
                    return Ok(ResyncDecision::BackedOff {
                        wait_ms: next_allowed - now_ms,
                    });
                }
                Ok(ResyncDecision::Allowed)
            }
        }
    }

    pub async fn complete_resend_from(
        &self,
        peer: &DeviceId,
        keys: &[DeviceId],
    ) -> Result<(), StoreError> {
        let rows = sqlx::query("SELECT replica, lacks FROM missing_resync WHERE peer = ?")
            .bind(peer.as_bytes().as_slice())
            .fetch_all(&self.pool)
            .await?;
        for row in rows {
            let replica: i64 = row.try_get("replica")?;
            let stored = sqlx::query("SELECT 1 FROM replicas WHERE replica = ?")
                .bind(replica)
                .fetch_optional(&self.pool)
                .await?
                .is_some();
            if stored {
                sqlx::query("DELETE FROM missing_resync WHERE peer = ? AND replica = ?")
                    .bind(peer.as_bytes().as_slice())
                    .bind(replica)
                    .execute(&self.pool)
                    .await?;
            } else {
                sqlx::query("UPDATE missing_resync SET lacks = 1 WHERE peer = ? AND replica = ?")
                    .bind(peer.as_bytes().as_slice())
                    .bind(replica)
                    .execute(&self.pool)
                    .await?;
            }
        }
        self.clear_records_missing(keys).await?;
        Ok(())
    }

    pub async fn clear_missing_resync_replica(
        &self,
        replica: ReplicaId,
    ) -> Result<u64, StoreError> {
        let result = sqlx::query("DELETE FROM missing_resync WHERE replica = ?")
            .bind(replica as i64)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected())
    }

    pub async fn clear_resync_lacks(&self) -> Result<(), StoreError> {
        sqlx::query("DELETE FROM missing_resync WHERE lacks != 0")
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn has_resync_pending(&self, device: &DeviceId) -> Result<bool, StoreError> {
        let row: Option<i64> = sqlx::query_scalar("SELECT 1 FROM resync_pending WHERE device = ?")
            .bind(device.as_bytes().as_slice())
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.is_some())
    }

    pub async fn clear_resync_pending(&self, device: &DeviceId) -> Result<(), StoreError> {
        sqlx::query("DELETE FROM resync_pending WHERE device = ?")
            .bind(device.as_bytes().as_slice())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn mark_replicas_resync(
        &self,
        device: &DeviceId,
        attempt: Option<(ReplicaId, i64)>,
    ) -> Result<(), StoreError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query("DELETE FROM replicas_have WHERE device = ?")
            .bind(device.as_bytes().as_slice())
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT OR IGNORE INTO resync_pending (device) VALUES (?)")
            .bind(device.as_bytes().as_slice())
            .execute(&mut *tx)
            .await?;
        if let Some((replica, now_ms)) = attempt {
            let attempts = sqlx::query_scalar(
                "SELECT attempts FROM missing_resync WHERE peer = ? AND replica = ?",
            )
            .bind(device.as_bytes().as_slice())
            .bind(replica as i64)
            .fetch_optional(&mut *tx)
            .await?
            .unwrap_or(0i64);
            let next = attempts as u32 + 1;
            sqlx::query(
                "INSERT INTO missing_resync (peer, replica, attempts, next_allowed, lacks)
                 VALUES (?, ?, ?, ?, 0)
                 ON CONFLICT(peer, replica) DO UPDATE SET
                    attempts = excluded.attempts,
                    next_allowed = excluded.next_allowed,
                    lacks = 0",
            )
            .bind(device.as_bytes().as_slice())
            .bind(replica as i64)
            .bind(next as i64)
            .bind(now_ms.saturating_add(resync_backoff_ms(next)))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn ingest_records(
        &self,
        device: &DeviceId,
        records_id: u64,
        rseq: u64,
        records: &[VerifiedRecord],
    ) -> Result<Ingested, StoreError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let mut out = Ingested::default();
        let mut counts: std::collections::HashMap<DeviceId, u64> = std::collections::HashMap::new();
        for verified in records {
            let key = verified.record().device;
            let count = match counts.get(&key) {
                Some(count) => *count,
                None => record_count_tx(&mut tx, &key).await?,
            };
            if count >= self.limits.replica_cap {
                let stored_ids: i64 =
                    sqlx::query_scalar("SELECT COUNT(*) FROM over_cap_replicas WHERE device = ?")
                        .bind(key.as_bytes().as_slice())
                        .fetch_one(&mut *tx)
                        .await?;
                if (stored_ids as u64) < self.limits.replica_cap {
                    sqlx::query(
                        "INSERT INTO over_cap_replicas (replica, device) VALUES (?, ?)
                         ON CONFLICT(replica) DO NOTHING",
                    )
                    .bind(verified.replica_id() as i64)
                    .bind(key.as_bytes().as_slice())
                    .execute(&mut *tx)
                    .await?;
                }
                continue;
            }
            let inserted = insert_one_record(&mut tx, verified).await?;
            if inserted {
                counts.insert(key, count + 1);
                out.replicas.push(verified.replica_id());
                if !out.keys.contains(&key) {
                    out.keys.push(key);
                }
            }
        }
        out.collisions = collisions_of(&mut tx, records).await?;
        let resync_held = resync_pending_tx(&mut tx, device).await?;
        if !resync_held {
            sqlx::query(
                "INSERT INTO replicas_have (device, records_id, rseq) VALUES (?, ?, ?)
                 ON CONFLICT(device) DO UPDATE SET records_id = excluded.records_id, rseq = excluded.rseq",
            )
            .bind(device.as_bytes().as_slice())
            .bind(records_id as i64)
            .bind(rseq as i64)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(out)
    }

    pub async fn record(&self, replica_id: ReplicaId) -> Result<Option<ReplicaRecord>, StoreError> {
        let row = sqlx::query("SELECT device, nonce, sig FROM replicas WHERE replica = ?")
            .bind(replica_id as i64)
            .fetch_optional(&self.pool)
            .await?;
        match row {
            None => Ok(None),
            Some(row) => Ok(Some(replica_record_from_row(&row)?)),
        }
    }

    pub async fn stored_record(
        &self,
        replica_id: ReplicaId,
    ) -> Result<Option<VerifiedRecord>, StoreError> {
        Ok(self.record(replica_id).await?.map(|record| VerifiedRecord {
            replica_id: record.replica_id(),
            record,
        }))
    }

    pub async fn record_count(&self, device: &DeviceId) -> Result<u64, StoreError> {
        record_count(&self.pool, device).await
    }

    pub async fn all_records(&self) -> Result<Vec<ReplicaRecord>, StoreError> {
        let rows = sqlx::query("SELECT device, nonce, sig FROM replicas ORDER BY rseq")
            .fetch_all(&self.pool)
            .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push(replica_record_from_row(&row)?);
        }
        Ok(out)
    }

    pub async fn records_for_send(
        &self,
        above_rseq: u64,
    ) -> Result<Vec<(ReplicaRecord, u64)>, StoreError> {
        let rows = sqlx::query(
            "SELECT device, nonce, sig, rseq FROM replicas WHERE rseq > ? ORDER BY rseq",
        )
        .bind(above_rseq as i64)
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push((
                replica_record_from_row(&row)?,
                row.try_get::<i64, _>("rseq")? as u64,
            ));
        }
        Ok(out)
    }
}
