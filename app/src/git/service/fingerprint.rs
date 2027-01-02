use super::{GitService, RepoKey};
use crate::folder::{FolderCtx, GitNote};
use std::collections::hash_map::DefaultHasher;
use std::fs::{Metadata, read_dir, symlink_metadata};
use std::hash::{Hash, Hasher};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Fingerprint {
    pub refs: u64,
    pub index: u64,
}

fn stamp(meta: &Metadata, hasher: &mut impl Hasher) {
    meta.is_dir().hash(hasher);
    meta.len().hash(hasher);
    meta.modified().ok().hash(hasher);
    #[cfg(unix)]
    std::os::unix::fs::MetadataExt::ino(meta).hash(hasher);
}

fn entry(path: &Path, hasher: &mut impl Hasher) {
    match symlink_metadata(path) {
        Ok(meta) => stamp(&meta, hasher),
        Err(_) => false.hash(hasher),
    }
}

fn tree(directory: &Path, hasher: &mut impl Hasher) {
    entry(directory, hasher);
    let Ok(entries) = read_dir(directory) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for found in entries {
        found.file_name().hash(hasher);
        let Ok(meta) = found.metadata() else {
            continue;
        };
        if meta.is_dir() {
            tree(&found.path(), hasher);
        } else {
            stamp(&meta, hasher);
        }
    }
}

fn worktrees(directory: &Path, hasher: &mut impl Hasher) {
    let Ok(entries) = read_dir(directory) else {
        return;
    };
    let mut names: Vec<_> = entries.flatten().map(|entry| entry.file_name()).collect();
    names.sort();
    for name in names {
        let admin = directory.join(&name);
        name.hash(hasher);
        std::fs::read(admin.join("HEAD")).ok().hash(hasher);
        entry(&admin.join("locked"), hasher);
        entry(&admin.join("reftable/tables.list"), hasher);
        let target = std::fs::read_to_string(admin.join("gitdir")).ok();
        target.hash(hasher);
        target
            .is_some_and(|target| admin.join(target.trim_end()).exists())
            .hash(hasher);
    }
}

fn on_disk(git_dir: &Path, hasher: &mut impl Hasher) -> u64 {
    std::fs::read(git_dir.join("HEAD")).ok().hash(hasher);
    for name in ["packed-refs", "config", "info/exclude"] {
        entry(&git_dir.join(name), hasher);
    }
    tree(&git_dir.join("refs"), hasher);
    tree(&git_dir.join("reftable"), hasher);
    worktrees(&git_dir.join("worktrees"), hasher);
    let mut index = DefaultHasher::new();
    entry(&git_dir.join("index"), &mut index);
    index.finish()
}

impl GitService {
    pub(super) async fn fingerprint(
        &self,
        key: &RepoKey,
        ctx: &FolderCtx,
        git_dir: &Path,
    ) -> Option<Fingerprint> {
        let mut hasher = DefaultHasher::new();
        let mut shared = ctx.peers();
        shared.sort();
        shared.hash(&mut hasher);
        ctx.local_worktrees().hash(&mut hasher);
        ctx.pending_worktrees().hash(&mut hasher);
        self.linked_to(key).hash(&mut hasher);
        self.announced_worktrees(key).hash(&mut hasher);
        ctx.git_notes_of(GitNote::Worktree).hash(&mut hasher);
        let git_dir = git_dir.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let index = on_disk(&git_dir, &mut hasher);
            Fingerprint {
                refs: hasher.finish(),
                index,
            }
        })
        .await
        .ok()
    }
}
