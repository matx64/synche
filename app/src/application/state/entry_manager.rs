use super::{app_state::AppState, ignore::IgnoreHandler};
use crate::{
    application::persistence::interface::PersistenceInterface,
    domain::{
        CanonicalPath, EntryInfo, EntryKind, HandshakeData, MAX_TRUSTED_COUNTER, OWN_AXIS_HEADROOM,
        Peer, RelativePath, StagedTransfer, SyncDirectory, VersionCmp, VersionVector,
    },
    utils::fs::{compute_hash, is_ds_store, is_git_path},
};
use std::{
    collections::{HashMap, VecDeque},
    path::Path,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::{
    fs::{self},
    io,
};
use tracing::{trace, warn};
use uuid::Uuid;
use walkdir::WalkDir;

/// Outcome of `EntryManager::commit_staged_transfer`.
///
/// The application-layer commit decides whether the
/// staged bytes earn the rename into `home_path` based on the local
/// view of the entry. `Committed` returns the new local entry so the
/// caller can broadcast metadata; `Dropped` carries a short, GUI-
/// suitable reason for the `EntrySyncFailed` SSE.
#[derive(Debug)]
pub enum CommitOutcome {
    Committed(EntryInfo),
    Dropped(&'static str),
}

enum CommitAction {
    Apply,
    Drop(&'static str),
}

/// A conflict copy surfaced to the GUI by `EntryManager::list_conflicts`.
#[derive(Debug, Clone)]
pub struct ConflictInfo {
    /// Top-level sync directory the conflict belongs to.
    pub dir: RelativePath,
    /// Path of the `_CONFLICT_` copy inside the home directory.
    pub conflict_path: RelativePath,
    /// Path of the original entry the copy diverged from.
    pub original_path: RelativePath,
    /// Absolute on-disk path of the conflict copy (shown in the GUI).
    pub abs_path: String,
}

/// Which side of a conflict the user chose in the GUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveAction {
    /// Keep the file at the original path; delete the conflict copy.
    KeepMine,
    /// Overwrite the original with the conflict copy's contents, then
    /// delete the copy.
    KeepTheirs,
}

/// Owns the lifecycle of synchronized filesystem entries.
///
/// Combines a `PersistenceInterface` (durable metadata store), the
/// shared `AppState` (sync directories, home path, device id), and an
/// `IgnoreHandler` (`.gitignore` rules) to scan the home directory at
/// startup, react to local file events, and reconcile metadata that
/// arrives from peers — including materializing conflict files when
/// `VersionCmp::Conflict` is detected.
pub struct EntryManager<P: PersistenceInterface> {
    db: P,
    state: Arc<AppState>,
    ignore_handler: IgnoreHandler,
}

impl<P: PersistenceInterface> EntryManager<P> {
    pub fn new(db: P, state: Arc<AppState>) -> Arc<Self> {
        Arc::new(Self {
            db,
            ignore_handler: IgnoreHandler::new(state.clone()),
            state,
        })
    }

    /// Scans every configured sync directory, then reconciles the
    /// on-disk view with the persisted entries — creating missing
    /// directories, hashing files, and seeding version vectors for
    /// fresh entries. Called once at startup.
    pub async fn init(&self) -> io::Result<()> {
        let mut filesystem_entries = HashMap::new();

        for dir in self.state.sync_dirs.read().await.values() {
            let path = dir.name.to_canonical(self.state.home_path());

            fs::create_dir_all(&path).await?;

            filesystem_entries.extend(self.build_dir(path).await?);
        }

        self.build_db(filesystem_entries).await
    }

    pub async fn build_dir(
        &self,
        dir_path: CanonicalPath,
    ) -> io::Result<HashMap<RelativePath, EntryInfo>> {
        let mut dir_entries = HashMap::new();

        let mut queue = VecDeque::from([dir_path]);
        while let Some(dir_path) = queue.pop_front() {
            let (entries, child_dirs) = self.walk_dir(dir_path).await?;
            dir_entries.extend(entries);
            queue.extend(child_dirs);
        }

        Ok(dir_entries)
    }

    pub async fn walk_dir(
        &self,
        dir_path: CanonicalPath,
    ) -> io::Result<(HashMap<RelativePath, EntryInfo>, Vec<CanonicalPath>)> {
        let mut dir_entries = HashMap::new();
        let mut dir_child_dirs: Vec<CanonicalPath> = Vec::new();

        let gitignore_path = dir_path.join(".gitignore");
        if gitignore_path.exists() {
            self.insert_gitignore(&gitignore_path).await;
        }

        for entry in WalkDir::new(&dir_path)
            .max_depth(1)
            .into_iter()
            .filter_map(Result::ok)
        {
            let canonical = CanonicalPath::new(entry.path())?;
            let relative = RelativePath::new(&canonical, self.state.home_path())?;

            if is_git_path(&relative) || self.is_ignored(&canonical, &relative).await {
                continue;
            }

            if canonical.is_file() && !is_ds_store(&canonical) {
                dir_entries.insert(
                    relative.clone(),
                    EntryInfo {
                        name: relative,
                        kind: EntryKind::File,
                        hash: Some(compute_hash(&canonical).await?),
                        version: HashMap::from([(self.state.local_id(), 0)]),
                        deleted: false,
                    },
                );
            } else if canonical.is_dir() {
                dir_entries.insert(
                    relative.clone(),
                    EntryInfo {
                        name: relative,
                        kind: EntryKind::Directory,
                        hash: None,
                        version: HashMap::from([(self.state.local_id(), 0)]),
                        deleted: false,
                    },
                );

                if canonical != dir_path {
                    dir_child_dirs.push(canonical);
                }
            }
        }

        Ok((dir_entries, dir_child_dirs))
    }

    async fn build_db(
        &self,
        filesystem_entries: HashMap<RelativePath, EntryInfo>,
    ) -> io::Result<()> {
        let mut db_entries: HashMap<RelativePath, EntryInfo> = self
            .db
            .list_all_entries()
            .await?
            .into_iter()
            .map(|f| (f.name.clone(), f))
            .collect();

        let sync_dirs = { self.state.sync_dirs.read().await.clone() };

        for (name, entry) in &mut db_entries {
            if !sync_dirs.contains_key(&entry.get_sync_dir()) {
                self.db.delete_entry(name).await?;
                continue;
            }

            match filesystem_entries.get(name) {
                Some(fs_entry)
                    if entry.is_removed()
                        || fs_entry.kind != entry.kind
                        || fs_entry.hash != entry.hash =>
                {
                    if let Err(err) = bump_local_counter(&mut entry.version, self.state.local_id())
                    {
                        if is_counter_exhausted(&err) {
                            warn!(entry = %name, "version counter exhausted; skipping reconciliation");
                            continue;
                        }
                        return Err(err);
                    }

                    self.db
                        .insert_or_replace_entry(&EntryInfo {
                            name: name.clone(),
                            version: entry.version.clone(),
                            kind: fs_entry.kind.clone(),
                            hash: fs_entry.hash.clone(),
                            deleted: false,
                        })
                        .await?;
                }

                None if entry.is_removed() => {
                    // Tombstones intentionally have no on-disk file; keep
                    // the row so the deletion stays durable across restart
                    // and continues to propagate to peers.
                }

                None => {
                    self.db.delete_entry(name).await?;
                }

                _ => {}
            }
        }

        for (name, fs_entry) in filesystem_entries {
            if !db_entries.contains_key(&name) {
                self.db.insert_or_replace_entry(&fs_entry).await?;
            }
        }
        Ok(())
    }

    pub async fn add_sync_dir(&self, name: RelativePath) -> io::Result<()> {
        let path = name.to_canonical(self.state.home_path());
        fs::create_dir_all(&path).await?;

        let dir_entries = self.build_dir(path.clone()).await?;

        for (_, info) in dir_entries {
            self.insert_entry(info).await?;
        }

        self.state
            .sync_dirs
            .write()
            .await
            .insert(name.clone(), SyncDirectory { name });
        Ok(())
    }

    pub async fn remove_sync_dir(&self, name: &RelativePath) -> io::Result<bool> {
        if self.state.sync_dirs.write().await.remove(name).is_some() {
            self.purge_entries_under_dir(name).await?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub async fn list_dirs(&self) -> HashMap<RelativePath, SyncDirectory> {
        self.state.sync_dirs.read().await.clone()
    }

    pub async fn is_ignored(&self, path: &CanonicalPath, relative: &RelativePath) -> bool {
        self.ignore_handler.is_ignored(path, relative).await
    }

    pub async fn insert_entry(&self, mut entry: EntryInfo) -> io::Result<EntryInfo> {
        entry.version.entry(self.state.local_id()).or_insert(0);
        trace!(entry = %entry.name, "inserting entry");
        self.db.insert_or_replace_entry(&entry).await?;
        Ok(entry)
    }

    pub async fn insert_peer_entry(
        &self,
        peer_id: Uuid,
        mut entry: EntryInfo,
    ) -> io::Result<Option<EntryInfo>> {
        if entry.has_poisoned_counter() {
            warn!(
                entry = %entry.name,
                peer = %peer_id,
                "rejecting poisoned peer version counter"
            );
            return Ok(None);
        }

        let mut version = self
            .get_entry(&entry.name)
            .await?
            .map(|stored| stored.version)
            .unwrap_or_default();
        Self::merge_peer_versions(&mut version, &entry.version);
        version.entry(self.state.local_id()).or_insert(0);
        entry.version = version;
        trace!(entry = %entry.name, peer = %peer_id, "inserting peer entry");
        self.db.insert_or_replace_entry(&entry).await?;
        Ok(Some(entry))
    }

    pub async fn insert_peer_tombstone(
        &self,
        peer_id: Uuid,
        entry: EntryInfo,
    ) -> io::Result<Option<EntryInfo>> {
        if !entry.is_removed() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "peer tombstone entry is not marked removed",
            ));
        }

        self.insert_peer_entry(peer_id, entry).await
    }

    /// Returns `None` when the update was skipped because the local
    /// counter is exhausted — the row kept its old content, so the
    /// caller must not broadcast it.
    pub async fn entry_created(
        &self,
        name: &RelativePath,
        kind: EntryKind,
        hash: Option<String>,
    ) -> io::Result<Option<EntryInfo>> {
        if let Some(mut entry) = self.get_entry(name).await? {
            if entry.kind != kind || entry.hash != hash || entry.is_removed() {
                if let Err(err) = bump_local_counter(&mut entry.version, self.state.local_id()) {
                    if is_counter_exhausted(&err) {
                        warn!(entry = %name, "version counter exhausted; skipping update");
                        return Ok(None);
                    }
                    return Err(err);
                }
                entry.kind = kind;
                entry.hash = hash;
                entry.deleted = false;
                self.db.insert_or_replace_entry(&entry).await?;
            }

            return Ok(Some(entry));
        }

        let entry = self
            .insert_entry(EntryInfo {
                name: name.to_owned(),
                kind,
                hash,
                version: HashMap::from([(self.state.local_id(), 0)]),
                deleted: false,
            })
            .await?;
        Ok(Some(entry))
    }

    pub async fn entry_modified(
        &self,
        mut entry: EntryInfo,
        hash: Option<String>,
    ) -> io::Result<Option<EntryInfo>> {
        if let Err(err) = bump_local_counter(&mut entry.version, self.state.local_id()) {
            if is_counter_exhausted(&err) {
                warn!(entry = %entry.name, "version counter exhausted; skipping update");
                return Ok(None);
            }
            return Err(err);
        }

        entry.hash = hash;
        entry.deleted = false;

        self.db.insert_or_replace_entry(&entry).await?;
        Ok(Some(entry))
    }

    pub async fn get_entry(&self, name: &str) -> io::Result<Option<EntryInfo>> {
        let entry = self.db.get_entry(name).await?;
        Ok(entry)
    }

    /// Given a peer's full entry map (typically delivered in a
    /// handshake), returns the subset that we should request from
    /// them — entries we don't have, or entries where the peer's
    /// version dominates ours after conflict resolution.
    pub async fn get_entries_to_request(
        &self,
        peer: &Peer,
        peer_entries: HashMap<RelativePath, EntryInfo>,
    ) -> io::Result<Vec<EntryInfo>> {
        let mut to_request = Vec::new();

        let dirs = { self.state.sync_dirs.read().await.clone() };

        for (name, peer_entry) in peer_entries {
            if is_git_path(&name) {
                continue;
            }

            if !dirs.contains_key(&peer_entry.get_sync_dir()) {
                continue;
            }

            let Some(peer_entry) = Self::sanitize_peer_entry(peer.id, &peer_entry) else {
                continue;
            };

            match self.decide_handshake_entry(&name, peer_entry, peer).await {
                Ok(Some(peer_entry)) => to_request.push(peer_entry),
                Ok(None) => {}
                Err(err) => {
                    warn!(
                        entry = %name,
                        peer = %peer.id,
                        "skipping handshake entry after error: {err}"
                    );
                }
            }
        }

        Ok(to_request)
    }

    /// Decides whether a handshake-advertised entry is routed to the
    /// receiver's apply/request paths. Reset claims are routed WITHOUT
    /// comparing or writing here: the receiver's locked apply path
    /// (`apply_peer_tombstone`) re-compares under the per-entry inflight
    /// lock, raises our axis above the claim, and broadcasts the revived
    /// row. Deciding here would either write unlocked or silently drop
    /// the revival.
    async fn decide_handshake_entry(
        &self,
        name: &RelativePath,
        peer_entry: EntryInfo,
        peer: &Peer,
    ) -> io::Result<Option<EntryInfo>> {
        let Some(local_entry) = self.get_entry(name).await? else {
            return Ok(Some(peer_entry));
        };

        let reset_dir_win = !local_entry.is_removed()
            && local_entry.kind == EntryKind::Directory
            && !peer_entry.is_removed()
            && peer_entry.is_file();
        let reset_tombstone = peer_entry.is_removed() && !local_entry.is_removed();
        if reset_tombstone || reset_dir_win {
            return Ok(Some(peer_entry));
        }

        let mut local_entry = local_entry;
        let cmp = self
            .compare_and_resolve_conflict(&mut local_entry, &peer_entry, peer.id)
            .await?;

        if matches!(cmp, VersionCmp::KeepOther) {
            return Ok(Some(peer_entry));
        }
        Ok(None)
    }

    /// Compares the local and peer copies of an entry and, if the
    /// result is `Conflict`, defers to `handle_conflict` to decide a
    /// winner (and possibly write a conflict file). When the local
    /// side wins or both sides agree without a conflict, also merges
    /// the peer's version counters into the local entry so future
    /// comparisons converge.
    ///
    /// Never merge the peer's axis when the raw compare
    /// was `Conflict` and the tiebreak resolved to `KeepSelf`. The peer
    /// announced a counter under an axis whose content we never
    /// integrated — absorbing it would make our vector dominate the
    /// peer's on the next exchange, and the peer would then silently
    /// overwrite its own edit (no conflict file on either side).
    /// Leaving our vector untouched lets the peer re-detect the
    /// conflict from its side and preserve its edit via the existing
    /// `KeepOther` conflict-file path.
    #[tracing::instrument(skip_all, fields(entry = %local_entry.name, peer = %peer_id))]
    pub async fn compare_and_resolve_conflict(
        &self,
        local_entry: &mut EntryInfo,
        peer_entry: &EntryInfo,
        peer_id: Uuid,
    ) -> io::Result<VersionCmp> {
        if self.detects_reset_local_axis(local_entry, peer_entry) {
            // A reset claim that would destroy live content we can keep
            // (a peer tombstone over our live entry, or a peer file over
            // our live directory) cannot be honored: yielding would wipe
            // content with no copy to recover from. Raise our axis above
            // the claim instead so the local entry wins and every peer
            // sees us as dominant. Callers run this raise under the
            // per-entry inflight lock.
            let local_wins = (peer_entry.is_removed() && !local_entry.is_removed())
                || (!peer_entry.is_removed()
                    && peer_entry.is_file()
                    && !local_entry.is_removed()
                    && local_entry.kind == EntryKind::Directory);
            if local_wins {
                let local_id = self.state.local_id();
                let claimed = peer_entry.version.get(&local_id).copied().unwrap_or(0);
                if claimed + 1 >= MAX_TRUSTED_COUNTER - OWN_AXIS_HEADROOM {
                    warn!(
                        entry = %local_entry.name,
                        "reset claim too close to the cap; rejecting the peer entry"
                    );
                    return Ok(VersionCmp::KeepSelf);
                }
                warn!(
                    entry = %local_entry.name,
                    "peer reset claim would destroy live content; keeping our live entry"
                );
                local_entry.version.insert(local_id, claimed + 1);
                self.db.insert_or_replace_entry(local_entry).await?;
                return Ok(VersionCmp::KeepSelf);
            }

            warn!(
                entry = %local_entry.name,
                "peer claims a higher counter on our own axis; deferring to the peer's content"
            );
            return Ok(VersionCmp::KeepOther);
        }

        let raw = local_entry.compare(peer_entry);
        let cmp = match raw {
            VersionCmp::Conflict => {
                self.handle_conflict(local_entry, peer_entry, peer_id, false, false)
                    .await?
            }
            other => other,
        };

        let should_merge = matches!(raw, VersionCmp::Equal)
            || (matches!(cmp, VersionCmp::KeepSelf) && !matches!(raw, VersionCmp::Conflict));
        if should_merge {
            self.merge_versions_and_insert(local_entry, peer_entry, peer_id)
                .await?;
        }

        Ok(cmp)
    }

    /// Detects a peer claiming a strictly higher counter on our own
    /// axis while the content differs — a device that lost its counter
    /// state. The raw compare cannot be trusted then: it can resolve to
    /// a silent overwrite of the peer's newest content. Callers split
    /// by what the claim would destroy: a live peer claim makes the
    /// local side yield with a conflict copy, a peer tombstone makes
    /// the live local entry win by raising its own axis above the
    /// claim.
    fn detects_reset_local_axis(&self, local_entry: &EntryInfo, peer_entry: &EntryInfo) -> bool {
        if local_entry.kind == peer_entry.kind
            && local_entry.hash == peer_entry.hash
            && local_entry.deleted == peer_entry.deleted
        {
            return false;
        }

        let local_id = self.state.local_id();
        let Some(&claimed) = peer_entry.version.get(&local_id) else {
            return false;
        };
        claimed > local_entry.version.get(&local_id).copied().unwrap_or(0)
    }

    #[tracing::instrument(skip_all, fields(entry = %local_entry.name, peer = %peer_id))]
    pub async fn handle_conflict(
        &self,
        local_entry: &mut EntryInfo,
        peer_entry: &EntryInfo,
        peer_id: Uuid,
        materialize_copy: bool,
        forced_keep_other: bool,
    ) -> io::Result<VersionCmp> {
        warn!("version conflict");

        match (local_entry.is_removed(), peer_entry.is_removed()) {
            (true, false) => {
                return Ok(VersionCmp::KeepOther);
            }

            (false, true) => {
                return Ok(VersionCmp::KeepSelf);
            }

            (true, true) => {
                return Ok(VersionCmp::Equal);
            }

            (false, false) => {}
        }

        if !forced_keep_other && self.state.local_id() < peer_id {
            return Ok(VersionCmp::KeepSelf);
        }

        let path = local_entry.name.to_canonical(self.state.home_path());

        if !path.exists() || path.is_dir() {
            return Ok(VersionCmp::KeepOther);
        }

        // Exactly one `_CONFLICT_` copy is materialized per committed
        // conflict — only the commit path passes `materialize_copy = true`;
        // the metadata/handshake comparison passes `false` and writes
        // nothing.
        if materialize_copy {
            Self::copy_aside_as_conflict_copy(&path, self.state.local_id()).await?;
        }

        Ok(VersionCmp::KeepOther)
    }

    /// Builds the candidate path for a `_CONFLICT_` sibling of `path`.
    fn conflict_copy_target(path: &CanonicalPath, device: Uuid, rand: &str) -> std::path::PathBuf {
        let stem = path.file_stem().unwrap_or_default().to_string_lossy();
        let ext = path.extension().unwrap_or_default().to_string_lossy();
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let file_name = RelativePath::conflict_file_name(&stem, &ext, now_ms, device, rand);
        path.with_file_name(file_name)
    }

    /// Copies `path`'s bytes into a fresh `_CONFLICT_` sibling next to
    /// it. Millisecond resolution plus a fresh random
    /// component per attempt makes filename collisions practically
    /// impossible even for two conflicts in the same second from the
    /// same peer, and `create_new` guarantees we never truncate an
    /// existing conflict copy — the conflict-recovery path must not
    /// itself lose data. A failed copy removes its partial destination.
    async fn copy_aside_as_conflict_copy(
        path: &CanonicalPath,
        device: Uuid,
    ) -> io::Result<CanonicalPath> {
        loop {
            let rand = &Uuid::new_v4().simple().to_string()[..8];
            let new_path = Self::conflict_copy_target(path, device, rand);

            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&new_path)
                .await
            {
                Ok(mut dest) => {
                    let written = async {
                        let mut src = fs::File::open(path).await?;
                        io::copy(&mut src, &mut dest).await?;
                        dest.sync_all().await
                    }
                    .await;
                    if let Err(err) = written {
                        drop(dest);
                        let _ = fs::remove_file(&new_path).await;
                        return Err(err);
                    }
                    return CanonicalPath::new(new_path);
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
    }

    /// Hard-links `path`'s inode to a fresh `_CONFLICT_` sibling next to
    /// it, retrying on `AlreadyExists`. Concurrent writers land on the
    /// same inode, so nothing can be lost. Returns
    /// `io::ErrorKind::Unsupported` on filesystems without hard links so
    /// the caller can fall back to a byte copy.
    async fn hard_link_aside_as_conflict_copy(
        path: &CanonicalPath,
        device: Uuid,
    ) -> io::Result<CanonicalPath> {
        loop {
            let rand = &Uuid::new_v4().simple().to_string()[..8];
            let new_path = Self::conflict_copy_target(path, device, rand);

            match fs::hard_link(path, &new_path).await {
                Ok(()) => return CanonicalPath::new(new_path),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
    }

    /// Creates an inbound peer directory on disk. A file already sitting
    /// at the path (a kind mismatch against the peer's directory) is
    /// moved aside as a single conflict copy first, so the directory
    /// create never clobbers user content. Returns the copy's entry for
    /// broadcast, `None` when no file was displaced or the copy's row
    /// was skipped as counter-exhausted.
    pub async fn create_received_dir_entry(
        &self,
        dir: &EntryInfo,
    ) -> io::Result<Option<EntryInfo>> {
        let path = dir.name.to_canonical(self.state.home_path());

        let copy = match tokio::fs::symlink_metadata(&path).await {
            Ok(meta) if !meta.is_dir() => {
                let copy_path = match Self::hard_link_aside_as_conflict_copy(
                    &path,
                    self.state.local_id(),
                )
                .await
                {
                    Ok(copy_path) => copy_path,
                    Err(err) if err.kind() == io::ErrorKind::Unsupported => {
                        Self::copy_aside_as_conflict_copy(&path, self.state.local_id()).await?
                    }
                    Err(err) => return Err(err),
                };
                fs::remove_file(&path).await?;
                let copy_rel = RelativePath::new(&copy_path, self.state.home_path())?;
                let hash = Some(compute_hash(&copy_path).await?);
                self.entry_created(&copy_rel, EntryKind::File, hash).await?
            }
            _ => None,
        };

        fs::create_dir_all(&path).await?;
        Ok(copy)
    }

    /// Reconciles a single inbound metadata message: drops it if the
    /// path is excluded, requests/keeps based on
    /// `compare_and_resolve_conflict` if the entry exists locally, or
    /// declares the remote version the winner if we've never seen it.
    pub async fn handle_metadata(
        &self,
        peer_id: Uuid,
        peer_entry: &EntryInfo,
    ) -> io::Result<VersionCmp> {
        if is_git_path(&peer_entry.name) {
            return Ok(VersionCmp::KeepSelf);
        }

        let Some(peer_entry) = Self::sanitize_peer_entry(peer_id, peer_entry) else {
            return Ok(VersionCmp::KeepSelf);
        };

        match self.get_entry(&peer_entry.name).await? {
            Some(mut local_entry) => {
                self.compare_and_resolve_conflict(&mut local_entry, &peer_entry, peer_id)
                    .await
            }
            None => Ok(VersionCmp::KeepOther),
        }
    }

    fn sanitize_peer_entry(peer_id: Uuid, entry: &EntryInfo) -> Option<EntryInfo> {
        if entry.has_poisoned_counter() {
            warn!(
                entry = %entry.name,
                peer = %peer_id,
                "rejecting poisoned peer version counter"
            );
            return None;
        }

        Some(entry.clone())
    }

    fn merge_peer_versions(local: &mut VersionVector, peer: &VersionVector) {
        for (axis, counter) in peer {
            let slot = local.entry(*axis).or_insert(0);
            *slot = (*slot).max(*counter);
        }
    }

    pub async fn merge_versions_and_insert(
        &self,
        local_entry: &mut EntryInfo,
        peer_entry: &EntryInfo,
        peer_id: Uuid,
    ) -> io::Result<()> {
        if peer_entry.has_poisoned_counter() {
            warn!(
                entry = %local_entry.name,
                peer = %peer_id,
                "rejecting poisoned peer version counter"
            );
            return Ok(());
        }

        Self::merge_peer_versions(&mut local_entry.version, &peer_entry.version);

        trace!(entry = %local_entry.name, peer = %peer_id, "merging versions");
        self.db.insert_or_replace_entry(local_entry).await?;
        Ok(())
    }

    /// Commit a staged Transfer into `home_path` after re-validating
    /// against the current local view.
    ///
    /// The TCP adapter writes the verified payload to a
    /// staging directory; this method is the application-layer commit
    /// gate. It runs `EntryInfo::compare` and:
    ///
    /// - on `Equal | KeepOther` or `Conflict → KeepOther`: renames the
    ///   staged file into the user's tree, then persists the merged
    ///   metadata (peer vector merged pointwise-max onto the existing
    ///   local vector). This avoids the DB-new/disk-old crash window.
    ///   For the `Conflict → KeepOther` case, also copies the local file
    ///   aside as a `_CONFLICT_` artefact first. If the staging file
    ///   lives on a different filesystem, the fallback copies to a
    ///   temporary sibling in the target directory before the final
    ///   rename so the user file is not modified by a partial copy.
    /// - on `KeepSelf` (including `Conflict → KeepSelf`): drops the
    ///   staged bytes, leaves both DB and disk untouched. This is the
    ///   no-merge-on-conflict-keep-self path.
    ///
    /// The caller MUST hold the per-entry inflight lock around this
    /// call so two concurrent commits for the same path cannot
    /// interleave.
    #[tracing::instrument(skip_all, fields(entry = %peer_entry.name, peer = %peer_id))]
    pub async fn commit_staged_transfer(
        &self,
        peer_id: Uuid,
        peer_entry: EntryInfo,
        mut staging: StagedTransfer,
    ) -> io::Result<CommitOutcome> {
        let Some(sanitized) = Self::sanitize_peer_entry(peer_id, &peer_entry) else {
            return Ok(CommitOutcome::Dropped("peer entry rejected by sanitizer"));
        };

        if !sanitized.is_live_file() {
            return Ok(CommitOutcome::Dropped("invalid transfer entry"));
        }

        if self.has_removed_ancestor_dir(&sanitized.name).await? {
            return Ok(CommitOutcome::Dropped("ancestor directory tombstoned"));
        }

        if sanitized.name.to_canonical(self.state.home_path()).is_dir() {
            warn!(
                entry = %sanitized.name,
                "dropping transfer onto an existing directory"
            );
            return Ok(CommitOutcome::Dropped("target path is a directory"));
        }

        // Determine the local view. Equal/KeepOther → commit; KeepSelf
        // → drop. Conflict tiebreaks live in `handle_conflict`.
        let local_entry = self.get_entry(&sanitized.name).await?;
        let reset_conflict = local_entry
            .as_ref()
            .is_some_and(|local| self.detects_reset_local_axis(local, &sanitized));

        let action = match &local_entry {
            None => CommitAction::Apply,
            Some(local) => {
                if reset_conflict {
                    warn!(
                        entry = %local.name,
                        peer = %peer_id,
                        "reset conflict on commit; keeping the local content as a conflict copy"
                    );
                    let mut local_clone = local.clone();
                    match self
                        .handle_conflict(&mut local_clone, &sanitized, peer_id, true, true)
                        .await?
                    {
                        VersionCmp::KeepOther => CommitAction::Apply,
                        _ => CommitAction::Drop("reset conflict unresolved"),
                    }
                } else {
                    match local.compare(&sanitized) {
                        VersionCmp::Equal | VersionCmp::KeepOther => CommitAction::Apply,
                        VersionCmp::KeepSelf => CommitAction::Drop("local newer than peer"),
                        VersionCmp::Conflict => {
                            let mut local_clone = local.clone();
                            match self
                                .handle_conflict(&mut local_clone, &sanitized, peer_id, true, false)
                                .await?
                            {
                                VersionCmp::KeepOther => CommitAction::Apply,
                                VersionCmp::KeepSelf | VersionCmp::Equal => {
                                    CommitAction::Drop("local wins conflict tiebreak")
                                }
                                VersionCmp::Conflict => CommitAction::Drop("conflict unresolved"),
                            }
                        }
                    }
                }
            }
        };

        match action {
            CommitAction::Drop(reason) => Ok(CommitOutcome::Dropped(reason)),
            CommitAction::Apply => {
                let mut version = local_entry
                    .as_ref()
                    .map(|e| e.version.clone())
                    .unwrap_or_default();
                Self::merge_peer_versions(&mut version, &sanitized.version);
                version.entry(self.state.local_id()).or_insert(0);

                let mut final_entry = sanitized;
                final_entry.version = version;

                trace!(entry = %final_entry.name, peer = %peer_id, "committing staged transfer");

                let target = final_entry.name.to_canonical(self.state.home_path());

                // Mark the path as remote-write-in-progress
                // before the move and clear it only after the metadata is
                // persisted, so a watcher event in the move→persist window
                // does not see the stale DB hash and broadcast a spurious
                // local-edit Metadata. `clear` is async, so capture the
                // result and clear unconditionally rather than relying on a
                // `Drop` impl.
                self.state.mark_remote_write(&final_entry.name).await;
                let result = async {
                    if let Some(parent) = target.parent() {
                        fs::create_dir_all(parent).await?;
                    }

                    let staging_path = staging
                        .take_path()
                        .ok_or_else(|| io::Error::other("staged transfer has no file"))?;

                    Self::move_staging_to_target(&staging_path, &target).await?;
                    // staging's Drop will rmdir the now-empty staging root.

                    self.db.insert_or_replace_entry(&final_entry).await?;
                    Ok::<(), io::Error>(())
                }
                .await;
                self.state.clear_remote_write(&final_entry.name).await;

                result?;
                Ok(CommitOutcome::Committed(final_entry))
            }
        }
    }

    async fn move_staging_to_target(staging_path: &Path, target: &Path) -> io::Result<()> {
        match fs::rename(staging_path, target).await {
            Ok(_) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {
                Self::copy_staging_to_target_via_temp(staging_path, target).await
            }
            Err(e) => Err(e),
        }
    }

    async fn copy_staging_to_target_via_temp(staging_path: &Path, target: &Path) -> io::Result<()> {
        let parent = target
            .parent()
            .ok_or_else(|| io::Error::other("transfer target has no parent directory"))?;
        let temp_target = parent.join(format!(".synche-transfer-{}.tmp", Uuid::new_v4()));

        let result = async {
            fs::copy(staging_path, &temp_target).await?;
            fs::rename(&temp_target, target).await?;
            Ok(())
        }
        .await;

        if result.is_err() {
            let _ = fs::remove_file(&temp_target).await;
        }

        result
    }

    pub async fn remove_entry(&self, name: &str) -> io::Result<Option<EntryInfo>> {
        if let Some(entry) = self.get_entry(name).await? {
            // A delayed watcher remove event for a peer-applied tombstone
            // must not turn that tombstone into a fresh local delete.
            if entry.is_removed() {
                return Ok(None);
            }

            let Some(updated) = self.delete_and_update_entry(entry).await? else {
                return Ok(None);
            };
            Ok(Some(updated))
        } else {
            Ok(None)
        }
    }

    pub async fn remove_dir(&self, removed: &str) -> io::Result<Vec<EntryInfo>> {
        let mut removed_entries = Vec::new();

        let entries = self.db.list_all_entries().await?;
        let removed_path: RelativePath = removed.into();
        for entry in entries {
            if entry.name.starts_with_dir(&removed_path)
                && let Some(updated) = self.delete_and_update_entry(entry).await?
            {
                removed_entries.push(updated);
            }
        }

        Ok(removed_entries)
    }

    /// Durably tombstones every descendant row of a directory a peer
    /// removed.
    ///
    /// The remote `remove_dir_all` already wiped the subtree on disk, but
    /// only the named directory row was tombstoned; without tombstoning the
    /// descendant rows a handshake in the window before the peer's per-child
    /// tombstones arrive could re-advertise a still-live child and resurrect
    /// it. Descendants the peer did not send have no peer
    /// vector to preserve, so — like the local `remove_dir` path — we author
    /// a local tombstone (bump local axis + set the `deleted` flag) via
    /// `delete_and_update_entry`. `starts_with_dir` is inclusive of the dir
    /// path itself, so the name guard excludes the already-tombstoned
    /// directory row.
    pub async fn tombstone_dir_descendants(
        &self,
        dir: &RelativePath,
    ) -> io::Result<Vec<EntryInfo>> {
        let mut tombstoned = Vec::new();
        for entry in self.db.list_all_entries().await? {
            if &entry.name != dir && entry.name.starts_with_dir(dir) && !entry.is_removed() {
                let name = entry.name.clone();
                match self.delete_and_update_entry(entry).await? {
                    Some(tombstone) => tombstoned.push(tombstone),
                    None => {
                        self.db.delete_entry(&name).await?;
                    }
                }
            }
        }
        Ok(tombstoned)
    }

    pub async fn has_removed_ancestor_dir(&self, name: &RelativePath) -> io::Result<bool> {
        let components = name.split('/').collect::<Vec<_>>();
        for i in 1..components.len() {
            let ancestor: RelativePath = components[..i].join("/").into();
            if let Some(entry) = self.get_entry(&ancestor).await?
                && !entry.is_file()
                && entry.is_removed()
            {
                return Ok(true);
            }
        }

        Ok(false)
    }

    /// Removes metadata for entries under a sync directory without creating
    /// tombstones.
    ///
    /// This is used when the local user unshares a sync directory. Unsharing
    /// means "stop tracking this directory here"; it must not advertise
    /// deletions to peers. Real filesystem removals still go through
    /// `remove_entry` / `remove_dir`, which persist durable tombstones.
    async fn purge_entries_under_dir(&self, removed: &RelativePath) -> io::Result<()> {
        for entry in self.db.list_all_entries().await? {
            if entry.name.starts_with_dir(removed) {
                self.db.delete_entry(&entry.name).await?;
            }
        }

        Ok(())
    }

    /// Marks an entry as deleted and persists the tombstone.
    ///
    /// The row is kept in the DB with the `deleted` flag set and a bumped
    /// local counter so the deletion is durable across restarts and propagates
    /// to peers via the handshake entry list. A plain `delete_entry`
    /// would lose the tombstone the moment we crash or a late-joining
    /// peer connects, letting the file silently resurrect from any peer
    /// that still has the live copy.
    /// Returns `None` when the delete was skipped because the local
    /// counter is exhausted — the row stayed live on disk and in the
    /// store, so the caller must not broadcast a tombstone.
    pub async fn delete_and_update_entry(
        &self,
        mut entry: EntryInfo,
    ) -> io::Result<Option<EntryInfo>> {
        if let Err(err) = bump_local_counter(&mut entry.version, self.state.local_id()) {
            if is_counter_exhausted(&err) {
                warn!(entry = %entry.name, "version counter exhausted; skipping delete");
                return Ok(None);
            }
            return Err(err);
        }
        entry.mark_removed();

        self.db.insert_or_replace_entry(&entry).await?;
        Ok(Some(entry))
    }

    /// Lists the live conflict copies currently tracked, for the GUI's
    /// Conflicts section. Only live (non-tombstone) file entries whose
    /// name is a recognized `_CONFLICT_` copy inside a configured sync
    /// directory are returned; the HTTP layer groups them by `dir`.
    pub async fn list_conflicts(&self) -> io::Result<Vec<ConflictInfo>> {
        let mut conflicts = Vec::new();
        for entry in self.db.list_all_entries().await? {
            if entry.is_removed() || !entry.is_file() || !entry.name.is_conflict_file() {
                continue;
            }
            let Some(original_path) = entry.name.conflict_origin() else {
                continue;
            };
            if !self.state.contains_sync_dir(&entry.name.sync_dir()).await {
                continue;
            }
            let abs_path = entry
                .name
                .to_canonical(self.state.home_path())
                .display()
                .to_string();
            conflicts.push(ConflictInfo {
                dir: entry.name.sync_dir(),
                conflict_path: entry.name.clone(),
                original_path,
                abs_path,
            });
        }
        Ok(conflicts)
    }

    /// Resolves a conflict copy on behalf of the GUI and returns the
    /// entries that must be broadcast to peers (the conflict tombstone,
    /// plus the updated original for `KeepTheirs`).
    ///
    /// Mirrors the receiver's remote-write discipline: a shared
    /// path-mutation gate plus the per-entry inflight lock serialize the
    /// disk + metadata changes against inbound Transfers/tombstones for
    /// the same paths, and `mark_remote_write` keeps the watcher from
    /// re-broadcasting our own writes as local edits.
    pub async fn resolve_conflict(
        &self,
        conflict: &RelativePath,
        action: ResolveAction,
    ) -> io::Result<Vec<EntryInfo>> {
        if !conflict.is_conflict_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a conflict file",
            ));
        }
        if !self.state.contains_sync_dir(&conflict.sync_dir()).await {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "conflict is not under a configured sync directory",
            ));
        }
        let conflict_entry = match self.get_entry(conflict).await? {
            Some(entry) if !entry.is_removed() => entry,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "conflict already resolved",
                ));
            }
        };

        let _path_gate = self.state.acquire_path_mutation_shared().await;

        let result = match action {
            ResolveAction::KeepMine => self.resolve_keep_mine(conflict, conflict_entry).await,
            ResolveAction::KeepTheirs => self.resolve_keep_theirs(conflict, conflict_entry).await,
        };

        if result.is_ok() {
            self.state.broadcast_conflict_resolved(conflict);
        }
        result
    }

    /// Fails with the counter-exhausted error when bumping the entry's
    /// local axis would cross the cap, so callers back out before
    /// touching disk.
    fn ensure_bumpable(&self, entry: &EntryInfo) -> io::Result<()> {
        let current = entry
            .version
            .get(&self.state.local_id())
            .copied()
            .unwrap_or(0);
        if current + 1 >= MAX_TRUSTED_COUNTER - OWN_AXIS_HEADROOM {
            return Err(io::Error::other(CounterExhausted));
        }
        Ok(())
    }

    async fn resolve_keep_mine(
        &self,
        conflict: &RelativePath,
        conflict_entry: EntryInfo,
    ) -> io::Result<Vec<EntryInfo>> {
        self.ensure_bumpable(&conflict_entry)?;

        let lock = self.state.acquire_inflight_lock(conflict).await;
        let guard = lock.lock().await;
        self.state.mark_remote_write(conflict).await;

        // Capture the result and clear/release unconditionally below —
        // `clear_remote_write` is async so it cannot run from a `Drop`.
        let abs = conflict.to_canonical(self.state.home_path());
        let result = match Self::remove_file_if_exists(&abs).await {
            Ok(()) => match self.delete_and_update_entry(conflict_entry).await {
                Ok(Some(tombstone)) => Ok(vec![tombstone]),
                Ok(None) => Err(io::Error::other(CounterExhausted)),
                Err(err) => Err(err),
            },
            Err(err) => Err(err),
        };

        self.state.clear_remote_write(conflict).await;
        drop(guard);
        drop(lock);
        self.state.release_inflight_lock(conflict).await;
        result
    }

    async fn resolve_keep_theirs(
        &self,
        conflict: &RelativePath,
        conflict_entry: EntryInfo,
    ) -> io::Result<Vec<EntryInfo>> {
        let original = conflict.conflict_origin().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot derive original path from conflict copy",
            )
        })?;

        // Acquire both per-entry locks in a fixed order (conflict first,
        // then original) so concurrent resolutions cannot deadlock.
        let conflict_lock = self.state.acquire_inflight_lock(conflict).await;
        let original_lock = self.state.acquire_inflight_lock(&original).await;
        let conflict_guard = conflict_lock.lock().await;
        let original_guard = original_lock.lock().await;

        self.state.mark_remote_write(conflict).await;
        self.state.mark_remote_write(&original).await;

        let result = self
            .keep_theirs_inner(conflict, &original, conflict_entry)
            .await;

        self.state.clear_remote_write(&original).await;
        self.state.clear_remote_write(conflict).await;
        drop(original_guard);
        drop(conflict_guard);
        drop(original_lock);
        drop(conflict_lock);
        self.state.release_inflight_lock(&original).await;
        self.state.release_inflight_lock(conflict).await;
        result
    }

    /// The disk + metadata work of a `KeepTheirs` resolution, factored out
    /// so the caller can clear remote-write marks and release locks
    /// unconditionally around it.
    async fn keep_theirs_inner(
        &self,
        conflict: &RelativePath,
        original: &RelativePath,
        conflict_entry: EntryInfo,
    ) -> io::Result<Vec<EntryInfo>> {
        let conflict_abs = conflict.to_canonical(self.state.home_path());
        let original_abs = original.to_canonical(self.state.home_path());

        self.ensure_bumpable(&conflict_entry)?;
        if let Some(stored_original) = self.get_entry(original).await? {
            self.ensure_bumpable(&stored_original)?;
        }

        // Overwrite the original with the copy's bytes via a temp sibling
        // so a failure never leaves a partially-written user file.
        Self::overwrite_file_atomic(&conflict_abs, &original_abs).await?;

        // `entry_created` covers new / revived / modified originals and
        // no-ops when the content already matched.
        let hash = Some(compute_hash(&original_abs).await?);
        let Some(updated) = self.entry_created(original, EntryKind::File, hash).await? else {
            return Err(io::Error::other(CounterExhausted));
        };

        Self::remove_file_if_exists(&conflict_abs).await?;
        let Some(tombstone) = self.delete_and_update_entry(conflict_entry).await? else {
            return Err(io::Error::other(CounterExhausted));
        };

        Ok(vec![updated, tombstone])
    }

    async fn remove_file_if_exists(path: &Path) -> io::Result<()> {
        match fs::remove_file(path).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    async fn overwrite_file_atomic(src: &Path, dst: &Path) -> io::Result<()> {
        let parent = dst
            .parent()
            .ok_or_else(|| io::Error::other("original entry has no parent directory"))?;
        fs::create_dir_all(parent).await?;
        let temp = parent.join(format!(".synche-resolve-{}.tmp", Uuid::new_v4()));

        let result = async {
            fs::copy(src, &temp).await?;
            fs::rename(&temp, dst).await?;
            Ok(())
        }
        .await;

        if result.is_err() {
            let _ = fs::remove_file(&temp).await;
        }
        result
    }

    /// Drops tombstone rows older than `retention` so the entry map — and
    /// every handshake payload — does not grow without bound over the life
    /// of an install. The tradeoff is a fixed retention
    /// window: a peer offline longer than `retention` could resurrect a
    /// deleted file. Returns the number of tombstones removed.
    pub async fn gc_tombstones(&self, retention: std::time::Duration) -> io::Result<u64> {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        let cutoff = now_ms.saturating_sub(retention.as_millis() as i64);

        let removed = self.db.gc_tombstones(cutoff).await?;
        if removed > 0 {
            tracing::info!(removed, "garbage-collected expired tombstones");
        }
        Ok(removed)
    }

    pub async fn get_handshake_data(&self) -> io::Result<HandshakeData> {
        let sync_dirs = self
            .state
            .sync_dirs
            .read()
            .await
            .values()
            .cloned()
            .collect::<Vec<_>>();

        let entries = self
            .db
            .list_all_entries()
            .await?
            .into_iter()
            .filter(|f| !is_git_path(&f.name))
            .map(|f| (f.name.clone(), f))
            .collect::<HashMap<RelativePath, EntryInfo>>();

        Ok(HandshakeData {
            sync_dirs,
            entries,
            instance_id: self.state.instance_id(),
            transport_port: Some(self.state.ports().transport),
            hostname: self.state.hostname().clone(),
        })
    }

    pub async fn insert_gitignore(&self, gitignore_path: &CanonicalPath) {
        self.ignore_handler.insert_gitignore(gitignore_path).await;
    }

    pub async fn remove_gitignore(&self, relative: &RelativePath) {
        self.ignore_handler.remove_gitignore(relative).await;
    }
}

