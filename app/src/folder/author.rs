use crate::folder::sys::{StatInfo, lstat, stat_executable};
use crate::model::{FileInfo, Kind, Version, VersionFull};
use crate::util::hash::{ContentHash, FileSignature, compute_hash_blocking};
use crate::util::paths::RelativePath;

use super::actor::FolderActor;
use super::apply::{BatchState, IndexRow};

pub(crate) enum DrawFail {
    Holdoff,
    Full,
    Other(String),
}

impl DrawFail {
    pub(crate) fn to_message(&self) -> String {
        match self {
            DrawFail::Holdoff => "authoring held off".to_string(),
            DrawFail::Full => VersionFull.to_string(),
            DrawFail::Other(msg) => msg.clone(),
        }
    }
}

pub(crate) enum Recheck {
    Fresh,
    InSync(Option<FileSignature>),
    Authored(Box<IndexRow>),
    Holdoff,
    Missing,
}

pub(crate) enum DiskContent {
    Regular { hash: ContentHash, executable: bool },
    Directory,
    Symlink { target: String },
}

pub(crate) fn content_kind(content: &DiskContent) -> Kind {
    match content {
        DiskContent::Directory => Kind::Dir,
        DiskContent::Symlink { .. } => Kind::Symlink,
        DiskContent::Regular { .. } => Kind::File,
    }
}

pub(crate) fn disk_matches_row(content: &DiskContent, row: &FileInfo) -> bool {
    if row.deleted {
        return false;
    }
    match content {
        DiskContent::Regular { hash, executable } => {
            row.kind == Kind::File
                && row.hash.as_ref() == Some(hash)
                && row.executable == *executable
        }
        DiskContent::Directory => row.kind == Kind::Dir,
        DiskContent::Symlink { target } => {
            row.kind == Kind::Symlink && row.symlink_target.as_deref() == Some(target.as_str())
        }
    }
}

impl FolderActor {
    pub(crate) async fn author_parent_rows(
        &mut self,
        path: &RelativePath,
        bs: &mut BatchState,
    ) -> Result<(), String> {
        for parent in self.author_missing_parents(path, bs).await? {
            let sig = lstat(&self.ctx.abs(&parent.path)).ok().map(|s| s.sig());
            bs.write_row(IndexRow::from_parts(parent, sig, false));
        }
        Ok(())
    }

    async fn author_missing_parents(
        &mut self,
        path: &RelativePath,
        bs: &mut BatchState,
    ) -> Result<Vec<FileInfo>, String> {
        let mut out = Vec::new();
        let components: Vec<&str> = path.as_str().split('/').collect();
        let mut prefix = String::new();
        for component in components.iter().take(components.len().saturating_sub(1)) {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(component);
            let parent = RelativePath::try_from(prefix.clone()).map_err(|e| e.to_string())?;
            if self.read_row(&parent, bs).await.is_none() {
                let authored = self.author_change_of(Kind::Dir, &parent, bs).await?;
                out.push(authored);
            }
        }
        Ok(out)
    }

    pub(crate) async fn author_change_of(
        &mut self,
        kind: Kind,
        path: &RelativePath,
        bs: &mut BatchState,
    ) -> Result<FileInfo, String> {
        let stat = lstat(&self.ctx.abs(path)).map_err(|e| e.to_string())?;
        let existing = self.read_row(path, bs).await;
        let content = self
            .disk_content(
                path,
                &stat,
                existing
                    .as_ref()
                    .map(|row| row.file.executable)
                    .unwrap_or(false),
            )
            .await?;
        let version = existing
            .as_ref()
            .map(|row| row.file.version.clone())
            .unwrap_or_default();
        self.author_from_content(path, kind, &content, &version, stat.mtime_ns, stat.size)
            .await
    }

    pub(crate) async fn authored_row_for_disk(
        &mut self,
        path: &RelativePath,
        stat: Option<StatInfo>,
        bs: &mut BatchState,
    ) -> Result<IndexRow, DrawFail> {
        let existing = self.read_row(path, bs).await;
        let present = match stat {
            Some(stat) => {
                let content = self
                    .disk_content(
                        path,
                        &stat,
                        existing
                            .as_ref()
                            .map(|row| row.file.executable)
                            .unwrap_or(false),
                    )
                    .await
                    .map_err(DrawFail::Other)?;
                Some((stat, content))
            }
            None => None,
        };
        let base = existing
            .as_ref()
            .map(|row| row.file.version.clone())
            .unwrap_or_default();
        let version = self.author_version(&base).await?;
        match present {
            Some((stat, content)) => {
                let kind = content_kind(&content);
                let (hash, symlink_target, executable) = match &content {
                    DiskContent::Regular { hash, executable } => (Some(*hash), None, *executable),
                    DiskContent::Directory => (None, None, false),
                    DiskContent::Symlink { target } => (None, Some(target.clone()), false),
                };
                let file = FileInfo {
                    path: path.clone(),
                    kind,
                    size: stat.size,
                    mtime_ns: stat.mtime_ns,
                    executable,
                    hash,
                    symlink_target,
                    deleted: false,
                    version,
                    modified_by: self.device,
                    seq: 0,
                };
                Ok(IndexRow::from_parts(file, Some(stat.sig()), false))
            }
            None => {
                let kind = existing.map(|row| row.file.kind).unwrap_or(Kind::File);
                let file = FileInfo {
                    path: path.clone(),
                    kind,
                    size: 0,
                    mtime_ns: 0,
                    executable: false,
                    hash: None,
                    symlink_target: None,
                    deleted: true,
                    version,
                    modified_by: self.device,
                    seq: 0,
                };
                Ok(IndexRow::from_parts(file, None, false))
            }
        }
    }

