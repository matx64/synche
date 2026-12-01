use crate::{
    application::AppState,
    domain::{CanonicalPath, RelativePath},
};
use ignore::gitignore::Gitignore;
use std::{collections::HashMap, sync::Arc};
use tokio::sync::RwLock;
use tracing::{info, warn};

/// Maintains per-directory `.gitignore` rules so the entry manager
/// can skip files the user does not want synchronized.
///
/// Keyed by the relative directory that owns each `.gitignore`;
/// `is_ignored` walks the prefix chain of a path so a deeper
/// `.gitignore` can layer on top of a parent one (matching git's own
/// semantics).
pub struct IgnoreHandler {
    state: Arc<AppState>,
    gis: RwLock<HashMap<String, Gitignore>>,
}

impl IgnoreHandler {
    pub fn new(state: Arc<AppState>) -> Self {
        Self {
            state,
            gis: Default::default(),
        }
    }

    /// Parses a `.gitignore` and registers it under the directory
    /// that contains it. A subsequent insert for the same key
    /// replaces the previous rules, providing live edits.
    pub async fn insert_gitignore(&self, gitignore_path: &CanonicalPath) {
        let (gi, err) = Gitignore::new(gitignore_path);

        if let Some(err) = err {
            warn!("Gitignore error: {err}");
        }

        if gi.is_empty() {
            return;
        };

        if let Ok(path_relative) = RelativePath::new(gitignore_path, self.state.home_path())
            && let Some(relative) = path_relative.strip_suffix("/.gitignore")
        {
            self.gis.write().await.insert(relative.to_string(), gi);
            info!("Inserted or Updated .gitignore: {relative}");
        }
    }

    /// Returns `true` if any registered `.gitignore` (at `relative`
    /// or any ancestor) matches `path`.
    pub async fn is_ignored(&self, path: &CanonicalPath, relative: &RelativePath) -> bool {
        let gis = self.gis.read().await;
        if gis.is_empty() {
            return false;
        }

        let is_dir = path.is_dir();

        let mut current_path = String::with_capacity(relative.len());

        let mut parts = relative.split('/').peekable();
        while let Some(part) = parts.next() {
            if parts.peek().is_none() {
                break;
            }

            if !current_path.is_empty() {
                current_path.push('/');
            }
            current_path.push_str(part);

            if let Some(gi) = gis.get(&current_path)
                && gi.matched_path_or_any_parents(path, is_dir).is_ignore()
            {
                return true;
            }
        }
        false
    }

