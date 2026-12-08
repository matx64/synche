use super::{FolderCtx, FolderMsg};
use crate::util::paths::RelativePath;
use crate::util::sync::MutexExt;
use notify_debouncer_full::{DebounceEventResult, Debouncer, RecommendedCache};
use std::collections::HashSet;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::mpsc;

const DEBOUNCE: Duration = Duration::from_secs(1);

type DebouncerGuard = Debouncer<notify::RecommendedWatcher, RecommendedCache>;

#[derive(Clone)]
pub(crate) struct WatchHandle {
    root: PathBuf,
    ctx: Arc<FolderCtx>,
    debouncer: Arc<Mutex<DebouncerGuard>>,
    recursive: bool,
    watched: Arc<Mutex<HashSet<PathBuf>>>,
}

impl WatchHandle {
    pub(crate) fn sync(&self, found_dirs: &[PathBuf], prune: bool) {
        if self.recursive {
            return;
        }
        let mut debouncer = self.debouncer.locked();
        let mut watched = self.watched.locked();
        let mut wanted: Vec<PathBuf> = found_dirs.to_vec();
        if prune {
            wanted.push(self.root.clone());
        }
        wanted.sort();
        wanted.dedup();
        let to_add: Vec<PathBuf> = wanted
            .iter()
            .filter(|path| !watched.contains(*path))
            .cloned()
            .collect();
        for path in to_add {
            match debouncer.watch(&path, notify::RecursiveMode::NonRecursive) {
                Ok(()) => {
                    watched.insert(path);
                }
                Err(error) => {
                    if note_watch_limit(&self.ctx, &error) {
                        break;
                    }
                }
            }
        }
        if prune {
            let wanted: HashSet<&PathBuf> = wanted.iter().collect();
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
            mutex
                .into_inner()
                .unwrap_or_else(PoisonError::into_inner)
                .stop();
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

pub(crate) fn note_watch_limit(ctx: &FolderCtx, error: &notify::Error) -> bool {
    let limited = matches!(error.kind, notify::ErrorKind::MaxFilesWatch);
    if limited {
        ctx.note_watch_limit();
    }
    limited
}

fn repo_marker_parent(
    ctx: &FolderCtx,
    raw: &std::path::Path,
    kind: &notify::EventKind,
) -> Option<Option<RelativePath>> {
    if !matches!(
        kind,
        notify::EventKind::Any
            | notify::EventKind::Create(_)
            | notify::EventKind::Remove(_)
            | notify::EventKind::Modify(notify::event::ModifyKind::Name(_))
    ) || !raw.file_name().is_some_and(crate::git::is_dot_git)
    {
        return None;
    }
    let parent = ctx.strip_root(raw.parent()?)?;
    if parent.as_ref().is_some_and(super::is_permanently_excluded) {
        return None;
    }
    Some(parent)
}

fn is_ignore_file(rel: &RelativePath) -> bool {
    let name = rel.as_str().rsplit('/').next().unwrap_or(rel.as_str());
    name == super::ignore::SYNCHENAME
        || name == super::ignore::GITNAME
        || name == super::ignore::INCLUDENAME
}

impl notify_debouncer_full::DebounceEventHandler for HintRelay {
    fn handle_event(&mut self, result: DebounceEventResult) {
        match result {
            Ok(events) => {
                let mut rescan = events.iter().any(|event| event.need_rescan());
                let mut paths: Vec<RelativePath> = Vec::new();
                for event in &events {
                    for raw in &event.paths {
                        if let Some(parent) = repo_marker_parent(&self.ctx, raw, &event.kind) {
                            match parent {
                                Some(parent) => paths.push(parent),
                                None => rescan = true,
                            }
                        }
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
                let mut limited = false;
                for error in &errors {
                    limited |= note_watch_limit(&self.ctx, error);
                }
                if limited {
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
    let watched = HashSet::from([ctx.root.clone()]);
    let shared = Arc::new(Mutex::new(debouncer));
    let watched = Arc::new(Mutex::new(watched));
    Ok(WatchHandle {
        root: ctx.root.clone(),
        ctx,
        debouncer: shared,
        recursive,
        watched,
    })
}
