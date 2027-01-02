use crate::git::BoundaryCache;
use crate::util::paths::RelativePath;
use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub const SYNCHENAME: &str = ".syncheignore";
pub const GITNAME: &str = ".gitignore";
pub const INCLUDENAME: &str = ".worktreeinclude";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Decision {
    #[default]
    None,
    Ignore,
    Whitelist,
}

impl Decision {
    pub fn is_ignored(self) -> bool {
        self == Decision::Ignore
    }
}

#[derive(Default)]
pub struct ChainCache {
    entries: HashMap<PathBuf, Option<Gitignore>>,
    repo_top: Option<PathBuf>,
    boundaries: BoundaryCache,
    repo_dirs: HashMap<PathBuf, bool>,
}

impl ChainCache {
    pub fn new() -> Self {
        Self::default()
    }
}

#[derive(Clone, Default)]
pub(crate) struct KeptIgnores(Vec<(PathBuf, Gitignore)>);

impl KeptIgnores {
    pub(super) fn add(&mut self, file: PathBuf, text: &str) {
        let Some(base) = file.parent() else {
            return;
        };
        let mut builder = GitignoreBuilder::new(base);
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        if text
            .lines()
            .any(|line| builder.add_line(None, line).is_err())
        {
            return;
        }
        if let Ok(rules) = builder.build() {
            self.0.push((file, rules));
        }
    }

    pub(super) fn cache(&self) -> Option<ChainCache> {
        (!self.0.is_empty()).then(|| ChainCache {
            entries: self
                .0
                .iter()
                .map(|(file, rules)| (file.clone(), Some(rules.clone())))
                .collect(),
            ..ChainCache::default()
        })
    }
}

#[derive(Clone)]
pub struct IgnoreRules {
    config_patterns: Vec<String>,
}

impl IgnoreRules {
    pub fn new(config_patterns: Vec<String>) -> Self {
        Self { config_patterns }
    }

    pub fn config_patterns(&self) -> &[String] {
        &self.config_patterns
    }

    pub fn is_ignored(
        &self,
        root: &Path,
        rel: &RelativePath,
        is_dir: bool,
        cache: &mut ChainCache,
    ) -> bool {
        self.decide(root, rel, is_dir, cache).is_ignored()
    }

    pub fn only_git_ignores(
        &self,
        root: &Path,
        rel: &RelativePath,
        is_dir: bool,
        cache: &mut ChainCache,
    ) -> bool {
        self.is_ignored(root, rel, is_dir, cache)
            && !super::is_permanently_excluded(rel)
            && !crate::git::within_boundary(root, rel, is_dir, &mut cache.boundaries)
            && ignore_test_path(rel).is_some_and(|path| {
                let abs = root.join(path.as_str());
                self.chain_decision(root, &abs, is_dir, cache, SYNCHENAME, true) != Decision::Ignore
            })
    }

    pub fn decide(
        &self,
        root: &Path,
        rel: &RelativePath,
        is_dir: bool,
        cache: &mut ChainCache,
    ) -> Decision {
        self.decide_entry(root, rel, is_dir, true, cache)
    }

    pub fn decide_listed(
        &self,
        root: &Path,
        rel: &RelativePath,
        is_dir: bool,
        cache: &mut ChainCache,
    ) -> Decision {
        self.decide_entry(root, rel, is_dir, is_dir, cache)
    }

    fn decide_entry(
        &self,
        root: &Path,
        rel: &RelativePath,
        is_dir: bool,
        leaf_may_be_dir: bool,
        cache: &mut ChainCache,
    ) -> Decision {
        if super::is_permanently_excluded(rel)
            || crate::git::within_boundary(root, rel, leaf_may_be_dir, &mut cache.boundaries)
        {
            return Decision::Ignore;
        }
        let Some(test_path) = ignore_test_path(rel) else {
            return Decision::None;
        };
        let abs = root.join(test_path.as_str());
        let synche = self.chain_decision(root, &abs, is_dir, cache, SYNCHENAME, true);
        if synche != Decision::None {
            return synche;
        }
        let git = self.chain_decision(root, &abs, is_dir, cache, GITNAME, false);
        if git != Decision::Ignore {
            return git;
        }
        if self.included_by_worktree(root, &abs, is_dir, cache) {
            return Decision::None;
        }
        Decision::Ignore
    }

    fn included_by_worktree(
        &self,
        root: &Path,
        abs: &Path,
        is_dir: bool,
        cache: &mut ChainCache,
    ) -> bool {
        let boundary = repo_top(root, cache);
        for dir in ancestor_dirs(abs, &boundary).into_iter().rev() {
            let is_repo = *cache
                .repo_dirs
                .entry(dir.clone())
                .or_insert_with(|| std::fs::symlink_metadata(dir.join(".git")).is_ok());
            if is_repo {
                let include = dir.join(INCLUDENAME);
                let rules =
                    cached_rules(cache, &include, || parse_ignore_file(&include, &boundary));
                return rules.is_some_and(|rules| {
                    rules.matched_path_or_any_parents(abs, is_dir).is_ignore()
                });
            }
        }
        false
    }

