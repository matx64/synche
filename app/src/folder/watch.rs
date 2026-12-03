use super::{FolderCtx, FolderMsg};
use notify_debouncer_full::{DebounceEventResult, Debouncer, RecommendedCache};
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

const DEBOUNCE: Duration = Duration::from_secs(1);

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

fn root_event_needs_guard(kind: &notify::EventKind) -> bool {
    matches!(
        kind,
        notify::EventKind::Remove(_)
            | notify::EventKind::Other
            | notify::EventKind::Modify(notify::event::ModifyKind::Name(_))
    )
}

fn is_ignore_file(rel: &crate::util::paths::RelativePath) -> bool {
    let name = rel.as_str().rsplit('/').next().unwrap_or(rel.as_str());
    name == super::ignore::SYNCHENAME || name == super::ignore::GITNAME
}

impl notify_debouncer_full::DebounceEventHandler for HintRelay {
    fn handle_event(&mut self, result: DebounceEventResult) {
        match result {
            Ok(events) => {
                let mut rescan = events.iter().any(|event| event.need_rescan());
                let mut paths: Vec<crate::util::paths::RelativePath> = Vec::new();
                for event in &events {
                    for raw in &event.paths {
                        match self.ctx.strip_root(raw) {
                            Some(Some(rel)) if !super::is_permanently_excluded(&rel) => {
                                rescan |= is_ignore_file(&rel);
                                paths.push(rel);
                            }
                            Some(None) => rescan |= root_event_needs_guard(&event.kind),
                            _ => {}
                        }
                    }
                }
                if rescan || !paths.is_empty() {
                    self.ctx.push_hints(rescan, paths);
                    let _ = self.out.try_send(FolderMsg::Wake);
                }
            }
            Err(errors) => {
                if errors
                    .iter()
                    .any(|error| matches!(error.kind, notify::ErrorKind::MaxFilesWatch))
                {
                    self.ctx.note_watch_limit();
                    let _ = self.out.try_send(FolderMsg::Wake);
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
    let mut debouncer = notify_debouncer_full::new_debouncer(
        DEBOUNCE,
        None,
        HintRelay {
            ctx: ctx.clone(),
            out: msgs,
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
    Ok(WatchHandle {
        root: ctx.root.clone(),
        debouncer: shared,
        recursive,
        watched,
    })
}
