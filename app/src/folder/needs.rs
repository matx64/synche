pub use crate::store::NeedRow;
use crate::store::NeedWrite;

use crate::util::paths::RelativePath;
use std::collections::HashMap;
use tokio::time::Instant;

pub const PULL_BACKOFF_START_MS: i64 = 5_000;
pub const PULL_BACKOFF_MAX_MS: i64 = 600_000;
pub const APPLY_BACKOFF_START_MS: i64 = 30_000;
pub const APPLY_BACKOFF_MAX_MS: i64 = 3_600_000;

pub const STATE_PULL: &str = "pull";
pub const STATE_COPY: &str = "copy";
pub const STATE_BLOCKED: &str = "blocked";
pub const STATE_HELD: &str = "held";
pub const STATE_IGNORED: &str = "ignored";
pub const STATE_FAILED: &str = "failed";
pub const WORKTREE_HOLD_MS: i64 = 30_000;

#[derive(Debug, Clone)]
pub struct TrackedNeed {
    pub row: NeedRow,
    pub due: Option<Instant>,
}

pub fn backoff_ms(start: i64, max: i64, attempts: u32) -> i64 {
    if attempts <= 1 {
        return start;
    }
    let shift = (attempts - 1).min(20);
    start.saturating_mul(1i64 << shift).min(max)
}

impl TrackedNeed {
    pub fn from_row(row: NeedRow) -> TrackedNeed {
        TrackedNeed { row, due: None }
    }

    pub fn armed(mut self, wall_now_ms: i64) -> TrackedNeed {
        if self.row.attempts > 0 && self.row.next_retry_at > wall_now_ms {
            let wait = (self.row.next_retry_at - wall_now_ms) as u64;
            self.due = Some(Instant::now() + std::time::Duration::from_millis(wait));
        }
        self
    }

    pub fn record_failure(
        &mut self,
        start: i64,
        max: i64,
        now: Instant,
        wall_now_ms: i64,
        error: &str,
    ) {
        self.row.attempts += 1;
        let backoff = backoff_ms(start, max, self.row.attempts);
        self.row.next_retry_at = wall_now_ms.saturating_add(backoff);
        self.row.last_error = Some(error.to_string());
        self.due = Some(now + std::time::Duration::from_millis(backoff as u64));
    }

    pub fn reset_attempts(&mut self, wall_now_ms: i64) {
        self.row.attempts = 0;
        self.row.next_retry_at = wall_now_ms;
        self.row.last_error = None;
        self.due = None;
    }

    pub fn is_due(&self, now: Instant) -> bool {
        self.due.is_none_or(|due| due <= now)
    }
}

pub type NeedMap = HashMap<RelativePath, TrackedNeed>;

pub fn into_write(row: &NeedRow) -> NeedWrite {
    NeedWrite {
        path: row.path.clone(),
        state: row.state.clone(),
        target: row.target.clone(),
        copy_of: row.copy_of.clone(),
        attempts: row.attempts,
        next_retry_at: row.next_retry_at,
        last_error: row.last_error.clone(),
    }
}

pub fn new_row(
    path: RelativePath,
    state: &str,
    target: crate::model::FileInfo,
    copy_of: Option<RelativePath>,
    wall_now_ms: i64,
) -> NeedRow {
    NeedRow {
        path,
        state: state.to_string(),
        target,
        copy_of,
        attempts: 0,
        next_retry_at: wall_now_ms,
        last_error: None,
    }
}

pub fn needs_wanting_hash(map: &NeedMap, hash: &[u8; 32]) -> bool {
    map.values()
        .any(|need| need.row.target.hash.as_ref() == Some(hash))
}

pub fn known_losers<'a>(
    map: &'a NeedMap,
    origin_trunc: &RelativePath,
) -> Vec<&'a crate::model::FileInfo> {
    map.values()
        .filter(|need| {
            need.row
                .path
                .is_conflict_file()
                .then(|| need.row.path.conflict_origin())
                .flatten()
                .is_some_and(|origin| &origin == origin_trunc)
        })
        .map(|need| &need.row.target)
        .collect()
}
