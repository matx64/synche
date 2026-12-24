#[cfg(windows)]
use crate::git::is_dot_git;
#[cfg(windows)]
use notify_debouncer_full::NoCache as Cache;
#[cfg(unix)]
use notify_debouncer_full::RecommendedCache as Cache;
use notify_debouncer_full::{DebounceEventResult, Debouncer, new_debouncer_opt};
#[cfg(windows)]
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::mpsc;

const DEBOUNCE: Duration = Duration::from_millis(500);

pub(super) struct RepoWatcher {
    debouncer: Debouncer<notify::RecommendedWatcher, Cache>,
    #[cfg(windows)]
    roots: HashMap<PathBuf, HashSet<PathBuf>>,
}

#[cfg(unix)]
fn is_git_state(_: &Path) -> bool {
    true
}

#[cfg(windows)]
fn is_git_state(path: &Path) -> bool {
    let mut names = path.components().map(|component| component.as_os_str());
    names.any(is_dot_git) && names.next().is_none_or(|name| name != "objects")
}

impl RepoWatcher {
    pub(super) fn new(changed: mpsc::UnboundedSender<Vec<PathBuf>>) -> io::Result<Self> {
        let debouncer = new_debouncer_opt(
            notify_debouncer_full::Config::default().with_timeout(DEBOUNCE),
            move |result: DebounceEventResult| match result {
                Ok(events) => {
                    let paths: Vec<PathBuf> = events
                        .iter()
                        .filter(|event| !event.kind.is_access())
                        .flat_map(|event| event.paths.clone())
                        .filter(|path| is_git_state(path))
                        .collect();
                    if !paths.is_empty() {
                        let _ = changed.send(paths);
                    }
                }
                Err(errors) => {
                    for error in errors {
                        tracing::debug!("repository watcher error: {error}");
                    }
                }
            },
            Cache::new(),
        )
        .map_err(io::Error::other)?;
        Ok(Self {
            debouncer,
            #[cfg(windows)]
            roots: HashMap::new(),
        })
    }

    #[cfg(windows)]
    pub(super) fn watch(&mut self, root: &Path, git_dir: &Path) {
        let known = self.roots.get(root);
        if known.is_some_and(|git_dirs| !git_dirs.contains(git_dir)) {
            self.roots
                .entry(root.to_path_buf())
                .or_default()
                .insert(git_dir.to_path_buf());
            return;
        }
        if known.is_some() {
            let _ = self.debouncer.unwatch(root);
        }
        if let Err(error) = self.debouncer.watch(root, notify::RecursiveMode::Recursive) {
            tracing::warn!("could not watch {}: {error}", root.display());
            return;
        }
        self.roots
            .entry(root.to_path_buf())
            .or_default()
            .insert(git_dir.to_path_buf());
    }

    #[cfg(windows)]
    pub(super) fn unwatch(&mut self, git_dir: &Path) {
        let debouncer = &mut self.debouncer;
        self.roots.retain(|root, git_dirs| {
            git_dirs.remove(git_dir);
            if git_dirs.is_empty() {
                let _ = debouncer.unwatch(root);
            }
            !git_dirs.is_empty()
        });
    }

    #[cfg(unix)]
    pub(super) fn watch(&mut self, _: &Path, git_dir: &Path) {
        self.unwatch(git_dir);
        let targets = [
            (git_dir.to_path_buf(), notify::RecursiveMode::NonRecursive),
            (git_dir.join("refs"), notify::RecursiveMode::Recursive),
            (git_dir.join("reftable"), notify::RecursiveMode::Recursive),
        ];
        for (path, mode) in targets {
            if let Err(error) = path
                .is_dir()
                .then(|| self.debouncer.watch(&path, mode))
                .transpose()
            {
                tracing::warn!("could not watch {}: {error}", path.display());
            }
        }
    }

    #[cfg(unix)]
    pub(super) fn unwatch(&mut self, git_dir: &Path) {
        for path in [
            git_dir.join("refs"),
            git_dir.join("reftable"),
            git_dir.to_path_buf(),
        ] {
            let _ = self.debouncer.unwatch(path);
        }
    }
}