    pub(crate) async fn recheck_disk(
        &mut self,
        path: &RelativePath,
        local: Option<IndexRow>,
        bs: &mut BatchState,
    ) -> Result<Recheck, String> {
        let stat = match lstat(&self.ctx.abs(path)) {
            Ok(stat) => Some(stat),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                None
            }
            Err(error) => return Err(error.to_string()),
        };
        match (&local, stat) {
            (None, None) => Ok(Recheck::Fresh),
            (Some(local), None) if local.file.deleted => Ok(Recheck::InSync(None)),
            (Some(_), None) if self.restore_mode => Ok(Recheck::Missing),
            (Some(_), None) => match self.authored_row_for_disk(path, None, bs).await {
                Ok(authored) => Ok(Self::persist_authored(authored, bs)),
                Err(DrawFail::Holdoff) => Ok(Recheck::Holdoff),
                Err(error) => Err(error.to_message()),
            },
            (None, Some(stat)) => match self.authored_row_for_disk(path, Some(stat), bs).await {
                Ok(authored) => Ok(Self::persist_authored(authored, bs)),
                Err(DrawFail::Holdoff) => Ok(Recheck::Holdoff),
                Err(error) => Err(error.to_message()),
            },
            (Some(local), Some(stat)) => {
                if local.sig_matches(&stat) {
                    return Ok(Recheck::InSync(Some(stat.sig())));
                }
                let content = self
                    .disk_content(path, &stat, local.file.executable)
                    .await?;
                if disk_matches_row(&content, &local.file) {
                    return Ok(Recheck::InSync(Some(stat.sig())));
                }
                match self.authored_row_for_disk(path, Some(stat), bs).await {
                    Ok(authored) => Ok(Self::persist_authored(authored, bs)),
                    Err(DrawFail::Holdoff) => Ok(Recheck::Holdoff),
                    Err(error) => Err(error.to_message()),
                }
            }
        }
    }

    fn persist_authored(authored: IndexRow, bs: &mut BatchState) -> Recheck {
        bs.write_row(authored.clone());
        Recheck::Authored(Box::new(authored))
    }

    async fn disk_content(
        &self,
        path: &RelativePath,
        stat: &StatInfo,
        stored_exec: bool,
    ) -> Result<DiskContent, String> {
        if stat.is_dir() {
            return Ok(DiskContent::Directory);
        }
        if stat.is_symlink() {
            let target = std::fs::read_link(self.ctx.abs(path)).map_err(|e| e.to_string())?;
            return Ok(DiskContent::Symlink {
                target: target.to_string_lossy().to_string(),
            });
        }
        if stat.is_regular() {
            let hashed = tokio::task::spawn_blocking({
                let abs = self.ctx.abs(path);
                move || compute_hash_blocking(&abs)
            })
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
            return Ok(DiskContent::Regular {
                hash: hashed.hash,
                executable: stat_executable(stat, stored_exec),
            });
        }
        Err("unsupported file type".to_string())
    }

    async fn author_from_content(
        &mut self,
        path: &RelativePath,
        kind: Kind,
        content: &DiskContent,
        base_version: &Version,
        mtime_ns: i64,
        size: u64,
    ) -> Result<FileInfo, String> {
        let version = self
            .author_version(base_version)
            .await
            .map_err(|e| e.to_message())?;
        let (hash, symlink_target, executable) = match content {
            DiskContent::Regular { hash, executable } => (Some(*hash), None, *executable),
            DiskContent::Directory => (None, None, false),
            DiskContent::Symlink { target } => (None, Some(target.clone()), false),
        };
        Ok(FileInfo {
            path: path.clone(),
            kind,
            size,
            mtime_ns,
            executable,
            hash,
            symlink_target,
            deleted: false,
            version,
            modified_by: self.device,
            seq: 0,
        })
    }

    pub(crate) async fn require_room(&self, base: &Version) -> Result<(), DrawFail> {
        if base.has_room_for(self.store.replica().await) {
            Ok(())
        } else {
            Err(DrawFail::Full)
        }
    }

    pub(crate) async fn author_version(&mut self, base: &Version) -> Result<Version, DrawFail> {
        self.require_room(base).await?;
        let (replica, counter) = match self.cached_draw.take() {
            Some(drawn) => drawn,
            None => match self.draw_author().await {
                Ok(drawn) => drawn,
                Err(super::actor::DrawError::Holdoff) => return Err(DrawFail::Holdoff),
                Err(super::actor::DrawError::Store(e)) => {
                    return Err(DrawFail::Other(e.to_string()));
                }
            },
        };
        base.author(replica, counter).map_err(|_| DrawFail::Full)
    }
}