#[derive(Debug)]
struct CounterExhausted;

impl std::fmt::Display for CounterExhausted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("version counter exhausted")
    }
}

impl std::error::Error for CounterExhausted {}

pub(crate) fn is_counter_exhausted(err: &io::Error) -> bool {
    err.get_ref()
        .is_some_and(|cause| cause.is::<CounterExhausted>())
}

fn bump_local_counter(
    version: &mut crate::domain::VersionVector,
    local_id: Uuid,
) -> io::Result<()> {
    let v = version.entry(local_id).or_insert(0);
    match v.checked_add(1) {
        Some(next) if next < MAX_TRUSTED_COUNTER - OWN_AXIS_HEADROOM => {
            *v = next;
            Ok(())
        }
        _ => Err(io::Error::other(CounterExhausted)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::persistence::interface::{PersistenceError, PersistenceResult};
    use crate::infra::persistence::sqlite::SqliteDb;
    use std::fs;
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::atomic::{AtomicBool, Ordering};
    use tempfile::TempDir;
    use uuid::Uuid;

    struct FailingInsertDb {
        entries: tokio::sync::Mutex<HashMap<String, EntryInfo>>,
        fail_inserts: AtomicBool,
    }

    impl FailingInsertDb {
        fn new() -> Self {
            Self {
                entries: tokio::sync::Mutex::new(HashMap::new()),
                fail_inserts: AtomicBool::new(false),
            }
        }

        fn fail_inserts(&self) {
            self.fail_inserts.store(true, Ordering::SeqCst);
        }
    }

    #[async_trait::async_trait]
    impl PersistenceInterface for FailingInsertDb {
        async fn insert_or_replace_entry(&self, entry: &EntryInfo) -> PersistenceResult<()> {
            if self.fail_inserts.load(Ordering::SeqCst) {
                return Err(PersistenceError::Failure("injected insert failure".into()));
            }

            self.entries
                .lock()
                .await
                .insert(entry.name.to_string(), entry.clone());
            Ok(())
        }

        async fn get_entry(&self, name: &str) -> PersistenceResult<Option<EntryInfo>> {
            Ok(self.entries.lock().await.get(name).cloned())
        }

        async fn list_all_entries(&self) -> PersistenceResult<Vec<EntryInfo>> {
            Ok(self.entries.lock().await.values().cloned().collect())
        }

        async fn delete_entry(&self, name: &str) -> PersistenceResult<()> {
            self.entries.lock().await.remove(name);
            Ok(())
        }

        async fn gc_tombstones(&self, _cutoff_ms: i64) -> PersistenceResult<u64> {
            Ok(0)
        }
    }

    async fn setup() -> (
        crate::utils::test_support::TestEnv,
        TempDir,
        CanonicalPath,
        Arc<EntryManager<SqliteDb>>,
    ) {
        let env = crate::utils::test_support::test_env().await;
        // Create a sub-dir inside the test's isolated home so the test gets
        // a sync-dir scaffold that does not collide with other tests.
        let temp_dir = TempDir::new_in(env.home_path()).unwrap();
        let sync_dir = CanonicalPath::from_absolute(temp_dir.path());

        let db = SqliteDb::new(":memory:").await.unwrap();
        let manager = EntryManager::new(db, env.state.clone());

        (env, temp_dir, sync_dir, manager)
    }

    async fn add_sync_dir(
        manager: &Arc<EntryManager<SqliteDb>>,
        sync_dir: &CanonicalPath,
    ) -> RelativePath {
        let relative = RelativePath::new(sync_dir, manager.state.home_path()).unwrap();
        manager.state.sync_dirs.write().await.insert(
            relative.clone(),
            SyncDirectory {
                name: relative.clone(),
            },
        );
        relative
    }

    fn entry(name: RelativePath, hash: Option<&str>, peer_id: Uuid) -> EntryInfo {
        EntryInfo {
            name,
            kind: EntryKind::File,
            hash: hash.map(str::to_string),
            version: HashMap::from([(peer_id, 1)]),
            deleted: false,
        }
    }

    #[tokio::test]
    async fn build_dir_excludes_git_directory() {
        let (_env, _temp_dir, sync_dir, manager) = setup().await;

        fs::write(sync_dir.join("notes.txt"), "hello").unwrap();
        fs::write(sync_dir.join(".gitignore"), "*.log").unwrap();
        fs::write(sync_dir.join(".gitattributes"), "* text=auto").unwrap();

        fs::create_dir_all(sync_dir.join(".git/objects/ab")).unwrap();
        fs::write(sync_dir.join(".git/HEAD"), "ref: refs/heads/main").unwrap();
        fs::write(sync_dir.join(".git/config"), "[core]").unwrap();
        fs::write(sync_dir.join(".git/objects/ab/cdef"), "obj").unwrap();

        let entries = manager.build_dir(sync_dir).await.unwrap();

        let names: Vec<&str> = entries.keys().map(|p| p.as_ref()).collect();

        assert!(names.iter().any(|n| n.ends_with("/notes.txt")));
        assert!(names.iter().any(|n| n.ends_with("/.gitignore")));
        assert!(names.iter().any(|n| n.ends_with("/.gitattributes")));

        for name in &names {
            assert!(
                !name.contains("/.git/") && !name.ends_with("/.git"),
                "unexpected .git entry: {name}"
            );
        }
    }

    #[tokio::test]
    async fn get_entries_to_request_ignores_git_peer_entries() {
        let (_env, _temp_dir, sync_dir, manager) = setup().await;
        let sync_root = add_sync_dir(&manager, &sync_dir).await;
        let peer_id = Uuid::new_v4();
        let peer = Peer::new(
            peer_id,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            52882,
            "peer".to_string(),
            Uuid::new_v4(),
            vec![SyncDirectory {
                name: sync_root.clone(),
            }],
        );

        let git_name: RelativePath = format!("{}/.git/config", &*sync_root).into();
        let normal_name: RelativePath = format!("{}/notes.txt", &*sync_root).into();
        let git_entry = entry(git_name.clone(), Some("git-hash"), peer_id);
        let normal_entry = entry(normal_name.clone(), Some("notes-hash"), peer_id);
        let peer_entries =
            HashMap::from([(git_name, git_entry), (normal_name.clone(), normal_entry)]);

        let entries = manager
            .get_entries_to_request(&peer, peer_entries)
            .await
            .unwrap();

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, normal_name);
    }

    #[tokio::test]
    async fn handle_metadata_ignores_git_peer_entries() {
        let (_env, _temp_dir, sync_dir, manager) = setup().await;
        let sync_root = add_sync_dir(&manager, &sync_dir).await;
        let peer_id = Uuid::new_v4();
        let git_name: RelativePath = format!("{}/.git/config", &*sync_root).into();
        let peer_entry = entry(git_name.clone(), Some("git-hash"), peer_id);

        let cmp = manager.handle_metadata(peer_id, &peer_entry).await.unwrap();

        assert!(matches!(cmp, VersionCmp::KeepSelf));
        assert!(manager.get_entry(&git_name).await.unwrap().is_none());
    }

    /// A directory peer-vs-self conflict can't be materialized as a file,
    /// so it falls through to the peer-wins branch. Use files so we can
    /// also assert the on-disk conflict-file side effect.
    fn dir_relative(sync_root: &RelativePath, leaf: &str) -> RelativePath {
        format!("{}/{}", &**sync_root, leaf).into()
    }

    #[tokio::test]
    async fn entry_modified_bumps_local_version_counter() {
        let (_env, _temp_dir, sync_dir, manager) = setup().await;
        let sync_root = add_sync_dir(&manager, &sync_dir).await;
        let local_id = manager.state.local_id();

        let initial = manager
            .insert_entry(EntryInfo {
                name: dir_relative(&sync_root, "file.txt"),
                kind: EntryKind::File,
                hash: Some("v1".into()),
                version: HashMap::from([(local_id, 3)]),
                deleted: false,
            })
            .await
            .unwrap();

        let bumped = manager
            .entry_modified(initial, Some("v2".into()))
            .await
            .unwrap()
            .unwrap();

        assert_eq!(bumped.version.get(&local_id), Some(&4));
        assert_eq!(bumped.hash.as_deref(), Some("v2"));

        let exhausted = EntryInfo {
            name: dir_relative(&sync_root, "capped.txt"),
            kind: EntryKind::File,
            hash: Some("v1".into()),
            version: HashMap::from([(local_id, crate::domain::MAX_TRUSTED_COUNTER - 1)]),
            deleted: false,
        };
        let skipped = manager
            .entry_modified(exhausted, Some("v2".into()))
            .await
            .unwrap();
        assert!(
            skipped.is_none(),
            "exhausted entry must be skipped, not returned"
        );
    }

    #[tokio::test]
    async fn entry_modified_restores_tombstoned_file() {
        let (_env, _temp_dir, sync_dir, manager) = setup().await;
        let sync_root = add_sync_dir(&manager, &sync_dir).await;
        let local_id = manager.state.local_id();
        let name = dir_relative(&sync_root, "restored.txt");

        let mut tombstone = EntryInfo {
            name,
            kind: EntryKind::File,
            hash: None,
            version: HashMap::from([(local_id, 4)]),
            deleted: false,
        };
        tombstone.mark_removed();

        let restored = manager
            .entry_modified(tombstone, Some("live-again".into()))
            .await
            .unwrap()
            .unwrap();

        assert_eq!(restored.version.get(&local_id), Some(&5));
        assert_eq!(restored.hash.as_deref(), Some("live-again"));
        assert!(!restored.is_removed());
    }

    #[tokio::test]
    async fn compare_and_resolve_conflict_keeps_self_when_local_id_lower_than_peer() {
        let (_env, _temp_dir, sync_dir, manager) = setup().await;
        let sync_root = add_sync_dir(&manager, &sync_dir).await;
        let local_id = manager.state.local_id();
        // Force peer_id > local_id so the deterministic tiebreak keeps self.
        let peer_id = Uuid::from_u128(u128::MAX);

        let name = dir_relative(&sync_root, "doc.txt");
        let mut local = EntryInfo {
            name: name.clone(),
            kind: EntryKind::File,
            hash: Some("local-hash".into()),
            version: HashMap::from([(local_id, 1)]),
            deleted: false,
        };
        let peer = EntryInfo {
            name,
            kind: EntryKind::File,
            hash: Some("peer-hash".into()),
            version: HashMap::from([(peer_id, 1)]),
            deleted: false,
        };

        let cmp = manager
            .compare_and_resolve_conflict(&mut local, &peer, peer_id)
            .await
            .unwrap();

        assert!(matches!(cmp, VersionCmp::KeepSelf));
    }

    #[tokio::test]
    async fn metadata_decision_then_transfer_commit_materializes_exactly_one_conflict_copy() {
        let (env, _temp_dir, sync_dir, manager) = setup().await;
        let sync_root = add_sync_dir(&manager, &sync_dir).await;
        let local_id = manager.state.local_id();
        // peer_id < any real Uuid::new_v4 so local must give way.
        let peer_id = Uuid::nil();

        let rel: RelativePath = dir_relative(&sync_root, "report.md");
        let absolute = rel.to_canonical(manager.state.home_path());
        fs::write(&absolute, b"local contents").unwrap();

        manager
            .insert_entry(EntryInfo {
                name: rel.clone(),
                kind: EntryKind::File,
                hash: Some("local-hash".into()),
                version: HashMap::from([(local_id, 1)]),
                deleted: false,
            })
            .await
            .unwrap();

        let peer_entry = EntryInfo {
            name: rel.clone(),
            kind: EntryKind::File,
            hash: Some("peer-hash".into()),
            version: HashMap::from([(peer_id, 1)]),
            deleted: false,
        };

        let cmp = manager.handle_metadata(peer_id, &peer_entry).await.unwrap();
        assert!(matches!(cmp, VersionCmp::KeepOther));

        let staged = build_staged_transfer(env.home_path(), b"peer contents").await;
        let committed = manager
            .commit_staged_transfer(peer_id, peer_entry, staged)
            .await
            .unwrap();
        assert!(matches!(committed, CommitOutcome::Committed(_)));

        let conflict_siblings: Vec<String> = fs::read_dir(&sync_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .filter(|n| n.contains("_CONFLICT_"))
            .collect();
        assert_eq!(
            conflict_siblings.len(),
            1,
            "exactly one conflict copy expected, found: {conflict_siblings:?}"
        );
        assert_eq!(tokio::fs::read(&absolute).await.unwrap(), b"peer contents");
    }

    // Two conflicts for the same file in quick
    // succession must each produce a distinct conflict copy — the
    // second must never truncate the first.
    #[tokio::test]
    async fn handle_conflict_back_to_back_does_not_overwrite_prior_conflict_copy() {
        let (_env, _temp_dir, sync_dir, manager) = setup().await;
        let sync_root = add_sync_dir(&manager, &sync_dir).await;
        // peer_id < any real Uuid::new_v4 so local must give way both times.
        let peer_id = Uuid::nil();

        let rel: RelativePath = dir_relative(&sync_root, "report.md");
        let absolute = rel.to_canonical(manager.state.home_path());

        let mut local = EntryInfo {
            name: rel.clone(),
            kind: EntryKind::File,
            hash: Some("local-hash".into()),
            version: HashMap::from([(manager.state.local_id(), 1)]),
            deleted: false,
        };
        let peer = EntryInfo {
            name: rel,
            kind: EntryKind::File,
            hash: Some("peer-hash".into()),
            version: HashMap::from([(peer_id, 1)]),
            deleted: false,
        };

        fs::write(&absolute, b"v1").unwrap();
        manager
            .handle_conflict(&mut local, &peer, peer_id, true, false)
            .await
            .unwrap();

        fs::write(&absolute, b"v2").unwrap();
        manager
            .handle_conflict(&mut local, &peer, peer_id, true, false)
            .await
            .unwrap();

        let conflict_contents: std::collections::HashSet<String> = fs::read_dir(&sync_dir)
            .unwrap()
            .map(|e| e.unwrap())
            .filter(|e| e.file_name().to_string_lossy().contains("_CONFLICT_"))
            .map(|e| fs::read_to_string(e.path()).unwrap())
            .collect();

        assert_eq!(
            conflict_contents,
            std::collections::HashSet::from(["v1".to_string(), "v2".to_string()]),
            "both conflict copies must survive; found: {conflict_contents:?}",
        );
    }

    #[tokio::test]
    async fn handle_conflict_removed_local_vs_live_peer_keeps_peer() {
        let (_env, _temp_dir, sync_dir, manager) = setup().await;
        let sync_root = add_sync_dir(&manager, &sync_dir).await;
        let peer_id = Uuid::new_v4();
        let name = dir_relative(&sync_root, "x.txt");

        let mut local = EntryInfo {
            name: name.clone(),
            kind: EntryKind::File,
            hash: None,
            version: HashMap::from([(manager.state.local_id(), 1)]),
            deleted: false,
        };
        local.mark_removed();

        let peer = EntryInfo {
            name,
            kind: EntryKind::File,
            hash: Some("live-peer".into()),
            version: HashMap::from([(peer_id, 1)]),
            deleted: false,
        };

        let cmp = manager
            .handle_conflict(&mut local, &peer, peer_id, true, false)
            .await
            .unwrap();
        assert!(matches!(cmp, VersionCmp::KeepOther));
    }

    #[tokio::test]
    async fn handle_conflict_live_local_vs_removed_peer_keeps_local() {
        let (_env, _temp_dir, sync_dir, manager) = setup().await;
        let sync_root = add_sync_dir(&manager, &sync_dir).await;
        let peer_id = Uuid::new_v4();
        let name = dir_relative(&sync_root, "y.txt");

        let mut local = EntryInfo {
            name: name.clone(),
            kind: EntryKind::File,
            hash: Some("live-local".into()),
            version: HashMap::from([(manager.state.local_id(), 1)]),
            deleted: false,
        };
        let mut peer = EntryInfo {
            name,
            kind: EntryKind::File,
            hash: None,
            version: HashMap::from([(peer_id, 1)]),
            deleted: false,
        };
        peer.mark_removed();

        let cmp = manager
            .handle_conflict(&mut local, &peer, peer_id, true, false)
            .await
            .unwrap();
        assert!(matches!(cmp, VersionCmp::KeepSelf));
    }

    #[tokio::test]
    async fn handle_metadata_unknown_entry_returns_keep_other() {
        let (_env, _temp_dir, sync_dir, manager) = setup().await;
        let sync_root = add_sync_dir(&manager, &sync_dir).await;
        let peer_id = Uuid::new_v4();
        let peer_entry = entry(
            dir_relative(&sync_root, "new.txt"),
            Some("peer-hash"),
            peer_id,
        );

        let cmp = manager.handle_metadata(peer_id, &peer_entry).await.unwrap();
        assert!(matches!(cmp, VersionCmp::KeepOther));
    }

    /// When the local copy already dominates on every axis, the peer's
    /// metadata is rejected (no overwrite, no conflict file).
    #[tokio::test]
    async fn handle_metadata_local_strictly_newer_returns_keep_self() {
        let (_env, _temp_dir, sync_dir, manager) = setup().await;
        let sync_root = add_sync_dir(&manager, &sync_dir).await;
        let local_id = manager.state.local_id();
        let peer_id = Uuid::new_v4();
        let name = dir_relative(&sync_root, "doc.txt");

        manager
            .insert_entry(EntryInfo {
                name: name.clone(),
                kind: EntryKind::File,
                hash: Some("new-local".into()),
                version: HashMap::from([(local_id, 5), (peer_id, 1)]),
                deleted: false,
            })
            .await
            .unwrap();

        let peer_entry = EntryInfo {
            name,
            kind: EntryKind::File,
            hash: Some("old-peer".into()),
            version: HashMap::from([(local_id, 3), (peer_id, 1)]),
            deleted: false,
        };

        let cmp = manager.handle_metadata(peer_id, &peer_entry).await.unwrap();
        assert!(matches!(cmp, VersionCmp::KeepSelf));
    }

    #[tokio::test]
    async fn reset_local_axis_claim_resolves_without_losing_either_side() {
        let (env, _temp_dir, sync_dir, manager) = setup().await;
        let sync_root = add_sync_dir(&manager, &sync_dir).await;
        let local_id = manager.state.local_id();
        let peer_id = Uuid::from_u128(u128::MAX);
        let third_id = Uuid::from_u128(u128::MAX - 1);

        for (stem, local_version, local_kind, peer_version, peer_kind, peer_deleted, case) in [
            (
                "reset-own-axis",
                vec![(local_id, 3u64)],
                EntryKind::File,
                vec![(local_id, 5u64)],
                EntryKind::File,
                false,
                "live",
            ),
            (
                "reset-with-peer-axis",
                vec![(local_id, 3)],
                EntryKind::File,
                vec![(local_id, 5), (peer_id, 0)],
                EntryKind::File,
                false,
                "live",
            ),
            (
                "reset-while-ahead-elsewhere",
                vec![(local_id, 3), (third_id, 9)],
                EntryKind::File,
                vec![(local_id, 5)],
                EntryKind::File,
                false,
                "live",
            ),
            (
                "headroom-band",
                vec![(local_id, 3)],
                EntryKind::File,
                vec![(local_id, crate::domain::MAX_TRUSTED_COUNTER - 1)],
                EntryKind::File,
                false,
                "live-rejected",
            ),
            (
                "peer-tombstone-vs-local-live",
                vec![(local_id, 3)],
                EntryKind::File,
                vec![(local_id, 5)],
                EntryKind::File,
                true,
                "tombstone",
            ),
            (
                "kind-mismatch-peer-dir-vs-local-file",
                vec![(local_id, 3)],
                EntryKind::File,
                vec![(local_id, 5)],
                EntryKind::Directory,
                false,
                "dir",
            ),
            (
                "dir-mismatch-our-dir-vs-peer-file",
                vec![(local_id, 3)],
                EntryKind::Directory,
                vec![(local_id, 5)],
                EntryKind::File,
                false,
                "our-dir",
            ),
        ] {
            let name = dir_relative(&sync_root, &format!("{stem}.txt"));
            let absolute = name.to_canonical(manager.state.home_path());
            let local_hash = if local_kind == EntryKind::Directory {
                fs::create_dir_all(&absolute).unwrap();
                None
            } else {
                fs::write(&absolute, b"local contents").unwrap();
                Some("local-hash".to_string())
            };

            manager
                .insert_entry(EntryInfo {
                    name: name.clone(),
                    kind: local_kind,
                    hash: local_hash.clone(),
                    version: local_version.into_iter().collect(),
                    deleted: false,
                })
                .await
                .unwrap();

            let peer_version_map: crate::domain::VersionVector = peer_version.into_iter().collect();
            let peer_entry = EntryInfo {
                name: name.clone(),
                kind: peer_kind,
                hash: if peer_deleted {
                    None
                } else {
                    Some("peer-hash".into())
                },
                version: peer_version_map.clone(),
                deleted: peer_deleted,
            };

            let cmp = manager.handle_metadata(peer_id, &peer_entry).await.unwrap();
            let stored_before = manager.get_entry(&name).await.unwrap().unwrap();

            match case {
                "live-rejected" => {
                    assert!(matches!(cmp, VersionCmp::KeepSelf), "{stem}");
                    assert_eq!(
                        stored_before.hash.as_deref(),
                        Some("local-hash"),
                        "headroom-band claim must keep the local row ({stem})"
                    );
                }
                "tombstone" => {
                    assert!(
                        matches!(cmp, VersionCmp::KeepSelf),
                        "a live entry must beat a reset tombstone ({stem})"
                    );
                    assert_eq!(
                        stored_before.hash.as_deref(),
                        Some("local-hash"),
                        "the live row must keep its content ({stem})"
                    );
                    let raised = stored_before
                        .version
                        .get(&local_id)
                        .copied()
                        .expect("our axis must exist after the tombstone claim");
                    assert!(
                        raised > 5,
                        "our axis must rise above the claim, got {raised} ({stem})"
                    );
                    let peer_view = EntryInfo {
                        name: name.clone(),
                        kind: EntryKind::File,
                        hash: None,
                        version: peer_version_map.clone(),
                        deleted: true,
                    };
                    assert!(
                        matches!(peer_view.compare(&stored_before), VersionCmp::KeepOther),
                        "the peer must see our revived entry as dominant ({stem})"
                    );
                    assert_eq!(
                        fs::read(&absolute).unwrap(),
                        b"local contents",
                        "the live file must survive the tombstone claim ({stem})"
                    );
                    let copies: Vec<String> = fs::read_dir(&sync_dir)
                        .unwrap()
                        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
                        .filter(|n| n.starts_with(&format!("{stem}_CONFLICT_")))
                        .collect();
                    assert_eq!(
                        copies.len(),
                        0,
                        "a tombstone claim must not materialize a copy ({stem})"
                    );

                    // The handshake path must route the reset tombstone to
                    // the receiver's locked apply path (which re-compares
                    // under the inflight lock, raises, and broadcasts) —
                    // even though the comparison outcome is KeepSelf.
                    let peer = Peer::new(
                        peer_id,
                        IpAddr::V4(Ipv4Addr::LOCALHOST),
                        52882,
                        "peer".to_string(),
                        Uuid::new_v4(),
                        vec![SyncDirectory {
                            name: sync_root.clone(),
                        }],
                    );
                    let routed = manager
                        .get_entries_to_request(&peer, HashMap::from([(name.clone(), peer_entry)]))
                        .await
                        .unwrap();
                    assert_eq!(
                        routed.len(),
                        1,
                        "the reset tombstone must be routed to the locked apply path ({stem})"
                    );
                }
                "our-dir" => {
                    assert!(
                        matches!(cmp, VersionCmp::KeepSelf),
                        "our live directory must beat the peer's file claim ({stem})"
                    );
                    assert_eq!(stored_before.kind, EntryKind::Directory, "{stem}");
                    assert!(!stored_before.is_removed(), "{stem}");
                    let raised = stored_before
                        .version
                        .get(&local_id)
                        .copied()
                        .expect("our axis must exist after the dir-mismatch claim");
                    assert!(
                        raised > 5,
                        "our axis must rise above the claim, got {raised} ({stem})"
                    );
                    let peer_view = EntryInfo {
                        name: name.clone(),
                        kind: EntryKind::File,
                        hash: Some("peer-hash".into()),
                        version: peer_version_map.clone(),
                        deleted: false,
                    };
                    assert!(
                        matches!(peer_view.compare(&stored_before), VersionCmp::KeepOther),
                        "the peer must defer to our raised directory ({stem})"
                    );
                    assert!(absolute.is_dir(), "the directory must survive ({stem})");
                    let copies: Vec<String> = fs::read_dir(&sync_dir)
                        .unwrap()
                        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
                        .filter(|n| n.starts_with(&format!("{stem}_CONFLICT_")))
                        .collect();
                    assert_eq!(
                        copies.len(),
                        0,
                        "a dir-wins claim must not materialize a copy ({stem})"
                    );

                    // A stale Transfer racing the raise is refused — a
                    // file must never be renamed over a directory.
                    let staged = build_staged_transfer(env.home_path(), b"peer contents").await;
                    let committed = manager
                        .commit_staged_transfer(peer_id, peer_entry, staged)
                        .await
                        .unwrap();
                    assert!(
                        matches!(
                            committed,
                            CommitOutcome::Dropped("target path is a directory")
                        ),
                        "a transfer must never overwrite a directory ({stem}): {committed:?}"
                    );
                    assert!(
                        absolute.is_dir(),
                        "the directory must survive the transfer ({stem})"
                    );

                    // And the handshake path routes it to the locked
                    // apply path instead of requesting a download.
                    let peer = Peer::new(
                        peer_id,
                        IpAddr::V4(Ipv4Addr::LOCALHOST),
                        52882,
                        "peer".to_string(),
                        Uuid::new_v4(),
                        vec![SyncDirectory {
                            name: sync_root.clone(),
                        }],
                    );
                    let routed = manager
                        .get_entries_to_request(&peer, HashMap::from([(name, peer_view)]))
                        .await
                        .unwrap();
                    assert_eq!(
                        routed.len(),
                        1,
                        "the dir-wins reset must be routed to the locked apply path ({stem})"
                    );
                }
                "dir" => {
                    assert!(
                        matches!(cmp, VersionCmp::KeepOther),
                        "a kind mismatch must defer to the peer directory ({stem})"
                    );
                    assert_eq!(
                        stored_before.hash.as_deref(),
                        Some("local-hash"),
                        "reset metadata must not overwrite before the transfer ({stem})"
                    );

                    let copy = manager
                        .create_received_dir_entry(&peer_entry)
                        .await
                        .unwrap();
                    let copy =
                        copy.expect("the displaced file must become a conflict copy ({stem})");
                    assert!(copy.name.is_conflict_file(), "{stem}");
                    assert_eq!(copy.kind, EntryKind::File, "{stem}");
                    manager
                        .insert_peer_entry(peer_id, peer_entry)
                        .await
                        .unwrap();

                    assert!(
                        absolute.is_dir(),
                        "the peer directory must exist after the kind mismatch ({stem})"
                    );
                    let copies: Vec<String> = fs::read_dir(&sync_dir)
                        .unwrap()
                        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
                        .filter(|n| n.starts_with(&format!("{stem}_CONFLICT_")))
                        .collect();
                    assert_eq!(
                        copies.len(),
                        1,
                        "exactly one copy holds the displaced file ({stem})"
                    );
                    assert_eq!(
                        fs::read(sync_dir.join(&copies[0])).unwrap(),
                        b"local contents",
                        "the copy must hold the old file bytes ({stem})"
                    );
                }
                _ => {
                    assert!(
                        matches!(cmp, VersionCmp::KeepOther),
                        "reset claim must defer to the peer ({stem})"
                    );
                    assert_eq!(
                        stored_before.hash.as_deref(),
                        Some("local-hash"),
                        "reset metadata must not overwrite before the transfer ({stem})"
                    );
                    assert_eq!(
                        stored_before.version.get(&local_id),
                        Some(&3),
                        "reset metadata must not bump or merge our axis ({stem})"
                    );

                    let staged = build_staged_transfer(env.home_path(), b"peer contents").await;
                    let committed = manager
                        .commit_staged_transfer(peer_id, peer_entry, staged)
                        .await
                        .unwrap();
                    let CommitOutcome::Committed(final_entry) = committed else {
                        panic!(
                            "reset conflict must still accept the peer's bytes ({stem}): {committed:?}"
                        );
                    };

                    assert_eq!(
                        fs::read(&absolute).unwrap(),
                        b"peer contents",
                        "the peer's bytes must take the path ({stem})"
                    );

                    let copies: Vec<String> = fs::read_dir(&sync_dir)
                        .unwrap()
                        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
                        .filter(|n| n.starts_with(&format!("{stem}_CONFLICT_")))
                        .collect();
                    assert_eq!(copies.len(), 1, "exactly one conflict copy ({stem})");
                    assert_eq!(
                        fs::read(sync_dir.join(&copies[0])).unwrap(),
                        b"local contents",
                        "the conflict copy must hold our old content ({stem})"
                    );

                    assert_eq!(final_entry.hash.as_deref(), Some("peer-hash"), "{stem}");
                    for (axis, counter) in stored_before.version {
                        assert!(
                            final_entry.version.get(&axis).copied().unwrap_or(0) >= counter,
                            "merged vector must dominate the pre-transfer local view ({stem})"
                        );
                    }
                    for (axis, counter) in &peer_version_map {
                        assert!(
                            final_entry.version.get(axis).copied().unwrap_or(0) >= *counter,
                            "merged vector must dominate the peer view ({stem})"
                        );
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn handle_metadata_merges_full_peer_vector_pointwise() {
        let (_env, _temp_dir, sync_dir, manager) = setup().await;
        let sync_root = add_sync_dir(&manager, &sync_dir).await;
        let local_id = manager.state.local_id();
        let peer_id = Uuid::new_v4();
        let third_id = Uuid::new_v4();
        let name = dir_relative(&sync_root, "shared.txt");

        manager
            .insert_entry(EntryInfo {
                name: name.clone(),
                kind: EntryKind::File,
                hash: Some("same-hash".into()),
                version: HashMap::from([(local_id, 2)]),
                deleted: false,
            })
            .await
            .unwrap();

        let peer_entry = EntryInfo {
            name: name.clone(),
            kind: EntryKind::File,
            hash: Some("same-hash".into()),
            version: HashMap::from([(local_id, 1), (peer_id, 4), (third_id, 7)]),
            deleted: false,
        };

        let cmp = manager.handle_metadata(peer_id, &peer_entry).await.unwrap();
        assert!(matches!(cmp, VersionCmp::Equal));

        let stored = manager.get_entry(&name).await.unwrap().unwrap();
        assert_eq!(stored.version.get(&local_id), Some(&2));
        assert_eq!(stored.version.get(&peer_id), Some(&4));
        assert_eq!(stored.version.get(&third_id), Some(&7));
    }

    #[tokio::test]
    async fn merge_versions_skips_poisoned_peer_counter() {
        let (_env, _temp_dir, sync_dir, manager) = setup().await;
        let sync_root = add_sync_dir(&manager, &sync_dir).await;
        let local_id = manager.state.local_id();
        let peer_id = Uuid::new_v4();
        let name = dir_relative(&sync_root, "shared.txt");

        manager
            .insert_entry(EntryInfo {
                name: name.clone(),
                kind: EntryKind::File,
                hash: Some("same-hash".into()),
                version: HashMap::from([(local_id, 2)]),
                deleted: false,
            })
            .await
            .unwrap();

        for (label, version) in [
            ("sender axis", HashMap::from([(peer_id, u64::MAX)])),
            (
                "our own axis",
                HashMap::from([(local_id, u64::MAX), (peer_id, 3)]),
            ),
            (
                "sender axis at cap",
                HashMap::from([(peer_id, crate::domain::MAX_TRUSTED_COUNTER)]),
            ),
            (
                "our axis in the headroom band",
                HashMap::from([
                    (
                        local_id,
                        crate::domain::MAX_TRUSTED_COUNTER - crate::domain::OWN_AXIS_HEADROOM,
                    ),
                    (peer_id, 3),
                ]),
            ),
            (
                "third-party axis in the headroom band",
                HashMap::from([
                    (
                        peer_id,
                        crate::domain::MAX_TRUSTED_COUNTER - crate::domain::OWN_AXIS_HEADROOM,
                    ),
                    (local_id, 1),
                ]),
            ),
        ] {
            let peer_entry = EntryInfo {
                name: name.clone(),
                kind: EntryKind::File,
                hash: Some("same-hash".into()),
                version,
                deleted: false,
            };

            manager.handle_metadata(peer_id, &peer_entry).await.unwrap();

            let stored = manager.get_entry(&name).await.unwrap().unwrap();
            let observed = stored.version.get(&peer_id).copied().unwrap_or(0);
            assert!(
                observed < crate::domain::MAX_TRUSTED_COUNTER - crate::domain::OWN_AXIS_HEADROOM,
                "poisoned counter must not be persisted ({label}); got {observed}"
            );
            assert_eq!(
                stored.version.get(&local_id),
                Some(&2),
                "local axis must be untouched by a poisoned entry ({label})"
            );
        }
    }

    #[tokio::test]
    async fn insert_peer_entry_preserves_existing_local_axis() {
        let (_env, _temp_dir, sync_dir, manager) = setup().await;
        let sync_root = add_sync_dir(&manager, &sync_dir).await;
        let local_id = manager.state.local_id();
        let peer_id = Uuid::new_v4();
        let name = dir_relative(&sync_root, "shared.txt");

        manager
            .insert_entry(EntryInfo {
                name: name.clone(),
                kind: EntryKind::File,
                hash: Some("local-old".into()),
                version: HashMap::from([(local_id, 5), (peer_id, 2)]),
                deleted: false,
            })
            .await
            .unwrap();

        let accepted_peer_entry = EntryInfo {
            name: name.clone(),
            kind: EntryKind::File,
            hash: Some("peer-copy".into()),
            version: HashMap::from([(peer_id, 3)]),
            deleted: false,
        };

        let stored = manager
            .insert_peer_entry(peer_id, accepted_peer_entry)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(stored.version.get(&local_id), Some(&5));
        assert_eq!(stored.version.get(&peer_id), Some(&3));

        let locally_modified = manager
            .entry_modified(stored, Some("local-new".into()))
            .await
            .unwrap()
            .unwrap();
        let stale_peer_entry = EntryInfo {
            name,
            kind: EntryKind::File,
            hash: Some("peer-copy".into()),
            version: HashMap::from([(peer_id, 3)]),
            deleted: false,
        };

        assert!(
            matches!(
                locally_modified.compare(&stale_peer_entry),
                VersionCmp::KeepSelf
            ),
            "local edit after accepting a transfer must not look stale"
        );
    }

    #[tokio::test]
    async fn remove_dir_marks_all_descendants_as_removed() {
        let (_env, _temp_dir, sync_dir, manager) = setup().await;
        let sync_root = add_sync_dir(&manager, &sync_dir).await;
        let peer_id = Uuid::new_v4();

        for leaf in ["a.txt", "sub/b.txt", "sub/deep/c.txt"] {
            manager
                .insert_entry(entry(dir_relative(&sync_root, leaf), Some("h"), peer_id))
                .await
                .unwrap();
        }
        // Sibling that lives outside the removed directory and must survive.
        let outside: RelativePath = "Other Folder/keep.txt".into();
        manager
            .insert_entry(entry(outside.clone(), Some("h"), peer_id))
            .await
            .unwrap();

        let removed = manager.remove_dir(&sync_root).await.unwrap();
        assert_eq!(removed.len(), 3);
        for e in &removed {
            assert!(e.is_removed(), "{} should carry tombstone hash", e.name);
            let stored = manager
                .get_entry(&e.name)
                .await
                .unwrap()
                .expect("real directory deletes must persist tombstones");
            assert!(stored.is_removed(), "{} should persist tombstone", e.name);
        }
        assert!(manager.get_entry(&outside).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn remove_sync_dir_purges_metadata_without_advertising_tombstones() {
        let (_env, _temp_dir, sync_dir, manager) = setup().await;
        let sync_root = add_sync_dir(&manager, &sync_dir).await;
        let peer_id = Uuid::new_v4();

        let live = dir_relative(&sync_root, "a.txt");
        let nested = dir_relative(&sync_root, "sub/b.txt");
        let deleted = dir_relative(&sync_root, "deleted.txt");
        let outside: RelativePath = "Other Folder/keep.txt".into();

        manager
            .insert_entry(entry(live.clone(), Some("live"), peer_id))
            .await
            .unwrap();
        manager
            .insert_entry(entry(nested.clone(), Some("nested"), peer_id))
            .await
            .unwrap();
        let mut tombstone = entry(deleted.clone(), Some("deleted"), peer_id);
        tombstone.mark_removed();
        manager.insert_entry(tombstone).await.unwrap();
        manager
            .insert_entry(entry(outside.clone(), Some("outside"), peer_id))
            .await
            .unwrap();

        assert!(manager.remove_sync_dir(&sync_root).await.unwrap());

        for name in [&live, &nested, &deleted] {
            assert!(
                manager.get_entry(name).await.unwrap().is_none(),
                "unshared sync dir metadata must be purged for {name}"
            );
        }
        assert!(
            manager.get_entry(&outside).await.unwrap().is_some(),
            "purge must not touch sibling metadata"
        );

        let data = manager.get_handshake_data().await.unwrap();
        for name in [&live, &nested, &deleted] {
            assert!(
                !data.entries.contains_key(name),
                "unshared sync dir entry must not be advertised: {name}"
            );
        }
        assert!(
            data.sync_dirs.iter().all(|dir| dir.name != sync_root),
            "unshared sync dir must not be advertised as configured"
        );
    }

    /// On a true concurrent-edit conflict resolved by the
    /// `local_id < peer_id` tiebreak, the local row must NOT absorb the
    /// peer's axis. If we merged, our vector would dominate the peer's
    /// on the next exchange, and the peer would silently overwrite its
    /// own edit (no conflict file anywhere). Leaving our vector
    /// untouched lets the peer re-detect the conflict from its side
    /// and preserve its edit through the existing `KeepOther`
    /// conflict-file path.
    #[tokio::test]
    async fn conflict_keep_self_does_not_merge_peer_axis() {
        let (_env, _temp_dir, sync_dir, manager) = setup().await;
        let sync_root = add_sync_dir(&manager, &sync_dir).await;
        let local_id = manager.state.local_id();
        // Force peer_id > local_id so the deterministic tiebreak keeps self.
        let peer_id = Uuid::from_u128(u128::MAX);
        let name = dir_relative(&sync_root, "report.md");

        manager
            .insert_entry(EntryInfo {
                name: name.clone(),
                kind: EntryKind::File,
                hash: Some("local-edit".into()),
                version: HashMap::from([(local_id, 1)]),
                deleted: false,
            })
            .await
            .unwrap();

        let mut local = manager.get_entry(&name).await.unwrap().unwrap();
        let peer = EntryInfo {
            name: name.clone(),
            kind: EntryKind::File,
            hash: Some("peer-edit".into()),
            version: HashMap::from([(peer_id, 1)]),
            deleted: false,
        };

        let cmp = manager
            .compare_and_resolve_conflict(&mut local, &peer, peer_id)
            .await
            .unwrap();
        assert!(matches!(cmp, VersionCmp::KeepSelf));

        // The persisted local row must NOT have absorbed the peer axis,
        // otherwise the peer's next exchange would see our vector
        // dominate and accept our bytes without writing a conflict file.
        let stored = manager.get_entry(&name).await.unwrap().unwrap();
        assert!(
            !stored.version.contains_key(&peer_id),
            "peer axis must not be merged on conflict-resolved-as-KeepSelf"
        );
        assert_eq!(stored.version.get(&local_id), Some(&1));
        assert_eq!(stored.hash.as_deref(), Some("local-edit"));
    }

    #[tokio::test]
    async fn ping_pong_edits_converge_without_conflict() {
        let (env_a, _ta, _dir_a, mgr_a) = setup().await;
        let (env_b, _tb, _dir_b, mgr_b) = setup().await;
        let a_id = mgr_a.state.local_id();
        let b_id = mgr_b.state.local_id();

        let sync_root: RelativePath = "Sync".into();
        for mgr in [&mgr_a, &mgr_b] {
            mgr.state.sync_dirs.write().await.insert(
                sync_root.clone(),
                SyncDirectory {
                    name: sync_root.clone(),
                },
            );
        }
        let name: RelativePath = "Sync/notes.txt".into();

        fn live(name: &RelativePath, hash: &str, version: VersionVector) -> EntryInfo {
            EntryInfo {
                name: name.clone(),
                kind: EntryKind::File,
                hash: Some(hash.to_string()),
                version,
                deleted: false,
            }
        }

        mgr_a
            .insert_entry(live(&name, "h1", HashMap::from([(a_id, 0)])))
            .await
            .unwrap();

        let creation = live(&name, "h1", HashMap::from([(a_id, 0)]));
        assert!(matches!(
            mgr_b.handle_metadata(a_id, &creation).await.unwrap(),
            VersionCmp::KeepOther
        ));
        let staged = build_staged_transfer(env_b.home_path(), b"v1").await;
        let committed = mgr_b
            .commit_staged_transfer(a_id, creation, staged)
            .await
            .unwrap();
        let b_entry = match committed {
            CommitOutcome::Committed(entry) => entry,
            CommitOutcome::Dropped(reason) => panic!("B must accept A's creation: {reason}"),
        };
        assert_eq!(b_entry.version.get(&a_id), Some(&0));
        assert_eq!(b_entry.version.get(&b_id), Some(&0));

        let b_entry = mgr_b
            .entry_modified(b_entry, Some("h2".into()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(b_entry.version.get(&a_id), Some(&0));
        assert_eq!(b_entry.version.get(&b_id), Some(&1));

        assert!(matches!(
            mgr_a.handle_metadata(b_id, &b_entry).await.unwrap(),
            VersionCmp::KeepOther
        ));
        let staged = build_staged_transfer(env_a.home_path(), b"v2").await;
        let committed = mgr_a
            .commit_staged_transfer(b_id, b_entry, staged)
            .await
            .unwrap();
        let a_entry = match committed {
            CommitOutcome::Committed(entry) => entry,
            CommitOutcome::Dropped(reason) => panic!("A must accept B's edit: {reason}"),
        };
        assert_eq!(a_entry.version.get(&a_id), Some(&0));
        assert_eq!(a_entry.version.get(&b_id), Some(&1));

        let a_entry = mgr_a
            .entry_modified(a_entry, Some("h3".into()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(a_entry.version.get(&a_id), Some(&1));
        assert_eq!(a_entry.version.get(&b_id), Some(&1));

        let cmp = mgr_b.handle_metadata(a_id, &a_entry).await.unwrap();
        assert!(
            matches!(cmp, VersionCmp::KeepOther),
            "B must accept A's follow-up edit instead of diverging"
        );
        let staged = build_staged_transfer(env_b.home_path(), b"v3").await;
        let committed = mgr_b
            .commit_staged_transfer(a_id, a_entry, staged)
            .await
            .unwrap();
        match committed {
            CommitOutcome::Committed(_) => {}
            CommitOutcome::Dropped(reason) => panic!("B must commit A's follow-up edit: {reason}"),
        }

        let stored_a = mgr_a.get_entry(&name).await.unwrap().unwrap();
        let stored_b = mgr_b.get_entry(&name).await.unwrap().unwrap();
        assert_eq!(stored_a.hash.as_deref(), Some("h3"));
        assert_eq!(stored_a.hash, stored_b.hash);
        assert_eq!(stored_a.version, stored_b.version);
        assert_eq!(stored_a.version.get(&a_id), Some(&1));
        assert_eq!(stored_a.version.get(&b_id), Some(&1));

        let mut entries = tokio::fs::read_dir(env_b.home_path().join(&*sync_root))
            .await
            .unwrap();
        while let Some(e) = entries.next_entry().await.unwrap() {
            assert!(
                !e.file_name().to_string_lossy().contains("_CONFLICT_"),
                "converging ping-pong must not materialize a conflict copy"
            );
        }
    }

    /// A deletion must persist as a durable tombstone, not
    /// vanish from the DB. Without this, a crash between the row-delete
    /// and the metadata broadcast — or any late-joining peer — would
    /// silently re-sync the file back from a peer that still has the
    /// live copy.
    #[tokio::test]
    async fn remove_entry_persists_tombstone_in_db() {
        let (_env, _temp_dir, sync_dir, manager) = setup().await;
        let sync_root = add_sync_dir(&manager, &sync_dir).await;
        let local_id = manager.state.local_id();
        let name = dir_relative(&sync_root, "doc.txt");

        manager
            .insert_entry(EntryInfo {
                name: name.clone(),
                kind: EntryKind::File,
                hash: Some("live".into()),
                version: HashMap::from([(local_id, 1)]),
                deleted: false,
            })
            .await
            .unwrap();

        let removed = manager.remove_entry(&name).await.unwrap().unwrap();
        assert!(removed.is_removed());
        assert_eq!(removed.version.get(&local_id), Some(&2));

        let stored = manager
            .get_entry(&name)
            .await
            .unwrap()
            .expect("tombstone must be persisted in DB");
        assert!(stored.is_removed());
        assert_eq!(stored.version.get(&local_id), Some(&2));
    }

    /// The periodic GC drops aged tombstones but keeps live
    /// entries and tombstones still inside the retention window.
    #[tokio::test]
    async fn gc_tombstones_drops_only_aged_tombstones() {
        let (_env, _temp_dir, sync_dir, manager) = setup().await;
        let sync_root = add_sync_dir(&manager, &sync_dir).await;
        let local_id = manager.state.local_id();

        let gone = dir_relative(&sync_root, "gone.txt");
        manager
            .insert_entry(EntryInfo {
                name: gone.clone(),
                kind: EntryKind::File,
                hash: Some("live".into()),
                version: HashMap::from([(local_id, 1)]),
                deleted: false,
            })
            .await
            .unwrap();
        manager.remove_entry(&gone).await.unwrap();

        let live = dir_relative(&sync_root, "keep.txt");
        manager
            .insert_entry(EntryInfo {
                name: live.clone(),
                kind: EntryKind::File,
                hash: Some("live".into()),
                version: HashMap::from([(local_id, 1)]),
                deleted: false,
            })
            .await
            .unwrap();

        // A large retention keeps the fresh tombstone.
        assert_eq!(
            manager
                .gc_tombstones(std::time::Duration::from_secs(3600))
                .await
                .unwrap(),
            0
        );
        assert!(manager.get_entry(&gone).await.unwrap().is_some());

        // Once the tombstone is older than the retention window it is GC'd;
        // the live entry is untouched. Advance the clock past the stamp.
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        assert_eq!(
            manager
                .gc_tombstones(std::time::Duration::ZERO)
                .await
                .unwrap(),
            1
        );
        assert!(manager.get_entry(&gone).await.unwrap().is_none());
        assert!(manager.get_entry(&live).await.unwrap().is_some());
    }

    /// A delayed watcher remove event can arrive after
    /// a peer tombstone has already been persisted and unmarked. That
    /// duplicate remove must be a no-op so it does not bump our local
    /// axis and re-advertise the peer delete as a local tombstone.
    #[tokio::test]
    async fn remove_entry_does_not_rebump_existing_tombstone() {
        let (_env, _temp_dir, sync_dir, manager) = setup().await;
        let sync_root = add_sync_dir(&manager, &sync_dir).await;
        let local_id = manager.state.local_id();
        let name = dir_relative(&sync_root, "already-gone.txt");

        let mut tombstone = EntryInfo {
            name: name.clone(),
            kind: EntryKind::File,
            hash: None,
            version: HashMap::from([(local_id, 2)]),
            deleted: false,
        };
        tombstone.mark_removed();
        manager.insert_entry(tombstone).await.unwrap();

        assert!(
            manager.remove_entry(&name).await.unwrap().is_none(),
            "existing tombstone remove must be ignored"
        );

        let stored = manager.get_entry(&name).await.unwrap().unwrap();
        assert!(stored.is_removed());
        assert_eq!(stored.version.get(&local_id), Some(&2));
    }

    /// build_db must preserve tombstones whose files are
    /// (correctly) missing on disk. The pre-fix code deleted any row
    /// whose file was missing, which erased every tombstone on every
    /// restart and let deleted files resurrect from peers.
    #[tokio::test]
    async fn build_db_keeps_tombstones_and_hard_deletes_missing_live_rows() {
        let (_env, _temp_dir, sync_dir, manager) = setup().await;
        let sync_root = add_sync_dir(&manager, &sync_dir).await;
        let local_id = manager.state.local_id();
        let peer_id = Uuid::new_v4();

        let gone_tombstone = dir_relative(&sync_root, "already-tombstoned.txt");
        let mut tombstone = EntryInfo {
            name: gone_tombstone.clone(),
            kind: EntryKind::File,
            hash: None,
            version: HashMap::from([(local_id, 3)]),
            deleted: false,
        };
        tombstone.mark_removed();
        manager.insert_entry(tombstone).await.unwrap();

        let missing_live = dir_relative(&sync_root, "deleted-while-stopped.txt");
        manager
            .insert_entry(EntryInfo {
                name: missing_live.clone(),
                kind: EntryKind::File,
                hash: Some("was-live".into()),
                version: HashMap::from([(local_id, 2), (peer_id, 5)]),
                deleted: false,
            })
            .await
            .unwrap();

        let capped_live = dir_relative(&sync_root, "capped.txt");
        manager
            .insert_entry(EntryInfo {
                name: capped_live.clone(),
                kind: EntryKind::File,
                hash: Some("old".into()),
                version: HashMap::from([(local_id, crate::domain::MAX_TRUSTED_COUNTER - 1)]),
                deleted: false,
            })
            .await
            .unwrap();
        let capped_fs = EntryInfo {
            name: capped_live.clone(),
            kind: EntryKind::File,
            hash: Some("fresh".into()),
            version: HashMap::from([(local_id, 0)]),
            deleted: false,
        };

        manager
            .build_db(HashMap::from([(capped_live.clone(), capped_fs)]))
            .await
            .unwrap();

        let preserved = manager
            .get_entry(&gone_tombstone)
            .await
            .unwrap()
            .expect("tombstone must survive build_db with no fs entry");
        assert!(preserved.is_removed());
        assert_eq!(preserved.version.get(&local_id), Some(&3));

        assert!(
            manager.get_entry(&missing_live).await.unwrap().is_none(),
            "a live row whose file is missing must be hard-deleted so peers re-send the file"
        );

        let capped = manager
            .get_entry(&capped_live)
            .await
            .unwrap()
            .expect("counter-exhausted row must survive reconciliation");
        assert!(!capped.is_removed());
        assert_eq!(
            capped.hash.as_deref(),
            Some("old"),
            "exhausted row must keep its old hash"
        );
        assert_eq!(
            capped.version.get(&local_id),
            Some(&(crate::domain::MAX_TRUSTED_COUNTER - 1)),
            "exhausted row must not bump"
        );

        let data = manager.get_handshake_data().await.unwrap();
        assert!(!data.entries.contains_key(&missing_live));
        assert!(data.entries.contains_key(&gone_tombstone));
    }

    /// If a previously-tombstoned file is restored on disk
    /// (e.g. user pastes it back) before the next startup scan, the
    /// existing hash-mismatch branch replaces the tombstone with the
    /// live entry and bumps the local counter so the resurrection
    /// dominates the tombstone for any peer that still holds it.
    #[tokio::test]
    async fn build_db_resurrects_file_over_tombstone_when_present() {
        let (_env, _temp_dir, sync_dir, manager) = setup().await;
        let sync_root = add_sync_dir(&manager, &sync_dir).await;
        let local_id = manager.state.local_id();
        let name = dir_relative(&sync_root, "restored.txt");

        let mut tombstone = EntryInfo {
            name: name.clone(),
            kind: EntryKind::File,
            hash: None,
            version: HashMap::from([(local_id, 1)]),
            deleted: false,
        };
        tombstone.mark_removed();
        manager.insert_entry(tombstone).await.unwrap();

        let live = EntryInfo {
            name: name.clone(),
            kind: EntryKind::File,
            hash: Some("live-again".into()),
            version: HashMap::from([(local_id, 0)]),
            deleted: false,
        };
        manager
            .build_db(HashMap::from([(name.clone(), live)]))
            .await
            .unwrap();

        let stored = manager.get_entry(&name).await.unwrap().unwrap();
        assert_eq!(stored.hash.as_deref(), Some("live-again"));
        assert!(!stored.is_removed());
        assert_eq!(stored.version.get(&local_id), Some(&2));
    }

    #[tokio::test]
    async fn build_db_resurrects_directory_over_tombstone_when_present() {
        let (_env, _temp_dir, sync_dir, manager) = setup().await;
        let sync_root = add_sync_dir(&manager, &sync_dir).await;
        let local_id = manager.state.local_id();
        let name = dir_relative(&sync_root, "restored-dir");

        let mut tombstone = EntryInfo {
            name: name.clone(),
            kind: EntryKind::Directory,
            hash: None,
            version: HashMap::from([(local_id, 1)]),
            deleted: false,
        };
        tombstone.mark_removed();
        manager.insert_entry(tombstone).await.unwrap();

        let live_dir = EntryInfo {
            name: name.clone(),
            kind: EntryKind::Directory,
            hash: None,
            version: HashMap::from([(local_id, 0)]),
            deleted: false,
        };
        manager
            .build_db(HashMap::from([(name.clone(), live_dir)]))
            .await
            .unwrap();

        let stored = manager.get_entry(&name).await.unwrap().unwrap();
        assert_eq!(stored.kind, EntryKind::Directory);
        assert_eq!(stored.hash, None);
        assert!(!stored.is_removed());
        assert_eq!(stored.version.get(&local_id), Some(&2));
    }

    /// Tombstones must reach peers via the handshake entry
    /// list so a late-joining or recently-online peer learns the delete
    /// and removes its own live copy.
    #[tokio::test]
    async fn get_handshake_data_includes_tombstones() {
        let (_env, _temp_dir, sync_dir, manager) = setup().await;
        let sync_root = add_sync_dir(&manager, &sync_dir).await;
        let local_id = manager.state.local_id();
        let name = dir_relative(&sync_root, "deleted.txt");

        manager
            .insert_entry(EntryInfo {
                name: name.clone(),
                kind: EntryKind::File,
                hash: Some("was-live".into()),
                version: HashMap::from([(local_id, 1)]),
                deleted: false,
            })
            .await
            .unwrap();
        manager.remove_entry(&name).await.unwrap();

        let data = manager.get_handshake_data().await.unwrap();
        let advertised = data
            .entries
            .get(&name)
            .expect("tombstone must be advertised");
        assert!(advertised.is_removed());
    }

    #[tokio::test]
    async fn insert_peer_tombstone_persists_unknown_and_preserves_trusted_axes() {
        let (_env, _temp_dir, sync_dir, manager) = setup().await;
        let sync_root = add_sync_dir(&manager, &sync_dir).await;
        let local_id = manager.state.local_id();
        let peer_id = Uuid::new_v4();

        let unknown_name = dir_relative(&sync_root, "unknown-delete.txt");
        let mut unknown = EntryInfo {
            name: unknown_name.clone(),
            kind: EntryKind::File,
            hash: None,
            version: HashMap::from([(peer_id, 4)]),
            deleted: false,
        };
        unknown.mark_removed();

        let stored_unknown = manager
            .insert_peer_tombstone(peer_id, unknown)
            .await
            .unwrap()
            .expect("unknown peer tombstone must persist");
        assert!(stored_unknown.is_removed());
        assert_eq!(stored_unknown.version.get(&peer_id), Some(&4));
        assert_eq!(stored_unknown.version.get(&local_id), Some(&0));

        let existing_name = dir_relative(&sync_root, "existing-delete.txt");
        manager
            .insert_entry(EntryInfo {
                name: existing_name.clone(),
                kind: EntryKind::File,
                hash: Some("local-live".into()),
                version: HashMap::from([(local_id, 5), (peer_id, 2)]),
                deleted: false,
            })
            .await
            .unwrap();

        let mut existing_tombstone = EntryInfo {
            name: existing_name,
            kind: EntryKind::File,
            hash: None,
            version: HashMap::from([(peer_id, 7)]),
            deleted: false,
        };
        existing_tombstone.mark_removed();

        let stored_existing = manager
            .insert_peer_tombstone(peer_id, existing_tombstone)
            .await
            .unwrap()
            .expect("existing peer tombstone must persist");
        assert!(stored_existing.is_removed());
        assert_eq!(stored_existing.version.get(&local_id), Some(&5));
        assert_eq!(stored_existing.version.get(&peer_id), Some(&7));
    }

    #[tokio::test]
    async fn get_handshake_data_excludes_stale_git_entries() {
        let (_env, _temp_dir, sync_dir, manager) = setup().await;
        let sync_root = add_sync_dir(&manager, &sync_dir).await;
        let peer_id = Uuid::new_v4();
        let git_name: RelativePath = format!("{}/.git/config", &*sync_root).into();
        let normal_name: RelativePath = format!("{}/notes.txt", &*sync_root).into();

        manager
            .insert_entry(entry(git_name.clone(), Some("git-hash"), peer_id))
            .await
            .unwrap();
        manager
            .insert_entry(entry(normal_name.clone(), Some("notes-hash"), peer_id))
            .await
            .unwrap();

        let data = manager.get_handshake_data().await.unwrap();

        assert!(!data.entries.contains_key(&git_name));
        assert!(data.entries.contains_key(&normal_name));
    }

    /// Build a `StagedTransfer` for entry_manager tests. Keeps the
    /// staging directory under the test's own home so the per-test
    /// TempDir cleans it up if `Drop` ever misses (it shouldn't).
    async fn build_staged_transfer(home: &std::path::Path, contents: &[u8]) -> StagedTransfer {
        let root = home.join(format!(".em-staging-{}", Uuid::new_v4()));
        tokio::fs::create_dir_all(&root).await.unwrap();
        let path = root.join("payload.bin");
        tokio::fs::write(&path, contents).await.unwrap();
        StagedTransfer::new(path, root)
    }

    #[tokio::test]
    async fn copy_staging_to_target_via_temp_replaces_target_after_full_copy() {
        let env = crate::utils::test_support::test_env().await;
        let parent = env.home_path().join("sync");
        tokio::fs::create_dir_all(&parent).await.unwrap();
        let staging = env.home_path().join("staging.bin");
        let target = parent.join("payload.bin");
        tokio::fs::write(&staging, b"new bytes").await.unwrap();
        tokio::fs::write(&target, b"old bytes").await.unwrap();

        EntryManager::<SqliteDb>::copy_staging_to_target_via_temp(&staging, &target)
            .await
            .unwrap();

        assert_eq!(tokio::fs::read(&target).await.unwrap(), b"new bytes");
        assert!(
            staging.exists(),
            "cross-device fallback copies from staging; StagedTransfer drop cleans it"
        );
    }

    #[tokio::test]
    async fn copy_staging_to_target_via_temp_preserves_target_on_copy_failure() {
        let env = crate::utils::test_support::test_env().await;
        let parent = env.home_path().join("sync");
        tokio::fs::create_dir_all(&parent).await.unwrap();
        let staging = env.home_path().join("missing-staging.bin");
        let target = parent.join("payload.bin");
        tokio::fs::write(&target, b"old bytes").await.unwrap();

        EntryManager::<SqliteDb>::copy_staging_to_target_via_temp(&staging, &target)
            .await
            .expect_err("missing staging source must fail");

        assert_eq!(tokio::fs::read(&target).await.unwrap(), b"old bytes");
        let leaked_temp = std::fs::read_dir(&parent).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".synche-transfer-")
        });
        assert!(!leaked_temp, "failed temp copy must be cleaned up");
    }

    /// Metadata is persisted only after the staged file
    /// has moved into `home_path`. If the move fails, the DB is still
    /// untouched. Here there was no prior row, so no row should appear.
    #[tokio::test]
    async fn commit_leaves_db_unchanged_when_rename_fails_no_prior_row() {
        let (env, _temp_dir, sync_dir, manager) = setup().await;
        let sync_root = add_sync_dir(&manager, &sync_dir).await;
        let peer = Uuid::new_v4();
        let name = dir_relative(&sync_root, "sub/blocked.txt");

        // Force rename failure past every gate: make the entry's parent
        // component an existing file, so the commit's create_dir_all of
        // the parent fails after the pre-rename guards have passed.
        let parent_file = dir_relative(&sync_root, "sub").to_canonical(env.state.home_path());
        tokio::fs::create_dir_all(parent_file.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&parent_file, b"not a directory")
            .await
            .unwrap();

        let peer_entry = EntryInfo {
            name: name.clone(),
            kind: EntryKind::File,
            hash: Some("peer".into()),
            version: HashMap::from([(peer, 1)]),
            deleted: false,
        };
        let staging = build_staged_transfer(env.home_path(), b"payload").await;

        manager
            .commit_staged_transfer(peer, peer_entry, staging)
            .await
            .expect_err("commit with a file blocking the parent must fail");

        assert!(
            manager.get_entry(&name).await.unwrap().is_none(),
            "DB row must remain absent after rename failure when no prior row existed"
        );
    }

    /// When a row already exists and the file move fails,
    /// the previous row remains untouched because the new metadata has
    /// not been written yet.
    #[tokio::test]
    async fn commit_preserves_prior_db_row_when_rename_fails() {
        let (env, _temp_dir, sync_dir, manager) = setup().await;
        let sync_root = add_sync_dir(&manager, &sync_dir).await;
        let local_id = env.state.local_id();
        let peer = Uuid::new_v4();
        let name = dir_relative(&sync_root, "sub/preserved.txt");

        // local_axis = 0 so the peer vector can cleanly dominate and
        // reach the Apply branch via KeepOther — otherwise compare
        // returns Conflict and the deterministic tiebreak may
        // short-circuit the test.
        let prior = EntryInfo {
            name: name.clone(),
            kind: EntryKind::File,
            hash: Some("local-prior".into()),
            version: HashMap::from([(local_id, 0), (peer, 2)]),
            deleted: false,
        };
        manager.insert_entry(prior.clone()).await.unwrap();

        // Force rename failure (same trick as above): make the entry's
        // parent component an existing file so the commit's
        // create_dir_all of the parent fails after the pre-rename
        // guards have passed.
        let parent_file = dir_relative(&sync_root, "sub").to_canonical(env.state.home_path());
        tokio::fs::create_dir_all(parent_file.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&parent_file, b"not a directory")
            .await
            .unwrap();

        let peer_entry = EntryInfo {
            name: name.clone(),
            kind: EntryKind::File,
            hash: Some("peer-new".into()),
            version: HashMap::from([(peer, 5)]),
            deleted: false,
        };
        let staging = build_staged_transfer(env.home_path(), b"payload").await;

        manager
            .commit_staged_transfer(peer, peer_entry, staging)
            .await
            .expect_err("commit with a file blocking the parent must fail");

        let restored = manager
            .get_entry(&name)
            .await
            .unwrap()
            .expect("prior row must be restored after rename failure");
        assert_eq!(restored.hash.as_deref(), Some("local-prior"));
        assert_eq!(restored.version.get(&local_id), Some(&0));
        assert_eq!(restored.version.get(&peer), Some(&2));
    }

    #[tokio::test]
    async fn commit_drops_transfer_under_removed_ancestor_directory() {
        let (env, _temp_dir, sync_dir, manager) = setup().await;
        let sync_root = add_sync_dir(&manager, &sync_dir).await;
        let local_id = env.state.local_id();
        let peer = Uuid::new_v4();
        let dir_name = dir_relative(&sync_root, "deleted");
        let child_name = dir_relative(&sync_root, "deleted/late-child.txt");
        let payload = b"stale child bytes";

        let mut dir_tombstone = EntryInfo {
            name: dir_name,
            kind: EntryKind::Directory,
            hash: None,
            version: HashMap::from([(local_id, 1)]),
            deleted: false,
        };
        dir_tombstone.mark_removed();
        manager.insert_entry(dir_tombstone).await.unwrap();

        let staging = build_staged_transfer(env.home_path(), payload).await;
        let peer_entry = EntryInfo {
            name: child_name.clone(),
            kind: EntryKind::File,
            hash: Some("peer-child".into()),
            version: HashMap::from([(peer, 9)]),
            deleted: false,
        };

        let outcome = manager
            .commit_staged_transfer(peer, peer_entry, staging)
            .await
            .unwrap();

        assert!(matches!(
            outcome,
            CommitOutcome::Dropped("ancestor directory tombstoned")
        ));
        assert!(
            manager.get_entry(&child_name).await.unwrap().is_none(),
            "transfer under a removed directory must not persist metadata"
        );
        assert!(
            !child_name.to_canonical(env.state.home_path()).exists(),
            "transfer under a removed directory must not recreate the subtree"
        );
    }

    #[tokio::test]
    async fn commit_drops_tombstone_transfer_without_touching_disk_or_db() {
        let (env, _temp_dir, sync_dir, manager) = setup().await;
        let sync_root = add_sync_dir(&manager, &sync_dir).await;
        let local_id = env.state.local_id();
        let peer = Uuid::new_v4();
        let name = dir_relative(&sync_root, "payload.bin");
        let target = name.to_canonical(env.state.home_path());
        tokio::fs::create_dir_all(target.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&target, b"local bytes").await.unwrap();

        let prior = EntryInfo {
            name: name.clone(),
            kind: EntryKind::File,
            hash: Some("local-hash".into()),
            version: HashMap::from([(local_id, 1)]),
            deleted: false,
        };
        manager.insert_entry(prior.clone()).await.unwrap();

        let staging = build_staged_transfer(env.home_path(), b"tombstone bytes").await;
        let staging_root = staging.path().unwrap().parent().unwrap().to_path_buf();
        let mut peer_tombstone = EntryInfo {
            name: name.clone(),
            kind: EntryKind::File,
            hash: None,
            version: HashMap::from([(peer, 3)]),
            deleted: false,
        };
        peer_tombstone.mark_removed();

        let outcome = manager
            .commit_staged_transfer(peer, peer_tombstone, staging)
            .await
            .unwrap();

        assert!(matches!(
            outcome,
            CommitOutcome::Dropped("invalid transfer entry")
        ));
        assert_eq!(tokio::fs::read(&target).await.unwrap(), b"local bytes");
        let stored = manager.get_entry(&name).await.unwrap().unwrap();
        assert!(!stored.is_removed());
        assert_eq!(stored.hash.as_deref(), Some("local-hash"));
        assert!(
            !staging_root.exists(),
            "invalid Transfer staging dir must be cleaned up on drop"
        );
    }

    #[tokio::test]
    async fn commit_moves_staged_bytes_before_final_metadata_persist() {
        let env = crate::utils::test_support::test_env_with_dirs(&["sync"]).await;
        let db = FailingInsertDb::new();
        db.fail_inserts();
        let manager = EntryManager::new(db, env.state.clone());
        let peer = Uuid::new_v4();
        let name: RelativePath = "sync/persist-fails-after-move.txt".into();
        let payload = b"bytes already moved";
        let staging = build_staged_transfer(env.home_path(), payload).await;
        let peer_entry = EntryInfo {
            name: name.clone(),
            kind: EntryKind::File,
            hash: Some("peer-hash".into()),
            version: HashMap::from([(peer, 1)]),
            deleted: false,
        };

        manager
            .commit_staged_transfer(peer, peer_entry, staging)
            .await
            .expect_err("injected DB insert failure must surface");

        let target = env.home_path().join(&*name);
        assert_eq!(
            tokio::fs::read(&target).await.unwrap(),
            payload,
            "staged bytes must move before final metadata persistence"
        );
        assert!(
            manager.get_entry(&name).await.unwrap().is_none(),
            "failed final metadata persistence must not leave a DB row"
        );
    }

    #[tokio::test]
    async fn list_conflicts_returns_live_conflict_copies_only() {
        let (_env, _temp, sync_dir, manager) = setup().await;
        let sync_rel = add_sync_dir(&manager, &sync_dir).await;
        let device = manager.state.local_id();

        // A live conflict copy — surfaced.
        let conflict_name = RelativePath::conflict_file_name("img", "jpg", 1, device, "a1b2c3d4");
        let conflict_rel: RelativePath = format!("{sync_rel}/{conflict_name}").into();
        fs::write(
            conflict_rel.to_canonical(manager.state.home_path()),
            b"copy",
        )
        .unwrap();
        manager
            .insert_entry(entry(conflict_rel.clone(), Some("h1"), device))
            .await
            .unwrap();

        // A normal (non-conflict) file — excluded.
        let normal_rel: RelativePath = format!("{sync_rel}/img.jpg").into();
        manager
            .insert_entry(entry(normal_rel, Some("h2"), device))
            .await
            .unwrap();

        // A tombstoned conflict copy — excluded.
        let gone_name = RelativePath::conflict_file_name("gone", "txt", 2, device, "deadbeef");
        let gone_rel: RelativePath = format!("{sync_rel}/{gone_name}").into();
        let mut tomb = entry(gone_rel, Some("h3"), device);
        tomb.mark_removed();
        manager.insert_entry(tomb).await.unwrap();

        let conflicts = manager.list_conflicts().await.unwrap();

        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].conflict_path, conflict_rel);
        assert_eq!(
            conflicts[0].original_path,
            format!("{sync_rel}/img.jpg").into()
        );
        assert_eq!(conflicts[0].dir, sync_rel);
    }

    #[tokio::test]
    async fn resolve_conflict_keep_mine_removes_copy_and_tombstones() {
        let (_env, _temp, sync_dir, manager) = setup().await;
        let sync_rel = add_sync_dir(&manager, &sync_dir).await;
        let device = manager.state.local_id();

        let conflict_name = RelativePath::conflict_file_name("img", "jpg", 1, device, "a1b2c3d4");
        let conflict_rel: RelativePath = format!("{sync_rel}/{conflict_name}").into();
        let conflict_abs = conflict_rel.to_canonical(manager.state.home_path());
        fs::write(&conflict_abs, b"copy").unwrap();
        manager
            .insert_entry(entry(conflict_rel.clone(), Some("h1"), device))
            .await
            .unwrap();

        let broadcast = manager
            .resolve_conflict(&conflict_rel, ResolveAction::KeepMine)
            .await
            .unwrap();

        assert!(!conflict_abs.exists(), "conflict copy must be removed");
        assert_eq!(broadcast.len(), 1);
        assert!(broadcast[0].is_removed());
        assert_eq!(broadcast[0].name, conflict_rel);

        let stored = manager.get_entry(&conflict_rel).await.unwrap().unwrap();
        assert!(stored.is_removed(), "conflict entry must be tombstoned");
    }

    #[tokio::test]
    async fn resolve_conflict_keep_theirs_overwrites_original_and_tombstones_copy() {
        let (_env, _temp, sync_dir, manager) = setup().await;
        let sync_rel = add_sync_dir(&manager, &sync_dir).await;
        let device = manager.state.local_id();

        // Original (current winner) on disk + entry.
        let original_rel: RelativePath = format!("{sync_rel}/img.jpg").into();
        let original_abs = original_rel.to_canonical(manager.state.home_path());
        fs::write(&original_abs, b"winner").unwrap();
        let original_hash = compute_hash(&original_abs).await.unwrap();
        manager
            .insert_entry(entry(
                original_rel.clone(),
                Some(original_hash.as_str()),
                device,
            ))
            .await
            .unwrap();

        // Divergent conflict copy on disk + entry.
        let conflict_name = RelativePath::conflict_file_name("img", "jpg", 1, device, "a1b2c3d4");
        let conflict_rel: RelativePath = format!("{sync_rel}/{conflict_name}").into();
        let conflict_abs = conflict_rel.to_canonical(manager.state.home_path());
        fs::write(&conflict_abs, b"divergent copy").unwrap();
        manager
            .insert_entry(entry(conflict_rel.clone(), Some("hcopy"), device))
            .await
            .unwrap();

        let broadcast = manager
            .resolve_conflict(&conflict_rel, ResolveAction::KeepTheirs)
            .await
            .unwrap();

        assert_eq!(
            fs::read(&original_abs).unwrap(),
            b"divergent copy",
            "original must adopt the copy's bytes"
        );
        assert!(!conflict_abs.exists(), "conflict copy must be removed");

        assert_eq!(broadcast.len(), 2);
        assert_eq!(broadcast[0].name, original_rel);
        assert!(!broadcast[0].is_removed());
        assert_eq!(broadcast[1].name, conflict_rel);
        assert!(broadcast[1].is_removed());

        let stored_orig = manager.get_entry(&original_rel).await.unwrap().unwrap();
        assert!(!stored_orig.is_removed());
        assert!(stored_orig.hash.is_some());
        assert_ne!(
            stored_orig.hash.as_deref(),
            Some(original_hash.as_str()),
            "original hash must change to the copy's content hash"
        );
    }

    #[tokio::test]
    async fn resolve_conflict_rejects_non_conflict_path() {
        let (_env, _temp, sync_dir, manager) = setup().await;
        let sync_rel = add_sync_dir(&manager, &sync_dir).await;

        let normal: RelativePath = format!("{sync_rel}/img.jpg").into();
        let err = manager
            .resolve_conflict(&normal, ResolveAction::KeepMine)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[tokio::test]
    async fn resolve_conflict_missing_entry_is_not_found() {
        let (_env, _temp, sync_dir, manager) = setup().await;
        let sync_rel = add_sync_dir(&manager, &sync_dir).await;
        let device = manager.state.local_id();

        let conflict_name = RelativePath::conflict_file_name("img", "jpg", 1, device, "a1b2c3d4");
        let conflict_rel: RelativePath = format!("{sync_rel}/{conflict_name}").into();

        let err = manager
            .resolve_conflict(&conflict_rel, ResolveAction::KeepMine)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }
}
