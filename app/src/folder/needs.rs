pub use crate::store::NeedRow;
use crate::store::NeedWrite;

use crate::util::hash::ContentHash;
use crate::util::paths::RelativePath;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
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

    pub fn is_blocked(&self) -> bool {
        self.row.state == STATE_BLOCKED
    }

    pub fn is_due(&self, now: Instant) -> bool {
        self.due.is_none_or(|due| due <= now)
    }
}

#[derive(Debug, Clone, Default)]
pub struct NeedMap {
    needs: HashMap<RelativePath, TrackedNeed>,
    hashes: Arc<HashMap<ContentHash, usize>>,
    copies: HashMap<RelativePath, HashSet<RelativePath>>,
}

impl NeedMap {
    pub fn new() -> NeedMap {
        NeedMap::default()
    }

    pub fn get(&self, path: &RelativePath) -> Option<&TrackedNeed> {
        self.needs.get(path)
    }

    pub fn contains_key(&self, path: &RelativePath) -> bool {
        self.needs.contains_key(path)
    }

    pub fn keys(&self) -> impl Iterator<Item = &RelativePath> {
        self.needs.keys()
    }

    pub fn values(&self) -> impl Iterator<Item = &TrackedNeed> {
        self.needs.values()
    }

    pub fn insert(&mut self, tracked: TrackedNeed) {
        let path = tracked.row.path.clone();
        self.remove(&path);
        if let Some(hash) = tracked.row.target.hash {
            *Arc::make_mut(&mut self.hashes).entry(hash).or_default() += 1;
        }
        if let Some(origin) = path.conflict_origin() {
            self.copies.entry(origin).or_default().insert(path.clone());
        }
        self.needs.insert(path, tracked);
    }

    pub fn remove(&mut self, path: &RelativePath) -> Option<TrackedNeed> {
        let tracked = self.needs.remove(path)?;
        if let Some(hash) = tracked.row.target.hash {
            let hashes = Arc::make_mut(&mut self.hashes);
            if let Some(count) = hashes.get_mut(&hash) {
                *count -= 1;
                if *count == 0 {
                    hashes.remove(&hash);
                }
            }
        }
        if let Some(origin) = path.conflict_origin()
            && let Some(copies) = self.copies.get_mut(&origin)
        {
            copies.remove(path);
            if copies.is_empty() {
                self.copies.remove(&origin);
            }
        }
        Some(tracked)
    }

    pub fn update(
        &mut self,
        path: &RelativePath,
        change: impl FnOnce(&mut TrackedNeed),
    ) -> Option<&TrackedNeed> {
        let mut tracked = self.remove(path)?;
        change(&mut tracked);
        self.insert(tracked);
        self.get(path)
    }

    pub fn reset_transfers(&mut self, wall_now_ms: i64) {
        for tracked in self.needs.values_mut() {
            if matches!(tracked.row.state.as_str(), STATE_PULL | STATE_COPY) {
                tracked.reset_attempts(wall_now_ms);
            }
        }
    }

    pub fn clear(&mut self) {
        *self = NeedMap::new();
    }

    pub fn wanted_hashes(&self) -> Arc<HashMap<ContentHash, usize>> {
        self.hashes.clone()
    }

    pub fn copies_of(&self, origin: &RelativePath) -> impl Iterator<Item = &TrackedNeed> {
        self.copies
            .get(origin)
            .into_iter()
            .flatten()
            .filter_map(|path| self.needs.get(path))
    }
}

impl FromIterator<TrackedNeed> for NeedMap {
    fn from_iter<I: IntoIterator<Item = TrackedNeed>>(needs: I) -> NeedMap {
        let mut map = NeedMap::new();
        for tracked in needs {
            map.insert(tracked);
        }
        map
    }
}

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
