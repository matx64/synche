use crate::model::DeviceId;
use crate::util::sync::MutexExt;
use std::collections::VecDeque;
use std::sync::Mutex as StdMutex;

pub const RECENT_CAP: usize = 50;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transfer {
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

    fn end(&self, id: u64, received_at_ms: Option<i64>) {
        let mut inner = self.0.locked();
        let Some(index) = inner.active.iter().position(|(active, _)| *active == id) else {
            return;
        };
        let (_, mut transfer) = inner.active.remove(index);
        inner.revision += 1;
        if let Some(at_ms) = received_at_ms {
            transfer.at_ms = at_ms;
            inner
                .recent
                .retain(|row| row.path != transfer.path || row.device != transfer.device);
            inner.recent.push_front(transfer);
            inner.recent.truncate(RECENT_CAP);
        }
    }
}

pub struct ActiveTransfer<'a> {
    log: &'a ActivityLog,
    id: u64,
}

impl ActiveTransfer<'_> {
    pub fn received(self, at_ms: i64) {
        self.log.end(self.id, Some(at_ms));
    }
}

impl Drop for ActiveTransfer<'_> {
    fn drop(&mut self) {
        self.log.end(self.id, None);
    }
}
