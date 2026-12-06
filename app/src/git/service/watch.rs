use notify_debouncer_full::{DebounceEventResult, Debouncer, RecommendedCache};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::mpsc;

const DEBOUNCE: Duration = Duration::from_millis(500);

pub(super) struct RepoWatcher(Debouncer<notify::RecommendedWatcher, RecommendedCache>);

impl RepoWatcher {
    pub(super) fn new(changed: mpsc::UnboundedSender<Vec<PathBuf>>) -> io::Result<Self> {
        let debouncer = notify_debouncer_full::new_debouncer(
            DEBOUNCE,
            None,
            move |result: DebounceEventResult| match result {
                Ok(events) => {
                    let paths: Vec<PathBuf> = events
                        .iter()
                        .filter(|event| !event.kind.is_access())
                        .flat_map(|event| event.paths.clone())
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
        )
        .map_err(io::Error::other)?;
        Ok(Self(debouncer))
    }

    pub(super) fn watch(&mut self, git_dir: &Path) {
        self.unwatch(git_dir);
        let targets = [
            (git_dir.to_path_buf(), notify::RecursiveMode::NonRecursive),
            (git_dir.join("refs"), notify::RecursiveMode::Recursive),
            (git_dir.join("reftable"), notify::RecursiveMode::Recursive),
        ];
        for (path, mode) in targets {
            if path.is_dir()
                && let Err(error) = self.0.watch(&path, mode)
            {
                tracing::warn!("could not watch {}: {error}", path.display());
            }
        }
    }

    pub(super) fn unwatch(&mut self, git_dir: &Path) {
        for path in [
            git_dir.join("refs"),
            git_dir.join("reftable"),
            git_dir.to_path_buf(),
        ] {
            let _ = self.0.unwatch(path);
        }
    }
}