    /// Drops the rules registered for the directory containing
    /// `relative` (which must end in `/.gitignore`).
    pub async fn remove_gitignore(&self, relative: &RelativePath) {
        if let Some(key) = relative.strip_suffix("/.gitignore") {
            self.gis.write().await.remove(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::test_support::{TestEnv, test_env};
    use std::fs;
    use tempfile::TempDir;

    async fn setup_test_env() -> (TempDir, TestEnv, Arc<AppState>, IgnoreHandler) {
        let env = test_env().await;
        // Create a sub-dir inside the test's isolated home so the test gets
        // a working sync-dir scaffold without colliding with other tests.
        let temp_dir = TempDir::new_in(env.home_path()).unwrap();
        let handler = IgnoreHandler::new(env.state.clone());
        let state = env.state.clone();
        (temp_dir, env, state, handler)
    }

    fn create_gitignore(dir: &CanonicalPath, patterns: &[&str]) -> CanonicalPath {
        let gitignore_path = dir.join(".gitignore");
        fs::write(&gitignore_path, patterns.join("\n")).unwrap();
        gitignore_path
    }
    #[tokio::test]
    async fn is_ignored_gitignore_semantics() {
        let (temp_dir, _env, state, handler) = setup_test_env().await;
        let sync_dir = CanonicalPath::from_absolute(temp_dir.path());
        let rel = |path: &CanonicalPath| RelativePath::new(path, state.home_path()).unwrap();

        let unregistered = sync_dir.join("test.log");
        assert!(
            !handler.is_ignored(&unregistered, &rel(&unregistered)).await,
            "no gitignore registered: nothing is ignored"
        );

        let gitignore = create_gitignore(&sync_dir, &["*.log", "*.tmp"]);
        handler.insert_gitignore(&gitignore).await;
        let log_file = sync_dir.join("debug.log");
        fs::write(&log_file, "test").unwrap();
        let txt_file = sync_dir.join("readme.txt");
        fs::write(&txt_file, "test").unwrap();
        assert!(
            handler.is_ignored(&log_file, &rel(&log_file)).await,
            "file pattern *.log matches debug.log"
        );
        assert!(
            !handler.is_ignored(&txt_file, &rel(&txt_file)).await,
            "file pattern *.log does not match readme.txt"
        );

        let dir_gitignore = create_gitignore(&sync_dir, &["temp/", "build/"]);
        handler.insert_gitignore(&dir_gitignore).await;
        let temp_sub = sync_dir.join("temp");
        fs::create_dir(&temp_sub).unwrap();
        let src_sub = sync_dir.join("src");
        fs::create_dir(&src_sub).unwrap();
        assert!(
            handler.is_ignored(&temp_sub, &rel(&temp_sub)).await,
            "directory pattern temp/ matches temp/"
        );
        assert!(
            !handler.is_ignored(&src_sub, &rel(&src_sub)).await,
            "directory pattern temp/ does not match src/"
        );

        create_gitignore(&sync_dir, &["*.log"]);
        let nested_dir = sync_dir.join("subdir");
        fs::create_dir(&nested_dir).unwrap();
        create_gitignore(&nested_dir, &["*.tmp"]);
        handler.insert_gitignore(&sync_dir.join(".gitignore")).await;
        handler
            .insert_gitignore(&nested_dir.join(".gitignore"))
            .await;
        let nested_log = nested_dir.join("test.log");
        fs::write(&nested_log, "test").unwrap();
        let nested_tmp = nested_dir.join("test.tmp");
        fs::write(&nested_tmp, "test").unwrap();
        let nested_txt = nested_dir.join("test.txt");
        fs::write(&nested_txt, "test").unwrap();
        assert!(
            handler.is_ignored(&nested_log, &rel(&nested_log)).await,
            "nested dir inherits the root *.log pattern"
        );
        assert!(
            handler.is_ignored(&nested_tmp, &rel(&nested_tmp)).await,
            "nested *.tmp pattern applies inside the nested dir"
        );
        assert!(
            !handler.is_ignored(&nested_txt, &rel(&nested_txt)).await,
            "a nested file matching no pattern is not ignored"
        );

        let deep = sync_dir.join("a/b/c");
        fs::create_dir_all(&deep).unwrap();
        let deep_log = deep.join("deep.log");
        fs::write(&deep_log, "test").unwrap();
        assert!(
            handler.is_ignored(&deep_log, &rel(&deep_log)).await,
            "deep nesting inherits the root registry"
        );

        let updated = create_gitignore(&sync_dir, &["*.log", "*.tmp"]);
        handler.insert_gitignore(&updated).await;
        let tmp_file = sync_dir.join("test.tmp");
        fs::write(&tmp_file, "test").unwrap();
        assert!(
            handler.is_ignored(&tmp_file, &rel(&tmp_file)).await,
            "a live gitignore edit takes effect without re-registration"
        );

        let negated = create_gitignore(&sync_dir, &["*.log", "!important.log"]);
        handler.insert_gitignore(&negated).await;
        let normal_log = sync_dir.join("debug.log");
        fs::write(&normal_log, "test").unwrap();
        let important_log = sync_dir.join("important.log");
        fs::write(&important_log, "test").unwrap();
        assert!(
            handler.is_ignored(&normal_log, &rel(&normal_log)).await,
            "negation keeps the base pattern matching other files"
        );
        assert!(
            !handler
                .is_ignored(&important_log, &rel(&important_log))
                .await,
            "!important.log overrides *.log"
        );

        handler.remove_gitignore(&rel(&negated)).await;
        let after_remove = sync_dir.join("another.log");
        fs::write(&after_remove, "test").unwrap();
        assert!(
            !handler.is_ignored(&after_remove, &rel(&after_remove)).await,
            "patterns stop applying after remove_gitignore"
        );

        let empty = create_gitignore(&sync_dir, &[]);
        handler.insert_gitignore(&empty).await;
        let any_file = sync_dir.join("whatever.log");
        fs::write(&any_file, "test").unwrap();
        assert!(
            !handler.is_ignored(&any_file, &rel(&any_file)).await,
            "an empty .gitignore registers no patterns"
        );
    }
}
