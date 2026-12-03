use super::{FolderCtx, FolderMsg};
use notify_debouncer_full::{DebounceEventResult, Debouncer, RecommendedCache};
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

const DEBOUNCE: Duration = Duration::from_secs(1);
const RELAY_CHANNEL: usize = 64;

type DebouncerGuard = Debouncer<notify::RecommendedWatcher, RecommendedCache>;

pub(crate) struct WatchHandle {
    root: PathBuf,
    debouncer: Arc<Mutex<DebouncerGuard>>,
    recursive: bool,
    watched: Arc<Mutex<Vec<PathBuf>>>,
}

impl WatchHandle {
    pub(crate) fn sync(&self, found_dirs: &[PathBuf], prune: bool) {
        if self.recursive {
            return;
        }
        let Ok(mut debouncer) = self.debouncer.lock() else {
            return;
        };
        let Ok(mut watched) = self.watched.lock() else {
            return;
        };
        let mut wanted: Vec<PathBuf> = found_dirs.to_vec();
        if prune {
            wanted.push(self.root.clone());
        }
        wanted.sort();
        wanted.dedup();
        let to_add: Vec<PathBuf> = wanted
            .iter()
            .filter(|path| !watched.contains(path))
            .cloned()
            .collect();
        for path in to_add {
            if debouncer
                .watch(&path, notify::RecursiveMode::NonRecursive)
                .is_ok()
            {
                watched.push(path);
            }
        }
        if prune {
            watched.retain(|path| {
                if wanted.contains(path) {
                    return true;
                }
                debouncer.unwatch(path).is_ok()
            });
        }
    }

    pub(crate) fn stop(self) {
        if let Ok(mutex) = Arc::try_unwrap(self.debouncer) {
            let debouncer = mutex.into_inner().ok();
            if let Some(debouncer) = debouncer {
                debouncer.stop();
            }
        }
    }
}

struct HintRelay {
    ctx: Arc<FolderCtx>,
    out: mpsc::Sender<FolderMsg>,
}

impl notify_debouncer_full::DebounceEventHandler for HintRelay {
    fn handle_event(&mut self, result: DebounceEventResult) {
        match result {
            Ok(events) => {
                let mut paths: Vec<crate::util::paths::RelativePath> = Vec::new();
                if events.iter().any(|event| event.need_rescan()) {
                    let _ = self.out.try_send(FolderMsg::Rescan);
                }
                for event in &events {
                    for raw in &event.paths {
                        if let Some(rel) = self.ctx.strip_root(raw)
                            && !super::is_permanently_excluded(&rel)
                        {
                            paths.push(rel);
                        }
                    }
                }
                if !paths.is_empty() {
                    let _ = self.out.try_send(FolderMsg::Hint(paths));
                }
            }
            Err(errors) => {
                if errors
                    .iter()
                    .any(|error| matches!(error.kind, notify::ErrorKind::MaxFilesWatch))
                {
                    let _ = self.out.try_send(FolderMsg::WatchLimit);
                }
                for error in errors {
                    tracing::debug!("folder {}: watcher error: {error}", self.ctx.spec.name);
                }
            }
        }
    }
}

fn notify_error(error: notify::Error) -> io::Error {
    io::Error::other(error.to_string())
}

pub(crate) fn start(ctx: Arc<FolderCtx>, msgs: mpsc::Sender<FolderMsg>) -> io::Result<WatchHandle> {
    let kind = DebouncerGuard::kind();
    let recursive = matches!(
        kind,
        notify::WatcherKind::Fsevent | notify::WatcherKind::ReadDirectoryChangesWatcher
    );
    let (relay_tx, mut relay_rx) = mpsc::channel::<FolderMsg>(RELAY_CHANNEL);
    let mut debouncer = notify_debouncer_full::new_debouncer(
        DEBOUNCE,
        None,
        HintRelay {
            ctx: ctx.clone(),
            out: relay_tx,
        },
    )
    .map_err(notify_error)?;
    let mode = if recursive {
        notify::RecursiveMode::Recursive
    } else {
        notify::RecursiveMode::NonRecursive
    };
    debouncer.watch(&ctx.root, mode).map_err(notify_error)?;
    let watched = vec![ctx.root.clone()];
    let shared = Arc::new(Mutex::new(debouncer));
    let watched = Arc::new(Mutex::new(watched));
    tokio::spawn(async move {
        while let Some(msg) = relay_rx.recv().await {
            let _ = msgs.try_send(msg);
        }
    });
    Ok(WatchHandle {
        root: ctx.root.clone(),
        debouncer: shared,
        recursive,
        watched,
    })
}
