use crate::folder::FolderMsg;
use crate::model::{DeviceId, FolderId, ReplicaId};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex as StdMutex};
use tokio::sync::{mpsc, watch};

#[derive(Clone, Copy, Default)]
struct State {
    reached: bool,
    released: bool,
}

type Key = (&'static str, DeviceId, FolderId);
type Slot = Arc<watch::Sender<State>>;

static HOLDS: LazyLock<StdMutex<HashMap<Key, Slot>>> = LazyLock::new(Default::default);
static ISSUED: LazyLock<StdMutex<IssueLog>> = LazyLock::new(Default::default);

#[derive(Default)]
struct IssueLog {
    seen: HashSet<(ReplicaId, u64)>,
    duplicates: Vec<(ReplicaId, u64)>,
}

pub struct Hold {
    key: Key,
    slot: Slot,
}

impl Hold {
    pub fn reached(&self) -> bool {
        self.slot.borrow().reached
    }

    pub fn release(self) {}
}

impl Drop for Hold {
    fn drop(&mut self) {
        HOLDS.lock().expect("holds lock").remove(&self.key);
        self.slot.send_modify(|state| state.released = true);
    }
}

pub fn arm(point: &'static str, device: DeviceId, folder: FolderId) -> Hold {
    let key = (point, device, folder);
    let slot: Slot = Arc::new(watch::channel(State::default()).0);
    HOLDS.lock().expect("holds lock").insert(key, slot.clone());
    Hold { key, slot }
}

fn lookup(key: Key) -> Option<Slot> {
    HOLDS.lock().expect("holds lock").get(&key).cloned()
}

async fn released(slot: &Slot) {
    let mut state = slot.subscribe();
    let _ = state.wait_for(|state| state.released).await;
}

pub async fn wait(point: &'static str, device: DeviceId, folder: FolderId) {
    if let Some(slot) = lookup((point, device, folder)) {
        slot.send_modify(|state| state.reached = true);
        released(&slot).await;
    }
}

pub fn intercept(
    device: DeviceId,
    folder: FolderId,
    msg: FolderMsg,
    sender: &mpsc::Sender<FolderMsg>,
) -> Option<FolderMsg> {
    if !matches!(msg, FolderMsg::RemoteBatch(..)) {
        return Some(msg);
    }
    let Some(slot) = lookup(("batch", device, folder)) else {
        return Some(msg);
    };
    if slot.borrow().reached {
        return Some(msg);
    }
    slot.send_modify(|state| state.reached = true);
    let sender = sender.clone();
    tokio::spawn(async move {
        released(&slot).await;
        let _ = sender.send(msg).await;
    });
    None
}

pub fn issued(replica: ReplicaId, counter: u64) {
    let mut log = ISSUED.lock().expect("issue log lock");
    if !log.seen.insert((replica, counter)) {
        log.duplicates.push((replica, counter));
    }
}

pub fn duplicate_issues() -> Vec<(ReplicaId, u64)> {
    ISSUED.lock().expect("issue log lock").duplicates.clone()
}
