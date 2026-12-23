use serde::Serialize;
use tokio::sync::broadcast;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RepoDivergence {
    pub branch: String,
    pub device: String,
    pub name: Option<String>,
    pub ahead: u32,
    pub behind: u32,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RepoWorktree {
    pub path: String,
    pub head: Option<String>,
    pub state: String,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RepoPeer {
    pub device: String,
    pub name: Option<String>,
    pub ahead: u32,
    pub behind: u32,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "event", content = "data")]
pub enum SseEvent {
    DeviceConnected {
        device: String,
        path: String,
    },
    DeviceDisconnected {
        device: String,
    },
    DeviceError {
        device: String,
        error: String,
    },
    DeviceDiscovered {
        device: String,
        name: Option<String>,
    },
    DevicesChanged {},
    PairingRequested {
        device: String,
        name: String,
        short: String,
    },
    PairingResolved {
        device: String,
    },
    FolderOffered {
        folder: String,
        name: String,
        from: String,
    },
    FolderStateChanged {
        folder: String,
        state: String,
        items: u64,
        needs: u64,
        errors: u64,
        reason: Option<String>,
        warning: Option<String>,
    },
    FolderActivity {
        folder: String,
        pulls: u32,
        paths: Vec<String>,
        pending: u64,
    },
    ItemFailed {
        folder: String,
        path: String,
        error: String,
    },
    ConflictDetected {
        folder: String,
        copy_path: String,
        origin_path: String,
    },
    ConflictResolved {
        folder: String,
        copy_path: String,
        origin_path: String,
    },
    RepoStateChanged {
        folder: String,
        repo: String,
        head: Option<String>,
        dirty: Option<bool>,
        peers: Vec<RepoPeer>,
        diverged: Vec<RepoDivergence>,
        worktrees: Vec<RepoWorktree>,
    },
    SettingsChanged {
        keys: Vec<String>,
    },
}

impl SseEvent {
    pub fn name(&self) -> &'static str {
        match self {
            SseEvent::DeviceConnected { .. } => "DeviceConnected",
            SseEvent::DeviceDisconnected { .. } => "DeviceDisconnected",
            SseEvent::DeviceError { .. } => "DeviceError",
            SseEvent::DeviceDiscovered { .. } => "DeviceDiscovered",
            SseEvent::DevicesChanged {} => "DevicesChanged",
            SseEvent::PairingRequested { .. } => "PairingRequested",
            SseEvent::PairingResolved { .. } => "PairingResolved",
            SseEvent::FolderOffered { .. } => "FolderOffered",
            SseEvent::FolderStateChanged { .. } => "FolderStateChanged",
            SseEvent::FolderActivity { .. } => "FolderActivity",
            SseEvent::ItemFailed { .. } => "ItemFailed",
            SseEvent::ConflictDetected { .. } => "ConflictDetected",
            SseEvent::ConflictResolved { .. } => "ConflictResolved",
            SseEvent::RepoStateChanged { .. } => "RepoStateChanged",
            SseEvent::SettingsChanged { .. } => "SettingsChanged",
        }
    }

    pub fn json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".to_string())
    }
}

pub fn channel() -> (broadcast::Sender<SseEvent>, broadcast::Receiver<SseEvent>) {
    broadcast::channel(256)
}
