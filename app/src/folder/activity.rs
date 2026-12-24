use crate::model::DeviceId;
use crate::util::sync::MutexExt;
use std::collections::VecDeque;
use std::sync::Mutex as StdMutex;

pub const RECENT_CAP: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Received,
    Sent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transfer {
    pub direction: Direction,
    pub path: String,
    pub device: DeviceId,
    pub at_ms: i64,
}

#[derive(Debug, Clone, Default)]
pub struct ActivityView {
    pub revision: u64,
    pub active: Vec<Transfer>,
    pub recent: Vec<Transfer>,
}

#[derive(Default)]
struct Inner {
    revision: u64,
    active: Vec<(u64, Transfer)>,
    recent: VecDeque<Transfer>,
}

#[derive(Default)]
pub struct ActivityLog(StdMutex<Inner>);

impl ActivityLog {
    pub fn start(&self, transfer: Transfer) -> ActiveTransfer<'_> {
        let mut inner = self.0.locked();
        inner.revision += 1;
        let id = inner.revision;
        inner.active.push((id, transfer));
        ActiveTransfer { log: self, id }
    }

    pub fn view(&self) -> ActivityView {
        let inner = self.0.locked();
        ActivityView {
            revision: inner.revision,
            active: inner.active.iter().map(|(_, row)| row.clone()).collect(),
            recent: inner.recent.iter().cloned().collect(),
        }
    }

    pub fn record(&self, transfer: Transfer) {
        let mut inner = self.0.locked();
        inner.revision += 1;
        inner.recent.retain(|row| {
            row.path != transfer.path
                || row.device != transfer.device
                || row.direction != transfer.direction
        });
        let direction = transfer.direction;
        inner.recent.push_front(transfer);
        let mut kept = 0;
        inner.recent.retain(|row| {
            kept += usize::from(row.direction == direction);
            row.direction != direction || kept <= RECENT_CAP
        });
    }
}

pub struct ActiveTransfer<'a> {
    log: &'a ActivityLog,
    id: u64,
}

impl Drop for ActiveTransfer<'_> {
    fn drop(&mut self) {
        let mut inner = self.log.0.locked();
        inner.revision += 1;
        inner.active.retain(|(id, _)| *id != self.id);
    }
}
