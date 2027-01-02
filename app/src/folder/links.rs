use crate::model::FolderId;
use crate::net::messages::MAX_WORKTREES;
use crate::store::{Store, StoreError};
use crate::util::sync::RwLockExt as _;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::RwLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LinkState {
    Synced,
    Local,
    Removed,
}

impl LinkState {
    pub fn text(self) -> &'static str {
        match self {
            LinkState::Synced => "synced",
            LinkState::Local => "local",
            LinkState::Removed => "removed",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        [LinkState::Synced, LinkState::Local, LinkState::Removed]
            .into_iter()
            .find(|state| state.text() == text)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Link {
    pub folder: FolderId,
    pub parent: FolderId,
    pub repo: String,
    pub path: PathBuf,
    pub state: LinkState,
    pub changed_at: i64,
}

#[derive(Default)]
pub struct Links(RwLock<BTreeMap<FolderId, Link>>);

impl Links {
    pub async fn load(&self, store: &Store) -> Result<(), StoreError> {
        let rows = store.worktree_links().await?;
        *self.0.writing() = rows.into_iter().map(|link| (link.folder, link)).collect();
        Ok(())
    }

    pub fn get(&self, folder: FolderId) -> Option<Link> {
        self.0.reading().get(&folder).cloned()
    }

    pub fn all(&self) -> Vec<Link> {
        self.0.reading().values().cloned().collect()
    }

    pub fn of(&self, parent: FolderId, repo: &str) -> Vec<Link> {
        self.0
            .reading()
            .values()
            .filter(|link| link.parent == parent && link.repo == repo)
            .cloned()
            .collect()
    }

    pub async fn save(&self, store: &Store, mut link: Link) -> Result<(), StoreError> {
        link.changed_at = crate::identity::now_unix_ms();
        store.save_worktree_link(&link).await?;
        let (parent, repo) = (link.parent, link.repo.clone());
        self.0.writing().insert(link.folder, link);
        let mut removed: Vec<Link> = self
            .of(parent, &repo)
            .into_iter()
            .filter(|link| link.state == LinkState::Removed)
            .collect();
        removed.sort_by_key(|link| std::cmp::Reverse(link.changed_at));
        for old in removed.into_iter().skip(MAX_WORKTREES) {
            if store.folder_row(old.folder).await?.is_none() {
                self.forget(store, old.folder).await?;
            }
        }
        Ok(())
    }

    pub async fn forget(&self, store: &Store, folder: FolderId) -> Result<(), StoreError> {
        store.forget_worktree_link(folder).await?;
        self.0.writing().remove(&folder);
        Ok(())
    }
}