    fn chain_decision(
        &self,
        root: &Path,
        abs: &Path,
        is_dir: bool,
        cache: &mut ChainCache,
        file_name: &str,
        with_config: bool,
    ) -> Decision {
        let boundary = repo_top(root, cache);
        let mut decision = Decision::None;
        if !with_config {
            let exclude = info_exclude_path(&boundary);
            if let Some(exclude) = exclude {
                let rules = cached_rules(cache, &exclude, || {
                    parse_ignore_file_at(&exclude, &boundary, &boundary)
                });
                if let Some(rules) = rules {
                    decision = from_match(rules.matched_path_or_any_parents(abs, is_dir));
                }
            }
        }
        if with_config && !self.config_patterns.is_empty() {
            let rules = cached_rules(cache, &root.join("<>config"), || {
                rules_from_patterns(&self.config_patterns, root)
            });
            if let Some(rules) = rules {
                decision = from_match(rules.matched_path_or_any_parents(abs, is_dir));
            }
        }
        for dir in ancestor_dirs(abs, &boundary) {
            let path = dir.join(file_name);
            let rules = cached_rules(cache, &path, || parse_ignore_file(&path, &boundary));
            if let Some(rules) = rules {
                let matched = rules.matched_path_or_any_parents(abs, is_dir);
                let decided = from_match(matched);
                if decided != Decision::None {
                    decision = decided;
                }
            }
        }
        decision
    }
}

fn from_match<T>(matched: Match<T>) -> Decision {
    if matched.is_ignore() {
        Decision::Ignore
    } else if matched.is_whitelist() {
        Decision::Whitelist
    } else {
        Decision::None
    }
}

fn ancestor_dirs(abs: &Path, boundary: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut current = abs.parent();
    while let Some(dir) = current {
        if !dir.starts_with(boundary) {
            break;
        }
        dirs.push(dir.to_path_buf());
        if dir == boundary {
            break;
        }
        current = dir.parent();
    }
    dirs.reverse();
    dirs
}

fn repo_top(root: &Path, cache: &mut ChainCache) -> PathBuf {
    if let Some(top) = &cache.repo_top {
        return top.clone();
    }
    let top = root
        .ancestors()
        .find(|dir| std::fs::symlink_metadata(dir.join(".git")).is_ok())
        .unwrap_or(root)
        .to_path_buf();
    cache.repo_top = Some(top.clone());
    top
}

fn info_exclude_path(boundary: &Path) -> Option<PathBuf> {
    let dot_git = boundary.join(".git");
    let meta = std::fs::symlink_metadata(&dot_git).ok()?;
    let git_dir = if meta.is_dir() {
        dot_git
    } else {
        let git_dir = crate::git::gitdir_target(boundary)?;
        match std::fs::read_to_string(git_dir.join("commondir")) {
            Ok(common) => {
                let common = Path::new(common.trim());
                if common.is_absolute() {
                    common.to_path_buf()
                } else {
                    git_dir.join(common)
                }
            }
            Err(_) => git_dir,
        }
    };
    Some(git_dir.join("info").join("exclude"))
}

fn cached_rules(
    cache: &mut ChainCache,
    key: &Path,
    build: impl FnOnce() -> Option<Gitignore>,
) -> Option<Gitignore> {
    if !cache.entries.contains_key(key) {
        cache.entries.insert(key.to_path_buf(), build());
    }
    cache.entries.get(key).cloned().flatten()
}

fn ignore_test_path(rel: &RelativePath) -> Option<RelativePath> {
    if rel.is_conflict_file() {
        return rel.conflict_origin();
    }
    Some(rel.clone())
}

pub fn parse_ignore_file(path: &Path, limit: &Path) -> Option<Gitignore> {
    parse_ignore_file_at(path, path.parent().unwrap_or(Path::new("/")), limit)
}

fn parse_ignore_file_at(path: &Path, base: &Path, limit: &Path) -> Option<Gitignore> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() {
        let resolved = std::fs::canonicalize(path).ok()?;
        let fence = std::fs::canonicalize(limit).ok()?;
        if !resolved.starts_with(&fence) || !resolved.is_file() {
            return None;
        }
    } else if !meta.is_file() {
        return None;
    }
    let mut builder = GitignoreBuilder::new(base);
    if builder.add(path).is_some() {
        return None;
    }
    let built = builder.build().ok()?;
    (built.num_ignores() + built.num_whitelists() > 0).then_some(built)
}

pub fn rules_from_patterns(patterns: &[String], base: &Path) -> Option<Gitignore> {
    let mut builder = GitignoreBuilder::new(base);
    for line in patterns {
        let _ = builder.add_line(None, line);
    }
    let built = builder.build().ok()?;
    (built.num_ignores() + built.num_whitelists() > 0).then_some(built)
}

#[cfg(test)]
pub fn match_for_test(rules: &Gitignore, rel: &RelativePath, is_dir: bool) -> Decision {
    from_match(rules.matched(rel.as_str(), is_dir))
}
