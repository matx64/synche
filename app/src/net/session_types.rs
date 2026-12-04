use super::messages::Close;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::{Mutex as TokioMutex, Notify};

pub const VIOLATION_WINDOW: Duration = Duration::from_secs(60);
pub const MAX_VIOLATIONS: usize = 3;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Applied {
    pub violations: usize,
    pub resync: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Published {
    pub shared: bool,
    pub paused: bool,
    pub epoch: u64,
    pub index_id: u64,
    pub max_seq: u64,
}

#[derive(Clone, Default)]
pub struct CloseSignal {
    notify: Arc<Notify>,
    reason: Arc<StdMutex<Option<Close>>>,
}

impl CloseSignal {
    pub fn signal(&self, close: Close) {
        {
            let mut reason = self.reason.lock().expect("close signal lock");
            if reason.is_none() {
                *reason = Some(close);
            }
        }
        self.notify.notify_waiters();
    }

    pub fn peek(&self) -> Option<Close> {
        *self.reason.lock().expect("close signal lock")
    }

    pub async fn wait(&self) -> Close {
        loop {
            let notified = self.notify.notified();
            if let Some(close) = self.peek() {
                return close;
            }
            notified.await;
        }
    }
}

#[derive(Clone, Default)]
pub struct Violations {
    window: Arc<TokioMutex<VecDeque<tokio::time::Instant>>>,
}

impl Violations {
    pub async fn record(&self, why: &str) -> bool {
        let mut window = self.window.lock().await;
        let now = tokio::time::Instant::now();
        window.retain(|at| now.duration_since(*at) < VIOLATION_WINDOW);
        window.push_back(now);
        let over = window.len() >= MAX_VIOLATIONS;
        drop(window);
        if over {
            tracing::warn!("protocol violation cap reached: {why}");
        }
        over
    }

    pub async fn count(&self) -> usize {
        self.window.lock().await.len()
    }
}
