use crate::util::paths::RelativePath;
use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub const SYNCHENAME: &str = ".syncheignore";
pub const GITNAME: &str = ".gitignore";
pub const WORKTREE_INCLUDE: &str = ".worktreeinclude";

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
}

impl ChainCache {
    pub fn new() -> Self {
        Self::default()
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

    pub fn decide(
        &self,
        root: &Path,
        rel: &RelativePath,
        is_dir: bool,
        cache: &mut ChainCache,
    ) -> Decision {
        if super::is_permanently_excluded(rel) {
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
        if self.worktreeinclude_matches(root, &abs, is_dir, cache) {
            return Decision::None;
        }
        self.chain_decision(root, &abs, is_dir, cache, GITNAME, false)
    }

    fn worktreeinclude_matches(
        &self,
        _root: &Path,
        abs: &Path,
        is_dir: bool,
        cache: &mut ChainCache,
    ) -> bool {
        for dir in ancestor_dirs(abs) {
            let path = dir.join(WORKTREE_INCLUDE);
            let rules = cached_rules(cache, &path, || parse_ignore_file(&path));
            if let Some(rules) = rules {
                let rel_to_dir = abs.strip_prefix(&dir).unwrap_or(abs);
                if matches!(rules.matched(rel_to_dir, is_dir), ignore::Match::Ignore(_)) {
                    return true;
                }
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
        let mut decision = Decision::None;
        if with_config && !self.config_patterns.is_empty() {
            let rules = cached_rules(cache, &root.join("<>config"), || {
                rules_from_patterns(&self.config_patterns, root)
            });
            if let Some(rules) = rules {
                decision = from_match(rules.matched_path_or_any_parents(abs, is_dir));
            }
        }
        for dir in ancestor_dirs(abs) {
            let path = dir.join(file_name);
            let rules = cached_rules(cache, &path, || parse_ignore_file(&path));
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

fn ancestor_dirs(abs: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut current = abs.parent();
    while let Some(dir) = current {
        if dir == Path::new("/") {
            break;
        }
        dirs.push(dir.to_path_buf());
        current = dir.parent();
    }
    dirs.reverse();
    dirs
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

pub fn parse_ignore_file(path: &Path) -> Option<Gitignore> {
    if !path.is_file() {
        return None;
    }
    let mut builder = GitignoreBuilder::new(path.parent().unwrap_or(Path::new("/")));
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
