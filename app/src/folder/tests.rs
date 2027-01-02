use super::actor::FolderActor;
use super::apply::BatchState;
use super::commit::{self, Displaced};
use super::ignore::{ChainCache, IgnoreRules};
use super::marker::{self, OfferCheck, StartDecision};
use super::needs::{self, TrackedNeed};
use super::serve;
use super::walk::{Scope, WalkInput, run_walk};
use super::{
    ApiCommand, FolderCtx, FolderMsg, FolderOptions, FolderRegistry, FolderSpec, ResolveAction,
    SpawnArgs,
};
use crate::git::{GitCapability, RepoKind};
use crate::identity::{DeviceKey, NoWhois, TrustStore, now_unix_ms};
use crate::model::{
    DeviceId, FileInfo, FolderId, Kind, MAX_AXES, ReplicaId, ReplicaRecord, Version,
};
use crate::net::messages::IndexBatch;
use crate::store::VerifiedRecord;
use crate::store::{FileWrite, Store, StoreLimits};
use crate::util::hash::{ContentHash, compute_hash_blocking};
use crate::util::paths::RelativePath;
use ed25519_dalek::SigningKey;
use std::path::PathBuf;
use std::sync::Arc;
use tempfile::TempDir;
use tokio::sync::mpsc;

const FOLDER: FolderId = 0xA1CE_u128;
const LOCAL_SECRET: [u8; 32] = [0x11; 32];
const PEER_SECRET: [u8; 32] = [0x42; 32];

struct Env {
    _dirs: TempDir,
    root: PathBuf,
    store: Arc<Store>,
    device: DeviceId,
    actor: FolderActor,
    peer: DeviceId,
    peer_replica: ReplicaId,
    local_replica: ReplicaId,
}

fn hash(content: &[u8]) -> ContentHash {
    let mut hasher = blake3::Hasher::new();
    hasher.update(content);
    *hasher.finalize().as_bytes()
}

fn spec(name: &str, ignore_patterns: Vec<String>) -> FolderSpec {
    FolderSpec {
        folder_id: FOLDER,
        name: name.to_string(),
        ignore_patterns,
    }
}

async fn new_env(name: &str, adopt: bool, ignore_patterns: Vec<String>) -> Env {
    let dirs = TempDir::new().expect("temp dir");
    let root = dirs.path().join("folder");
    let data_dir = dirs.path().join("data");
    let config_dir = dirs.path().join("config");
    tokio::fs::create_dir_all(&root).await.expect("root");
    tokio::fs::create_dir_all(&data_dir)
        .await
        .expect("data dir");
    tokio::fs::create_dir_all(&config_dir)
        .await
        .expect("config dir");
    let home = dirs.path().join("home");
    tokio::fs::write(
        config_dir.join("config.toml"),
        format!("home_path = \"{}\"\n", home.display()),
    )
    .await
    .expect("seed config");
    let key = DeviceKey::from_secret(LOCAL_SECRET);
    let device = key.id();
    let store = Arc::new(
        Store::open(
            &data_dir,
            device,
            Arc::new(key.clone()),
            now_unix_ms(),
            StoreLimits::default(),
        )
        .await
        .expect("store"),
    );
    let load = crate::config::load(&config_dir).await.expect("config load");
    let trust: Arc<TrustStore> = TrustStore::new(
        load.doc,
        config_dir,
        device,
        store.clone(),
        Arc::new(NoWhois) as Arc<dyn crate::identity::TailscaleWhois>,
    );
    let peer_signing = SigningKey::from_bytes(&PEER_SECRET);
    let peer = DeviceId::from_bytes(peer_signing.verifying_key().to_bytes());
    let peer_verified =
        VerifiedRecord::verify(ReplicaRecord::sign(&peer_signing, [9u8; 16])).expect("record");
    let peer_replica = peer_verified.replica_id();
    store
        .insert_records(&[peer_verified])
        .await
        .expect("seed peer record");
    trust.pair(peer, "peer").await.expect("pair");
    let ctx = FolderCtx::new(spec(name, ignore_patterns), root.clone());
    let (msgs, _rx) = mpsc::channel::<FolderMsg>(64);
    let holdoff = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let options = FolderOptions {
        start_watcher: false,
        holdoff,
        ..FolderOptions::default()
    };
    let args = SpawnArgs {
        spec: ctx.spec.clone(),
        root: root.clone(),
        store: store.clone(),
        device,
        trust: trust.clone(),
        registry: FolderRegistry::new(),
        options,
        mailbox: 64,
    };
    let mut actor = FolderActor::new(ctx, args, msgs);
    if adopt {
        actor.adopt_folder(1).await.expect("adopt");
        actor.state = super::FolderStateKind::Active;
    }
    let _ = store
        .author_counter(now_unix_ms())
        .await
        .expect("own replica");
    let local_replica = store.replica().await.expect("own replica");
    let _ = &trust;
    Env {
        _dirs: dirs,
        root,
        store,
        device,
        actor,
        peer,
        peer_replica,
        local_replica,
    }
}

struct Fields {
    size: u64,
    mtime_ns: i64,
    executable: bool,
    hash: Option<ContentHash>,
    deleted: bool,
}

impl Env {
    fn abs(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }

    fn wall_now(&self) -> i64 {
        now_unix_ms()
    }

    fn file(
        &self,
        path: &str,
        kind: Kind,
        f: Fields,
        version: Version,
        modified_by: DeviceId,
    ) -> FileInfo {
        FileInfo {
            path: RelativePath::try_new(path).expect("path"),
            kind,
            size: f.size,
            mtime_ns: f.mtime_ns,
            executable: f.executable,
            hash: f.hash,
            symlink_target: None,
            deleted: f.deleted,
            version,
            modified_by,
            seq: 0,
        }
    }

    async fn put_row(
        &mut self,
        file: FileInfo,
        sig: Option<crate::util::hash::FileSignature>,
        ignored: bool,
    ) {
        let seq = self.actor.alloc_seqs(1)[0];
        let now_ms = self.wall_now();
        let mut tx = self.store.begin_folder_tx(FOLDER).await.expect("tx");
        tx.put_files(
            &[FileWrite {
                file: file.clone(),
                local_sig: sig,
                ignored: Some(ignored),
            }],
            &[seq],
            now_ms,
        )
        .await
        .expect("put row");
        tx.commit().await.expect("commit row");
    }

    async fn seed_file(
        &mut self,
        path: &str,
        content: &[u8],
        version: Version,
        author: DeviceId,
        mtime_ns: i64,
        executable: bool,
    ) -> FileInfo {
        let abs = self.abs(path);
        if let Some(parent) = abs.parent() {
            tokio::fs::create_dir_all(parent).await.expect("parent");
        }
        std::fs::write(&abs, content).expect("write file");
        super::sys::set_mtime(&abs, mtime_ns).expect("set mtime");
        let hashed = compute_hash_blocking(&abs).expect("hash");
        let sig = super::sys::lstat(&abs).expect("stat").sig();
        let file = self.file(
            path,
            Kind::File,
            Fields {
                size: content.len() as u64,
                mtime_ns,
                executable,
                hash: Some(hashed.hash),
                deleted: false,
            },
            version,
            author,
        );
        self.put_row(file.clone(), Some(sig), false).await;
        file
    }

    async fn seed_dir_row(&mut self, path: &str, version: Version, author: DeviceId) -> FileInfo {
        let abs = self.abs(path);
        tokio::fs::create_dir_all(&abs).await.expect("mkdir");
        let sig = super::sys::lstat(&abs).expect("stat").sig();
        let file = self.file(
            path,
            Kind::Dir,
            Fields {
                size: 0,
                mtime_ns: 0,
                executable: false,
                hash: None,
                deleted: false,
            },
            version,
            author,
        );
        self.put_row(file.clone(), Some(sig), false).await;
        file
    }

    async fn set_flags(
        &mut self,
        restore_pending: bool,
        root_dev: Option<u64>,
        generation: Option<u64>,
        index_id: Option<u64>,
    ) {
        let mut tx = self.store.begin_folder_tx(FOLDER).await.expect("tx");
        tx.set_folder_flags(restore_pending, root_dev, generation, index_id)
            .await
            .expect("flags");
        tx.commit().await.expect("commit flags");
    }

    async fn row(&self) -> crate::store::FolderRow {
        self.store
            .folder_row(FOLDER)
            .await
            .expect("folder row")
            .expect("row present")
    }

    async fn apply_batch(&mut self, files: Vec<FileInfo>) -> usize {
        let epoch = self.actor.ctx.status().epoch;
        let index_id = self.row().await.index_id;
        let last_seq = files.iter().map(|f| f.seq).max().unwrap_or(0);
        let batch = IndexBatch {
            folder_id: FOLDER,
            index_id,
            files,
            last_seq,
            epoch,
        };
        self.actor.apply_batch(self.peer, batch).await.violations
    }

    fn peer_version(&self, counter: u64) -> Version {
        Version::from_pairs(vec![(self.peer_replica, counter)])
    }

    fn local_version(&self, counter: u64) -> Version {
        Version::from_pairs(vec![(self.local_replica, counter)])
    }

    async fn stored_file(&self, path: &str) -> Option<FileInfo> {
        self.store
            .get_file(FOLDER, &RelativePath::try_new(path).expect("path"))
            .await
            .expect("get file")
            .map(|row| row.file)
    }

    async fn stored_sig(&self, path: &str) -> Option<crate::util::hash::FileSignature> {
        self.store
            .get_file(FOLDER, &RelativePath::try_new(path).expect("path"))
            .await
            .expect("get file")
            .and_then(|row| row.local_sig)
    }

    fn disk_bytes(&self, path: &str) -> Vec<u8> {
        std::fs::read(self.abs(path)).expect("read disk file")
    }

    fn need_state(&self, path: &str) -> Option<String> {
        self.actor
            .needs
            .get(&RelativePath::try_new(path).expect("path"))
            .map(|tracked| tracked.row.state.clone())
    }

    async fn settle(&mut self) {
        self.actor.run_scan(None).await;
    }

    fn put_pull_need(&mut self, path: &str, target: FileInfo) {
        let row = needs::new_row(
            RelativePath::try_new(path).expect("path"),
            needs::STATE_PULL,
            target,
            None,
            self.wall_now(),
        );
        self.actor.needs.insert(TrackedNeed::from_row(row));
    }
}

const T5_ROWS: &[&str] = &[
    "source precedence",
    "config pattern device-only",
    "git metadata paths stay synced",
    "permanent exclusions",
    "conflict copy follows origin",
    "a worktreeinclude rescues gitignored paths",
    "worktreeinclude does not override syncheignore or config patterns",
    "a nested repository uses its own worktreeinclude",
    "ignore files above the folder root are not applied",
    "repo exclude and linked worktree apply",
    #[cfg(unix)]
    "symlinked ignore file outside the root is refused",
    "submodules stay boundaries, worktrees of the folder repo sync",
    "a local-only worktree is excluded from the walk",
    "a worktree .git file is never synced",
    "reserved names in any spelling are never synced",
    "a separate git directory and a worktree folder root stay synced",
];

#[tokio::test]
async fn t5_ignore_composition() {
    for name in T5_ROWS {
        run_t5_row(name);
    }
}

fn run_t5_row(name: &str) {
    let dirs = TempDir::new().expect("temp dir");
    let root = dirs.path().to_path_buf();
    let write = |rel: &str, text: &str| {
        let abs = root.join(rel);
        if let Some(parent) = abs.parent() {
            std::fs::create_dir_all(parent).expect("parent");
        }
        std::fs::write(abs, text).expect("write ignore file");
    };
    let decide = |rules: &IgnoreRules, rel: &str, is_dir: bool| {
        let mut cache = ChainCache::new();
        rules.decide(
            &root,
            &RelativePath::try_new(rel).expect("path"),
            is_dir,
            &mut cache,
        )
    };
    let ignored =
        |rules: &IgnoreRules, rel: &str, is_dir: bool| decide(rules, rel, is_dir).is_ignored();
    match name {
        "source precedence" => {
            write(".gitignore", "secret.txt\nbuild/\n!keep.log\n");
            write(".syncheignore", "!secret.txt\n");
            let rules = IgnoreRules::new(vec!["*.log".to_string()]);
            assert!(
                !ignored(&rules, "secret.txt", false),
                ".syncheignore negation must override .gitignore"
            );
            assert!(
                ignored(&rules, "notes.log", false),
                "config patterns must apply above .gitignore"
            );
            assert!(
                ignored(&rules, "build", true),
                ".gitignore still applies where .syncheignore and config are silent"
            );
            let plain = IgnoreRules::new(vec![]);
            assert!(
                !ignored(&plain, "notes.log", false),
                "no config patterns means no config ignore"
            );
        }
        "config pattern device-only" => {
            write(".gitignore", "");
            let with = IgnoreRules::new(vec!["*.tmp".to_string()]);
            let without = IgnoreRules::new(vec![]);
            assert!(
                ignored(&with, "scratch.tmp", false),
                "config pattern must ignore on this device"
            );
            assert!(
                !ignored(&without, "scratch.tmp", false),
                "config patterns must be per-device"
            );
        }
        "git metadata paths stay synced" => {
            write(".gitignore", "target/\n");
            let rules = IgnoreRules::new(vec![]);
            for (rel, is_dir) in [
                (".gitignore", false),
                (".gitattributes", false),
                (".github/workflows/ci.yml", false),
                ("foo.git/config", false),
            ] {
                assert!(!ignored(&rules, rel, is_dir), "{rel:?} must stay synced");
            }
        }
        "permanent exclusions" => {
            let rules = IgnoreRules::new(vec![]);
            assert!(
                ignored(&rules, ".git/config", false),
                ".git component must be excluded"
            );
            assert!(
                ignored(&rules, ".synche/folder.toml", false),
                ".synche must be excluded"
            );
            let bare = root.join("vendor/tool");
            std::fs::create_dir_all(bare.join("objects")).expect("objects");
            std::fs::create_dir_all(bare.join("refs")).expect("refs");
            std::fs::write(bare.join("HEAD"), "ref: refs/heads/main\n").expect("HEAD");
            assert!(
                crate::git::is_bare_repository(&bare),
                "a directory with HEAD, objects and refs is a bare repository"
            );
            assert!(
                !crate::git::is_bare_repository(&root.join("vendor")),
                "plain directories are not bare repositories"
            );
            assert!(
                !ignored(&rules, "vendor/tool/HEAD", false),
                "decide stays silent for bare repositories"
            );
            let head_row = crate::model::FileInfo {
                path: RelativePath::try_new("vendor/tool/HEAD").expect("path"),
                kind: crate::model::Kind::File,
                size: 22,
                mtime_ns: 0,
                executable: false,
                hash: Some(hash(b"ref: refs/heads/main\n")),
                symlink_target: None,
                deleted: false,
                version: Version::from_pairs(vec![(1, 1)]),
                modified_by: DeviceId::from_bytes([1u8; 32]),
                seq: 0,
            };
            let mut live = std::collections::HashMap::new();
            live.insert(
                RelativePath::try_new("vendor/tool/HEAD").expect("path"),
                (head_row, None),
            );
            let output = run_walk(WalkInput {
                root: root.clone(),
                ignore_rules: rules,
                live,
                scopes: vec![Scope::All],
                root_dev: super::sys::lstat(&root).expect("stat").dev,
                local_worktrees: Vec::new().into(),
                kept_ignores: super::ignore::KeptIgnores::default(),
                stop: tokio::sync::watch::channel(false).1,
            });
            assert!(
                output.missing.is_empty(),
                "the bare repository must not tombstone: {:?}",
                output.missing
            );
            assert!(
                output
                    .warnings
                    .iter()
                    .any(|warning| warning.contains("bare repository")),
                "the bare repository must be reported: {:?}",
                output.warnings
            );
        }
        "conflict copy follows origin" => {
            write(".gitignore", "");
            let rules = IgnoreRules::new(vec!["*_CONFLICT_*".to_string()]);
            let origin = RelativePath::try_new("report.txt").expect("path");
            let copy = origin
                .conflict_file_name(
                    1_700_000_000_000,
                    &DeviceId::from_bytes([7u8; 32]),
                    &hash(b"x"),
                    None,
                )
                .expect("copy name");
            assert!(
                !ignored(&rules, copy.as_str(), false),
                "a conflict copy of an unignored origin is not ignored"
            );
            assert!(
                copy.as_str().contains("_CONFLICT_"),
                "the pattern would have matched the copy name"
            );
        }
        "a worktreeinclude rescues gitignored paths" => {
            std::fs::create_dir_all(root.join(".git")).expect("repository");
            write(".gitignore", "secret.txt\nother.txt\nbuild/\n");
            write(".worktreeinclude", "secret.txt\nbuild/\n");
            let rules = IgnoreRules::new(vec![]);
            assert!(
                !ignored(&rules, "secret.txt", false),
                "a gitignored path .worktreeinclude lists must sync"
            );
            assert!(
                ignored(&rules, "other.txt", false),
                "a gitignored path .worktreeinclude does not list stays ignored"
            );
            assert!(
                !ignored(&rules, "build", true),
                "a gitignored directory .worktreeinclude lists must sync"
            );
            assert!(
                !ignored(&rules, "build/cache.txt", false),
                "a file under an included directory must sync"
            );
        }
        "worktreeinclude does not override syncheignore or config patterns" => {
            std::fs::create_dir_all(root.join(".git")).expect("repository");
            write(".gitignore", "");
            write(".syncheignore", "private.txt\n");
            write(".worktreeinclude", "private.txt\nsecret.key\n");
            let rules = IgnoreRules::new(vec!["*.key".to_string()]);
            assert!(
                ignored(&rules, "private.txt", false),
                ".syncheignore must win over .worktreeinclude"
            );
            assert!(
                ignored(&rules, "secret.key", false),
                "config patterns must win over .worktreeinclude"
            );
        }
        "a nested repository uses its own worktreeinclude" => {
            std::fs::create_dir_all(root.join(".git")).expect("repository");
            std::fs::create_dir_all(root.join("sub/.git")).expect("repository");
            write(".gitignore", "secret.env\nsub.env\n");
            write(".worktreeinclude", "sub.env\n");
            write("sub/.worktreeinclude", "secret.env\n");
            let rules = IgnoreRules::new(vec![]);
            assert!(
                !ignored(&rules, "sub/secret.env", false),
                "the nested repository's own .worktreeinclude must rescue its gitignored path"
            );
            assert!(
                ignored(&rules, "sub/sub.env", false),
                "the folder root's .worktreeinclude must not apply inside a nested repository"
            );
        }
        "ignore files above the folder root are not applied" => {
            write(".gitignore", "above.txt\n");
            write(".syncheignore", "above.txt\n");
            let folder = root.join("folder");
            std::fs::create_dir_all(&folder).expect("folder");
            let rules = IgnoreRules::new(vec![]);
            let mut cache = ChainCache::new();
            let decided = rules.decide(
                &folder,
                &RelativePath::try_new("above.txt").expect("path"),
                false,
                &mut cache,
            );
            assert!(
                !decided.is_ignored(),
                "ignore files above a folder outside any repository must not apply"
            );
        }
        "repo exclude and linked worktree apply" => {
            write(".gitignore", "repo.txt\n");
            write(".git/info/exclude", "excluded.txt\n");
            write(".git/worktrees/wt/commondir", "../..\n");
            write(
                "wt/.git",
                &format!("gitdir: {}\n", root.join(".git/worktrees/wt").display()),
            );
            let rules = IgnoreRules::new(vec![]);
            for folder in [root.join("folder"), root.join("wt")] {
                std::fs::create_dir_all(&folder).expect("folder");
                for (rel, expect) in [("excluded.txt", true), ("plain.txt", false)] {
                    let mut cache = ChainCache::new();
                    let decided = rules.decide(
                        &folder,
                        &RelativePath::try_new(rel).expect("path"),
                        false,
                        &mut cache,
                    );
                    assert_eq!(
                        decided.is_ignored(),
                        expect,
                        "{rel} under {} must follow .git/info/exclude",
                        folder.display()
                    );
                }
            }
            let mut cache = ChainCache::new();
            assert!(
                rules
                    .decide(
                        &root.join("folder"),
                        &RelativePath::try_new("repo.txt").expect("path"),
                        false,
                        &mut cache,
                    )
                    .is_ignored(),
                "the repository .gitignore above the folder root applies inside a repo"
            );
        }
        #[cfg(unix)]
        "symlinked ignore file outside the root is refused" => {
            write("outside.txt", "secret.txt\ninroot.txt\n");
            write("folder/real.ignore", "inroot.txt\n");
            let folder = root.join("folder");
            std::os::unix::fs::symlink("../outside.txt", folder.join(".gitignore"))
                .expect("outside link");
            std::os::unix::fs::symlink("real.ignore", folder.join(".syncheignore"))
                .expect("inside link");
            std::fs::create_dir_all(folder.join(".git")).expect("repo marker");
            let rules = IgnoreRules::new(vec![]);
            let mut cache = ChainCache::new();
            let secret = rules.decide(
                &folder,
                &RelativePath::try_new("secret.txt").expect("path"),
                false,
                &mut cache,
            );
            assert!(
                !secret.is_ignored(),
                "a symlinked ignore file leaving the folder must not apply"
            );
            let mut cache = ChainCache::new();
            let inroot = rules.decide(
                &folder,
                &RelativePath::try_new("inroot.txt").expect("path"),
                false,
                &mut cache,
            );
            assert!(inroot.is_ignored(), "an in-folder symlink still applies");
        }
        "submodules stay boundaries, worktrees of the folder repo sync" => {
            std::fs::create_dir_all(root.join(".git")).expect("repository");
            write("main.rs", "main");
            write("wt/.git", "gitdir: ../.git/worktrees/wt\n");
            write("wt/src/lib.rs", "worktree");
            write("foreign/.git", "gitdir: /srv/main/.git/worktrees/foreign\n");
            write("foreign/src/lib.rs", "foreign");
            write("vendor/lib/.git", "gitdir: ../../.git/modules/vendor/lib\n");
            write("vendor/lib/lib.rs", "submodule");
            let rules = IgnoreRules::new(vec![]);
            for (rel, is_dir) in [
                ("foreign", true),
                ("foreign/src/lib.rs", false),
                ("vendor/lib", true),
                ("vendor/lib/lib.rs", false),
            ] {
                assert!(
                    ignored(&rules, rel, is_dir),
                    "{rel:?} lies in a repository boundary"
                );
            }
            for (rel, is_dir) in [
                ("main.rs", false),
                ("wt", true),
                ("wt/src/lib.rs", false),
                ("vendor", true),
                ("gone/a.rs", false),
            ] {
                assert!(!ignored(&rules, rel, is_dir), "{rel:?} must stay synced");
            }
            for (rel, ok) in [
                ("wt/new.rs", true),
                ("foreign/new.rs", false),
                ("vendor/lib/new.rs", false),
            ] {
                assert_eq!(
                    super::commit::check_ancestors(
                        &root,
                        &RelativePath::try_new(rel).expect("path")
                    )
                    .is_ok(),
                    ok,
                    "nothing is written or served through a boundary: {rel}"
                );
            }
            let rows = [
                ("wt", crate::model::Kind::Dir, None),
                ("wt/src", crate::model::Kind::Dir, None),
                (
                    "wt/src/lib.rs",
                    crate::model::Kind::File,
                    Some(hash(b"worktree")),
                ),
                ("foreign", crate::model::Kind::Dir, None),
            ];
            let live: std::collections::HashMap<_, _> = rows
                .into_iter()
                .map(|(rel, kind, hash)| {
                    let path = RelativePath::try_new(rel).expect("path");
                    let row = crate::model::FileInfo {
                        path: path.clone(),
                        kind,
                        size: 0,
                        mtime_ns: 0,
                        executable: false,
                        hash,
                        symlink_target: None,
                        deleted: false,
                        version: Version::from_pairs(vec![(1, 1)]),
                        modified_by: DeviceId::from_bytes([1u8; 32]),
                        seq: 0,
                    };
                    (path, (row, None))
                })
                .collect();
            let output = run_walk(WalkInput {
                root: root.clone(),
                ignore_rules: rules,
                live,
                scopes: vec![Scope::All],
                root_dev: super::sys::lstat(&root).expect("stat").dev,
                local_worktrees: Vec::new().into(),
                kept_ignores: super::ignore::KeptIgnores::default(),
                stop: tokio::sync::watch::channel(false).1,
            });
            assert!(
                output.missing.is_empty(),
                "a new boundary must not tombstone: {:?}",
                output.missing
            );
            let mut flagged: Vec<&str> = output.to_flag.iter().map(RelativePath::as_str).collect();
            flagged.sort();
            assert_eq!(flagged, ["foreign"]);
            let mut authored: Vec<&str> = output
                .pending
                .iter()
                .map(|change| change.path.as_str())
                .collect();
            authored.sort();
            assert_eq!(authored, ["main.rs", "vendor"]);
            let mut repos: Vec<(Option<&str>, RepoKind)> = output
                .repos
                .iter()
                .map(|repo| (repo.path.as_ref().map(RelativePath::as_str), repo.kind))
                .collect();
            repos.sort_by_key(|(path, _)| *path);
            assert_eq!(
                repos,
                [
                    (None, RepoKind::Repository),
                    (Some("foreign"), RepoKind::LinkedWorktree),
                    (Some("vendor/lib"), RepoKind::Submodule),
                    (Some("wt"), RepoKind::LinkedWorktree),
                ]
            );
        }
        "a local-only worktree is excluded from the walk" => {
            std::fs::create_dir_all(root.join(".git")).expect("repository");
            write("wt/.git", "gitdir: ../.git/worktrees/wt\n");
            write("wt/src/lib.rs", "worktree");
            write("plain.txt", "plain");
            let rules = IgnoreRules::new(vec![]);
            let rows = [
                ("wt", crate::model::Kind::Dir, None),
                ("wt/src", crate::model::Kind::Dir, None),
                (
                    "wt/src/lib.rs",
                    crate::model::Kind::File,
                    Some(hash(b"worktree")),
                ),
            ];
            let live: std::collections::HashMap<_, _> = rows
                .into_iter()
                .map(|(rel, kind, hash)| {
                    let path = RelativePath::try_new(rel).expect("path");
                    let row = crate::model::FileInfo {
                        path: path.clone(),
                        kind,
                        size: 0,
                        mtime_ns: 0,
                        executable: false,
                        hash,
                        symlink_target: None,
                        deleted: false,
                        version: Version::from_pairs(vec![(1, 1)]),
                        modified_by: DeviceId::from_bytes([1u8; 32]),
                        seq: 0,
                    };
                    (path, (row, None))
                })
                .collect();
            let output = run_walk(WalkInput {
                root: root.clone(),
                ignore_rules: rules,
                live,
                scopes: vec![Scope::All],
                root_dev: super::sys::lstat(&root).expect("stat").dev,
                local_worktrees: vec![RelativePath::try_new("wt").expect("path")].into(),
                kept_ignores: super::ignore::KeptIgnores::default(),
                stop: tokio::sync::watch::channel(false).1,
            });
            let mut flagged: Vec<&str> = output.to_flag.iter().map(RelativePath::as_str).collect();
            flagged.sort();
            assert_eq!(
                flagged,
                ["wt", "wt/src", "wt/src/lib.rs"],
                "live rows under a local-only worktree are flagged"
            );
            let authored: Vec<&str> = output
                .pending
                .iter()
                .map(|change| change.path.as_str())
                .collect();
            assert_eq!(
                authored,
                ["plain.txt"],
                "nothing under a local-only worktree is authored"
            );
            assert!(output.missing.is_empty(), "no tombstones for local paths");
            assert!(
                output.repos.iter().all(|repo| repo.path.is_none()),
                "a local-only worktree is not recorded as a repository"
            );
        }
        "a worktree .git file is never synced" => {
            let rel = RelativePath::try_new("elsewhere/wt/.git").expect("path");
            assert!(
                super::is_permanently_excluded(&rel),
                "a peer's row for a .git file is excluded even where no worktree exists here"
            );
            assert!(ignored(&IgnoreRules::new(vec![]), rel.as_str(), false));
        }
        "reserved names in any spelling are never synced" => {
            let rules = IgnoreRules::new(vec![]);
            for rel in [
                ".GIT/config",
                "a/.Git/HEAD",
                "a/.g\u{200c}it/HEAD",
                "a/.gi\u{200f}t/HEAD",
                "\u{202a}.git/config",
                ".GIT\u{206f}",
                ".Synche/folder.toml",
                "inner/.synche/folder.toml",
                ".syn\u{feff}che/folder.toml",
                ".\u{17f}ynche/folder.toml",
            ] {
                let path = RelativePath::try_new(rel).expect("path");
                assert!(
                    super::is_permanently_excluded(&path),
                    "{rel:?} resolves to a reserved name on some volumes"
                );
                assert!(ignored(&rules, rel, false), "{rel:?} must never sync");
            }
        }
        "a separate git directory and a worktree folder root stay synced" => {
            write(".git", "gitdir: /srv/main/.git/worktrees/folder\n");
            write("src/a.rs", "a");
            write("tool/.git", "gitdir: /srv/stores/tool.git\n");
            write("tool/b.rs", "b");
            let rules = IgnoreRules::new(vec![]);
            for rel in ["src/a.rs", "tool/b.rs"] {
                assert!(!ignored(&rules, rel, false), "{rel:?} must stay synced");
            }
            for rel in [".git", "tool/.git"] {
                assert!(ignored(&rules, rel, false), "{rel:?} is never synced");
            }
        }
        other => panic!("unknown T5 row: {other}"),
    }
}

fn fld(size: u64, hash: Option<ContentHash>, deleted: bool) -> Fields {
    Fields {
        size,
        mtime_ns: 1_000,
        executable: false,
        hash,
        deleted,
    }
}

fn survives(env: &Env, content: &[u8]) -> bool {
    std::fs::read_dir(&env.root)
        .expect("root listing")
        .filter_map(Result::ok)
        .any(|entry| {
            let path = entry.path();
            path.is_file() && std::fs::read(&path).is_ok_and(|bytes| bytes == content)
        })
}

const T6_ROWS: &[&str] = &[
    "overwrite with stale disk authors first",
    #[cfg(unix)]
    "write under a symlinked ancestor is refused",
    "directory tombstone keeps live children",
    "directory tombstone over ignored children",
    "remote file over a directory fails",
    "tmp sweep keeps matching parts",
    "exchange keeps a changed displaced file",
    "copy name collision gets the next suffix",
    "equal row held while a truncated copy is pulled",
    "keep-theirs refused on ambiguous truncation",
    "holdoff defers a remote overwrite",
    #[cfg(unix)]
    "exec-bit-only change applies in place",
    "displaced content a need wants is parked",
    "changed target commits with an empty sig",
    "case collision detection",
    "touched file with equal content is not re-authored",
    "dominated remote row creates no need",
    #[cfg(unix)]
    "serving requires a matching signature",
    "stale epoch batch records no progress",
    "exchange keeps a same-size rewrite",
    "overwrite parks displaced content a need wants",
    "late pull keeps an unscanned local edit",
    "stale pull target is re-compared before commit",
    "same-size rewrite with a restored mtime is kept by a pull",
    #[cfg(unix)]
    "tombstone through a symlinked ancestor fails",
    "paused folder drops a finished pull",
    "paused folder refuses conflict resolution",
    "keep-theirs refuses when the origin changed on disk",
    "outbound pages a large index without stalling",
    "forward batch waits for a full mailbox",
    "the published state starts from the real index id",
    "hostile rows are counted as violations",
    "commit onto an absent target refuses an appeared file",
    "changed displaced content is kept as a copy or quarantined",
    #[cfg(unix)]
    "symlink loser leaves a copy",
    "local directory winning a conflict writes the merged row",
    #[cfg(unix)]
    "ancestor swapped for a symlink before a pull commit",
    #[cfg(unix)]
    "tombstone through an ancestor swapped for a symlink",
    "tombstone commit keeps a file rewritten after the recheck",
    "directory over a file keeps a file rewritten after the recheck",
    "paused folder drops a remote batch",
    #[cfg(unix)]
    "tmp sweep quarantines displaced content and expires links",
    "failed pull of a replaced need records nothing",
    "move aside failure keeps the replaced content",
    "long nested path tombstone deletes",
    "tombstone rows never match disk content",
    #[cfg(unix)]
    "symlink conflict copy waits for the holdoff",
    "merged copy rewrite keeps the origin behind it",
    "restore recheck treats a missing file as absent",
    "a full version vector is an item error, never a wider row",
    "a batch trusts the stored records without verifying them again",
];

#[tokio::test]
async fn t6_disk_safety() {
    for name in T6_ROWS {
        run_t6_row(name).await;
    }
}

async fn run_t6_row(name: &str) {
    match name {
        "overwrite with stale disk authors first" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                let _ = env
                    .seed_file("doc.txt", b"A", env.peer_version(1), env.peer, 1_000, false)
                    .await;
                std::fs::write(env.abs("doc.txt"), b"BBBB").expect("stale disk edit");
                super::sys::set_mtime(env.abs("doc.txt").as_path(), 2_000_000_000).expect("mtime");
                let remote = env.file(
                    "doc.txt",
                    Kind::File,
                    Fields {
                        size: 5,
                        mtime_ns: 1_000,
                        executable: false,
                        hash: Some(hash(b"CCCCC")),
                        deleted: false,
                    },
                    env.peer_version(2),
                    env.peer,
                );
                env.apply_batch(vec![remote]).await;
                assert_eq!(
                    env.disk_bytes("doc.txt"),
                    b"BBBB".to_vec(),
                    "the unindexed local content must not be silently overwritten"
                );
                let stored = env.stored_file("doc.txt").await.expect("row");
                assert!(
                    stored.version.get(env.local_replica).is_some(),
                    "the local change must be authored on our axis: {:?}",
                    stored.version
                );
                assert_eq!(stored.hash, Some(hash(b"BBBB")));
            })
            .await
        }
        #[cfg(unix)]
        "write under a symlinked ancestor is refused" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                tokio::fs::create_dir_all(env.abs("real"))
                    .await
                    .expect("real");
                std::os::unix::fs::symlink("real", env.abs("link")).expect("symlink");
                let remote = env.file(
                    "link/sub",
                    Kind::Dir,
                    Fields {
                        size: 0,
                        mtime_ns: 0,
                        executable: false,
                        hash: None,
                        deleted: false,
                    },
                    env.peer_version(1),
                    env.peer,
                );
                env.apply_batch(vec![remote]).await;
                assert_eq!(
                    env.need_state("link/sub").as_deref(),
                    Some(needs::STATE_FAILED),
                    "the write must be refused as a failed need"
                );
                let link_target = std::fs::read_link(env.abs("link")).expect("link intact");
                assert_eq!(link_target.to_string_lossy(), "real");
                assert!(
                    !env.abs("real/sub").exists(),
                    "nothing may be created through the symlink"
                );
            })
            .await
        }
        "directory tombstone keeps live children" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                let _ = env
                    .seed_dir_row("proj", env.peer_version(1), env.peer)
                    .await;
                let _ = env
                    .seed_file(
                        "proj/a.txt",
                        b"keep",
                        env.peer_version(1),
                        env.peer,
                        1_000,
                        false,
                    )
                    .await;
                let tomb = env.file(
                    "proj",
                    Kind::Dir,
                    Fields {
                        size: 0,
                        mtime_ns: 0,
                        executable: false,
                        hash: None,
                        deleted: true,
                    },
                    env.peer_version(2),
                    env.peer,
                );
                env.apply_batch(vec![tomb]).await;
                assert!(env.abs("proj").is_dir(), "the directory must stay on disk");
                assert_eq!(env.disk_bytes("proj/a.txt"), b"keep".to_vec());
                let stored = env.stored_file("proj").await.expect("row");
                assert!(
                    !stored.deleted,
                    "the directory must be re-authored, not tombstoned"
                );
                assert!(stored.version.get(env.local_replica).is_some());
                assert!(
                    env.abs("proj/a.txt").is_file(),
                    "the live child must survive"
                );
            })
            .await
        }
        "directory tombstone over ignored children" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec!["cache/*".to_string()]).await;
                let _ = env
                    .seed_dir_row("proj", env.peer_version(1), env.peer)
                    .await;
                let child = env
                    .seed_file(
                        "proj/cache.tmp",
                        b"junk",
                        env.peer_version(1),
                        env.peer,
                        1_000,
                        false,
                    )
                    .await;
                env.put_row(child.clone(), None, true).await;
                let tomb = env.file(
                    "proj",
                    Kind::Dir,
                    Fields {
                        size: 0,
                        mtime_ns: 0,
                        executable: false,
                        hash: None,
                        deleted: true,
                    },
                    env.peer_version(2),
                    env.peer,
                );
                env.apply_batch(vec![tomb]).await;
                assert!(
                    env.abs("proj").is_dir(),
                    "the directory must stay: it still holds ignored files"
                );
                assert_eq!(env.disk_bytes("proj/cache.tmp"), b"junk".to_vec());
                let stored = env.stored_file("proj").await.expect("row");
                assert!(
                    stored.deleted,
                    "with only ignored children the row tombstones"
                );
                assert!(
                    env.abs("proj/cache.tmp").is_file(),
                    "the ignored child file must be untouched"
                );
            })
            .await
        }
        "remote file over a directory fails" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec!["collide/child.txt".to_string()]).await;
                let _ = env
                    .seed_dir_row("collide", env.peer_version(1), env.peer)
                    .await;
                let child = env
                    .seed_file(
                        "collide/child.txt",
                        b"junk",
                        env.peer_version(1),
                        env.peer,
                        1_000,
                        false,
                    )
                    .await;
                env.put_row(child.clone(), None, true).await;
                let remote = env.file(
                    "collide",
                    Kind::File,
                    Fields {
                        size: 5,
                        mtime_ns: 1_000,
                        executable: false,
                        hash: Some(hash(b"CCCCC")),
                        deleted: false,
                    },
                    env.peer_version(2),
                    env.peer,
                );
                env.apply_batch(vec![remote]).await;
                let tmp = env.actor.ctx.tmp_dir();
                std::fs::create_dir_all(&tmp).expect("tmp");
                let staged = tmp.join("staged-collide");
                std::fs::write(&staged, b"CCCCC").expect("stage");
                env.actor
                    .handle_pull_done(
                        RelativePath::try_new("collide").expect("path"),
                        staged,
                        None,
                    )
                    .await;
                assert!(
                    env.abs("collide").is_dir(),
                    "the directory must stay on disk"
                );
                assert_eq!(env.disk_bytes("collide/child.txt"), b"junk".to_vec());
                let key = RelativePath::try_new("collide").expect("path");
                let need = env.actor.needs.get(&key).expect("need kept for retry");
                assert_eq!(need.row.state, needs::STATE_FAILED);
                assert_eq!(
                    need.row.last_error.as_deref(),
                    Some("blocked by ignored content")
                );
                assert!(env.actor.item_errors.contains_key(&key));
                std::fs::remove_dir_all(env.abs("collide")).expect("user removes the directory");
                env.actor
                    .retry_failed(Some(&std::collections::HashSet::from([key.clone()])), true)
                    .await;
                assert_eq!(
                    env.need_state("collide").as_deref(),
                    Some(needs::STATE_PULL),
                    "the row applies once the directory is gone"
                );
            })
            .await
        }
        "tmp sweep keeps matching parts" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                let target = env.file(
                    "kept.txt",
                    Kind::File,
                    Fields {
                        size: 4,
                        mtime_ns: 1_000,
                        executable: false,
                        hash: Some(hash(b"KEEP")),
                        deleted: false,
                    },
                    env.peer_version(1),
                    env.peer,
                );
                env.put_pull_need("kept.txt", target);
                let tmp = env.actor.ctx.tmp_dir();
                let parked = env.actor.ctx.parked_dir();
                std::fs::create_dir_all(&tmp).expect("tmp");
                let keep_part = commit::part_path(
                    &tmp,
                    &RelativePath::try_new("kept.txt").expect("path"),
                    &hash(b"KEEP"),
                );
                std::fs::write(&keep_part, b"KEEP").expect("matching part");
                let junk = commit::part_path(
                    &tmp,
                    &RelativePath::try_new("gone.txt").expect("path"),
                    &hash(b"GONE"),
                );
                std::fs::write(&junk, b"GONE").expect("stale part");
                commit::sweep_tmp(&tmp, &parked, &env.actor.needs).expect("sweep");
                assert!(keep_part.exists(), "a part a need wants must survive");
                assert!(!junk.exists(), "unmatched tmp files must be swept");
            })
            .await
        }
        "exchange keeps a changed displaced file" => {
            Box::pin(async move {
                let env = new_env("t6", true, vec![]).await;
                let target = env.abs("doc.txt");
                std::fs::write(&target, b"old-content").expect("old");
                let old_sig = super::sys::lstat(&target).expect("stat").sig();
                std::fs::write(&target, b"newer-and-longer-content").expect("changed");
                let tmp = env.actor.ctx.tmp_dir();
                std::fs::create_dir_all(&tmp).expect("tmp");
                let staged = tmp.join("staged-exchange");
                std::fs::write(&staged, b"incoming").expect("stage");
                let outcome = commit::commit_file(
                    &env.root,
                    &RelativePath::try_new("doc.txt").expect("path"),
                    &staged,
                    Some(old_sig),
                    None,
                    &|_| false,
                )
                .expect("commit");
                assert!(
                    matches!(outcome.displaced, Displaced::Changed(..)),
                    "the displaced file changed after the check and must be kept as a copy"
                );
                assert_eq!(env.disk_bytes("doc.txt"), b"incoming".to_vec());
                let kept = commit::displaced_path(&staged);
                assert!(
                    !staged.exists() && kept.exists(),
                    "the displaced content must survive under the non-swept name"
                );
                assert_eq!(
                    std::fs::read(&kept).expect("displaced"),
                    b"newer-and-longer-content"
                );
            })
            .await
        }
        "copy name collision gets the next suffix" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                let _ = env
                    .seed_file(
                        "report.txt",
                        b"ORIGINAL",
                        env.peer_version(1),
                        env.peer,
                        1_000,
                        false,
                    )
                    .await;
                let loser_info = env.file(
                    "report.txt",
                    Kind::File,
                    Fields {
                        size: 8,
                        mtime_ns: 1_000,
                        executable: false,
                        hash: Some(hash(b"ORIGINAL")),
                        deleted: false,
                    },
                    env.local_version(1),
                    env.device,
                );
                let taken = RelativePath::try_new("report.txt")
                    .expect("path")
                    .conflict_file_name(1_000, &env.device, &hash(b"ORIGINAL"), None)
                    .expect("copy name");
                std::fs::write(env.abs(taken.as_str()), b"USER-FILE").expect("user file");
                let copy_path = commit::materialize_copy(
                    env.root.clone(),
                    loser_info,
                    Some(env.abs("report.txt")),
                )
                .await
                .expect("copy")
                .expect("copy path");
                assert_ne!(copy_path, taken, "the taken name must not be reused");
                assert!(
                    copy_path.as_str().ends_with("_2.txt"),
                    "the next suffix must be used: {copy_path}"
                );
                assert_eq!(
                    env.disk_bytes(taken.as_str()),
                    b"USER-FILE".to_vec(),
                    "the unrelated user file must be untouched"
                );
                assert_eq!(
                    env.disk_bytes(copy_path.as_str()),
                    b"ORIGINAL".to_vec(),
                    "the loser content must land at the copy name"
                );
            })
            .await
        }
        "equal row held while a truncated copy is pulled" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                let long_path = format!("dir/{}.txt", "a".repeat(236));
                let origin = RelativePath::try_new(&long_path).expect("path");
                let trunc = origin.conflict_trunc().expect("trunc");
                assert_ne!(trunc, origin, "the origin name must truncate");
                let _ = env
                    .seed_file(
                        &long_path,
                        b"MERGED-CONTENT",
                        env.peer_version(1),
                        env.peer,
                        1_000,
                        false,
                    )
                    .await;
                let copy_path = trunc
                    .conflict_file_name(999, &env.peer, &hash(b"LOSER"), None)
                    .expect("copy name");
                let copy_target = env.file(
                    copy_path.as_str(),
                    Kind::File,
                    Fields {
                        size: 5,
                        mtime_ns: 999,
                        executable: false,
                        hash: Some(hash(b"LOSER")),
                        deleted: false,
                    },
                    env.peer_version(1),
                    env.peer,
                );
                env.put_pull_need(copy_path.as_str(), copy_target);
                let equal_row = env.file(
                    &long_path,
                    Kind::File,
                    Fields {
                        size: 14,
                        mtime_ns: 1_000,
                        executable: false,
                        hash: Some(hash(b"MERGED-CONTENT")),
                        deleted: false,
                    },
                    env.peer_version(1),
                    env.peer,
                );
                env.apply_batch(vec![equal_row]).await;
                assert_eq!(
                    env.need_state(&long_path).as_deref(),
                    Some(needs::STATE_BLOCKED),
                    "the equal row must be held as blocked until the copy is indexed"
                );
                let stored = env.stored_file(&long_path).await.expect("row");
                assert_eq!(
                    stored.hash,
                    Some(hash(b"MERGED-CONTENT")),
                    "the origin row itself is unchanged by the hold"
                );
            })
            .await
        }
        "merged copy rewrite keeps the origin behind it" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                let origin_path = RelativePath::try_new("notes.txt").expect("path");
                let copy_path = origin_path
                    .conflict_file_name(500, &env.peer, &hash(b"LOSER"), None)
                    .expect("copy name");
                let _ = env
                    .seed_file(
                        copy_path.as_str(),
                        b"LOSER",
                        env.peer_version(1),
                        env.peer,
                        500,
                        false,
                    )
                    .await;
                let _ = env
                    .seed_file(
                        "notes.txt",
                        b"LOSER",
                        env.local_version(1),
                        env.device,
                        900,
                        false,
                    )
                    .await;
                let copy_before = env.stored_file(copy_path.as_str()).await.expect("copy row");
                let origin_before = env.stored_file("notes.txt").await.expect("origin row");
                assert!(
                    copy_before.seq < origin_before.seq,
                    "the copy must start behind the origin"
                );
                let merged = env.file(
                    copy_path.as_str(),
                    Kind::File,
                    Fields {
                        size: 5,
                        mtime_ns: 500,
                        executable: false,
                        hash: Some(hash(b"LOSER")),
                        deleted: false,
                    },
                    env.peer_version(2),
                    env.peer,
                );
                env.apply_batch(vec![merged]).await;
                let copy_after = env.stored_file(copy_path.as_str()).await.expect("copy row");
                let origin_after = env.stored_file("notes.txt").await.expect("origin row");
                assert_ne!(
                    copy_after.seq, copy_before.seq,
                    "the merge must rewrite the copy row"
                );
                assert!(
                    origin_after.seq > copy_after.seq,
                    "the origin must be re-written after the copy"
                );
            })
            .await
        }
        "a full version vector is an item error, never a wider row" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                let full = Version::from_pairs((1..=MAX_AXES as u64).map(|a| (a, 1)).collect());
                let origin = RelativePath::try_new("merged.txt").expect("path");
                let copy = origin
                    .conflict_file_name(999, &env.device, &hash(b"COPY"), None)
                    .expect("copy name");
                for (path, content) in [
                    ("edited.txt", b"OLD".as_slice()),
                    (origin.as_str(), b"MINE"),
                    (copy.as_str(), b"COPY"),
                ] {
                    env.seed_file(path, content, full.clone(), env.peer, 1_000, false)
                        .await;
                }
                std::fs::write(env.abs("edited.txt"), b"NEWER").expect("edit");
                std::fs::write(env.abs("fresh.txt"), b"FRESH").expect("fresh");
                env.settle().await;
                let edited = env.stored_file("edited.txt").await.expect("row");
                assert_eq!(edited.version, full, "authoring never widens a full row");
                assert_eq!(edited.hash, Some(hash(b"OLD")));
                assert!(env.actor.item_errors.contains_key(&edited.path));
                assert!(env.stored_file("fresh.txt").await.is_some());
                let issued = env.store.issued_max().await;
                env.settle().await;
                assert_eq!(
                    env.store.issued_max().await,
                    issued,
                    "a row that cannot be authored draws no counter"
                );

                for content in [b"MINE".as_slice(), b"THEIRS"] {
                    let mut remote = env.file(
                        origin.as_str(),
                        Kind::File,
                        fld(content.len() as u64, Some(hash(content)), false),
                        env.peer_version(1),
                        env.peer,
                    );
                    remote.mtime_ns = 2_000;
                    assert_eq!(env.apply_batch(vec![remote]).await, 0);
                    let row = env.stored_file(origin.as_str()).await.expect("row");
                    assert_eq!(row.version, full, "merging never widens a full row");
                    assert_eq!(row.hash, Some(hash(b"MINE")));
                    assert_eq!(env.need_state(origin.as_str()).as_deref(), Some("failed"));
                    assert_eq!(env.disk_bytes(origin.as_str()), b"MINE".to_vec());
                }

                env.actor
                    .handle_command(ApiCommand::ResolveConflict {
                        copy_path: copy.clone(),
                        action: ResolveAction::KeepMine,
                    })
                    .await;
                assert_eq!(env.disk_bytes(copy.as_str()), b"COPY".to_vec());
                assert!(!env.stored_file(copy.as_str()).await.expect("row").deleted);
                assert!(env.actor.item_errors.contains_key(&copy));

                let displaced = env.abs("displaced");
                std::fs::write(&displaced, b"DISPLACED").expect("displaced");
                env.actor.ctx.take_hints();
                let mut bs = BatchState::new();
                env.actor
                    .keep_displaced(&displaced, &origin, &full, &mut bs)
                    .await;
                let hinted: Vec<RelativePath> =
                    env.actor.ctx.take_hints().paths.into_iter().collect();
                assert_eq!(
                    hinted.len(),
                    1,
                    "the unindexed copy is scheduled for a scan"
                );
                env.actor.run_scan(Some(hinted.clone())).await;
                let kept = env.stored_file(hinted[0].as_str()).await.expect("copy row");
                assert_eq!(kept.hash, Some(hash(b"DISPLACED")));
            })
            .await
        }
        "restore recheck treats a missing file as absent" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                let _ = env
                    .seed_file(
                        "gone.txt",
                        b"KEPT",
                        env.peer_version(1),
                        env.peer,
                        700,
                        false,
                    )
                    .await;
                std::fs::remove_file(env.root.join("gone.txt")).expect("remove");
                env.actor.restore_mode = true;
                let target = env.file(
                    "gone.txt",
                    Kind::File,
                    Fields {
                        size: 4,
                        mtime_ns: 800,
                        executable: false,
                        hash: Some(hash(b"KEPT")),
                        deleted: false,
                    },
                    env.peer_version(2),
                    env.peer,
                );
                env.put_pull_need("gone.txt", target);
                let tmp = env.actor.ctx.tmp_dir();
                std::fs::create_dir_all(&tmp).expect("tmp");
                let staged = commit::part_path(
                    &tmp,
                    &RelativePath::try_new("gone.txt").expect("path"),
                    &hash(b"KEPT"),
                );
                std::fs::write(&staged, b"KEPT").expect("stage");
                env.actor
                    .handle_pull_done(
                        RelativePath::try_new("gone.txt").expect("path"),
                        staged,
                        None,
                    )
                    .await;
                assert_eq!(
                    env.disk_bytes("gone.txt"),
                    b"KEPT".to_vec(),
                    "the pulled content must land during a restore"
                );
                let stored = env.stored_file("gone.txt").await.expect("row");
                assert!(
                    !stored.deleted,
                    "a restore recheck must not author a tombstone"
                );
            })
            .await
        }
        "keep-theirs refused on ambiguous truncation" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                let stem = "a".repeat(232);
                let p1 = format!("pair/{stem}1.txt");
                let p2 = format!("pair/{stem}2.txt");
                assert_eq!(
                    RelativePath::try_new(&p1)
                        .expect("path")
                        .conflict_trunc()
                        .expect("trunc"),
                    RelativePath::try_new(&p2)
                        .expect("path")
                        .conflict_trunc()
                        .expect("trunc"),
                    "the two origins must truncate to the same name"
                );
                let _ = env
                    .seed_file(&p1, b"FIRST", env.peer_version(1), env.peer, 1_000, false)
                    .await;
                let _ = env
                    .seed_file(&p2, b"SECOND", env.peer_version(1), env.peer, 1_000, false)
                    .await;
                let trunc = RelativePath::try_new(&p1)
                    .expect("path")
                    .conflict_trunc()
                    .expect("trunc");
                let copy_path = trunc
                    .conflict_file_name(999, &env.device, &hash(b"COPY"), None)
                    .expect("copy name");
                let copy_text = copy_path.as_str().to_string();
                std::fs::write(env.abs(copy_path.as_str()), b"COPY").expect("copy file");
                let copy_row = env.file(
                    copy_path.as_str(),
                    Kind::File,
                    Fields {
                        size: 4,
                        mtime_ns: 999,
                        executable: false,
                        hash: Some(hash(b"COPY")),
                        deleted: false,
                    },
                    env.local_version(1),
                    env.device,
                );
                env.put_row(copy_row, None, false).await;
                env.actor
                    .handle_command(ApiCommand::ResolveConflict {
                        copy_path,
                        action: ResolveAction::KeepTheirs,
                    })
                    .await;
                assert_eq!(env.disk_bytes(&p1), b"FIRST".to_vec());
                assert_eq!(env.disk_bytes(&p2), b"SECOND".to_vec());
                assert!(
                    env.abs(&copy_text).is_file(),
                    "the ambiguous copy must stay on disk"
                );
                let stored_copy = env.stored_file(&copy_text).await.expect("copy row");
                assert!(
                    !stored_copy.deleted,
                    "the ambiguous copy row must not be tombstoned"
                );
            })
            .await
        }
        "holdoff defers a remote overwrite" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                let _ = env
                    .seed_file("doc.txt", b"A", env.peer_version(1), env.peer, 1_000, false)
                    .await;
                std::fs::write(env.abs("doc.txt"), b"LOCAL-EDIT").expect("unindexed edit");
                super::sys::set_mtime(env.abs("doc.txt").as_path(), 2_000_000_000).expect("mtime");
                env.actor
                    .options
                    .holdoff
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                let remote = env.file(
                    "doc.txt",
                    Kind::File,
                    Fields {
                        size: 5,
                        mtime_ns: 1_000,
                        executable: false,
                        hash: Some(hash(b"CCCCC")),
                        deleted: false,
                    },
                    env.peer_version(2),
                    env.peer,
                );
                env.apply_batch(vec![remote.clone()]).await;
                assert_eq!(
                    env.disk_bytes("doc.txt"),
                    b"LOCAL-EDIT".to_vec(),
                    "the disk must be untouched during the holdoff"
                );
                assert_eq!(
                    env.need_state("doc.txt").as_deref(),
                    Some(needs::STATE_FAILED),
                    "the row must come back as a failed need"
                );
                env.actor
                    .options
                    .holdoff
                    .store(false, std::sync::atomic::Ordering::SeqCst);
                env.apply_batch(vec![remote]).await;
                let stored = env.stored_file("doc.txt").await.expect("row");
                assert_eq!(
                    stored.hash,
                    Some(hash(b"LOCAL-EDIT")),
                    "after the holdoff the local edit must be authored first"
                );
                assert!(stored.version.get(env.local_replica).is_some());
                assert_eq!(env.disk_bytes("doc.txt"), b"LOCAL-EDIT".to_vec());
            })
            .await
        }
        #[cfg(unix)]
        "exec-bit-only change applies in place" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                let _ = env
                    .seed_file(
                        "run.sh",
                        b"#!/bin/sh\n",
                        env.peer_version(1),
                        env.peer,
                        1_000,
                        false,
                    )
                    .await;
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(
                        env.abs("run.sh"),
                        std::fs::Permissions::from_mode(0o644),
                    )
                    .expect("mode");
                }
                let remote = env.file(
                    "run.sh",
                    Kind::File,
                    Fields {
                        size: 10,
                        mtime_ns: 1_000,
                        executable: true,
                        hash: Some(hash(b"#!/bin/sh\n")),
                        deleted: false,
                    },
                    env.peer_version(2),
                    env.peer,
                );
                env.apply_batch(vec![remote]).await;
                let stored = env.stored_file("run.sh").await.expect("row");
                assert!(stored.executable, "the row must carry the exec bit");
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = std::fs::metadata(env.abs("run.sh"))
                        .expect("stat")
                        .permissions()
                        .mode();
                    assert_ne!(mode & 0o111, 0, "the mode must change in place");
                }
                assert!(
                    env.need_state("run.sh").is_none(),
                    "no pull for an exec-only change"
                );
                assert_eq!(env.disk_bytes("run.sh"), b"#!/bin/sh\n".to_vec());
            })
            .await
        }
        "displaced content a need wants is parked" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                let _ = env
                    .seed_file(
                        "victim.bin",
                        b"WANTED-CONTENT",
                        env.peer_version(1),
                        env.peer,
                        1_000,
                        false,
                    )
                    .await;
                let wanted = env.file(
                    "wanted.bin",
                    Kind::File,
                    Fields {
                        size: 14,
                        mtime_ns: 1_000,
                        executable: false,
                        hash: Some(hash(b"WANTED-CONTENT")),
                        deleted: false,
                    },
                    env.peer_version(1),
                    env.peer,
                );
                env.put_pull_need("wanted.bin", wanted);
                let tomb = env.file(
                    "victim.bin",
                    Kind::File,
                    Fields {
                        size: 0,
                        mtime_ns: 0,
                        executable: false,
                        hash: None,
                        deleted: true,
                    },
                    env.peer_version(2),
                    env.peer,
                );
                env.apply_batch(vec![tomb]).await;
                let parked = env
                    .actor
                    .ctx
                    .parked_dir()
                    .join(commit::hash_hex(&hash(b"WANTED-CONTENT")));
                assert!(
                    parked.exists(),
                    "content a need wants must be parked under .synche/tmp/parked"
                );
                assert_eq!(
                    std::fs::read(&parked).expect("parked bytes"),
                    b"WANTED-CONTENT"
                );
                let stored = env.stored_file("victim.bin").await.expect("row");
                assert!(stored.deleted, "the tombstone must still be written");
                assert!(!env.abs("victim.bin").exists(), "the disk file is gone");
            })
            .await
        }
        "changed target commits with an empty sig" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                let file = env.file(
                    "doc.txt",
                    Kind::File,
                    Fields {
                        size: 7,
                        mtime_ns: 1_000,
                        executable: false,
                        hash: Some(hash(b"INCOMING")),
                        deleted: false,
                    },
                    env.peer_version(2),
                    env.peer,
                );
                let staged_stat = crate::folder::sys::StatInfo {
                    dev: 1,
                    ino: 100,
                    size: 7,
                    mtime_ns: 1_000,
                    ctime_ns: 1_000,
                    mode: 0o100_644,
                };
                let final_stat = crate::folder::sys::StatInfo {
                    dev: 1,
                    ino: 100,
                    size: 7,
                    mtime_ns: 9_999,
                    ctime_ns: 1_000,
                    mode: 0o100_644,
                };
                let outcome = commit::CommitOutcome {
                    staged_stat,
                    final_stat: Some(final_stat),
                    displaced: Displaced::None,
                };
                let mut bs = BatchState::new();
                let base = env.peer_version(2);
                env.actor
                    .settle_commit(file, &outcome, &base, &mut bs)
                    .await;
                let epoch = env.actor.ctx.status().epoch;
                let index_id = env.row().await.index_id;
                let batch = IndexBatch {
                    folder_id: FOLDER,
                    index_id,
                    files: vec![],
                    last_seq: 0,
                    epoch,
                };
                let _ = env
                    .actor
                    .commit_batch(Some((env.peer, &batch)), &mut bs)
                    .await;
                assert!(
                    env.stored_sig("doc.txt").await.is_none(),
                    "a final stat that differs from the staging stat must leave local_sig empty"
                );
            })
            .await
        }
        "touched file with equal content is not re-authored" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                let seeded = env
                    .seed_file(
                        "doc.txt",
                        b"SAME",
                        env.peer_version(1),
                        env.peer,
                        1_000,
                        false,
                    )
                    .await;
                super::sys::set_mtime(env.abs("doc.txt").as_path(), 5_000_000_000).expect("mtime");
                env.settle().await;
                let stored = env.stored_file("doc.txt").await.expect("row");
                assert_eq!(stored.version, seeded.version, "a touch must not author");
                assert_eq!(stored.hash, seeded.hash);
                let sig = env.stored_sig("doc.txt").await.expect("sig");
                assert_eq!(
                    sig.mtime_ns, 5_000_000_000,
                    "the signature must be refreshed"
                );
            })
            .await
        }
        "dominated remote row creates no need" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                let _ = env
                    .seed_file(
                        "doc.txt",
                        b"NEWER",
                        env.peer_version(2),
                        env.peer,
                        2_000,
                        false,
                    )
                    .await;
                let stale = env.file(
                    "doc.txt",
                    Kind::File,
                    Fields {
                        size: 3,
                        mtime_ns: 1_000,
                        executable: false,
                        hash: Some(hash(b"OLD")),
                        deleted: false,
                    },
                    env.peer_version(1),
                    env.peer,
                );
                env.apply_batch(vec![stale]).await;
                assert_eq!(env.need_state("doc.txt"), None);
                assert_eq!(env.disk_bytes("doc.txt"), b"NEWER".to_vec());
                let stored = env.stored_file("doc.txt").await.expect("row");
                assert_eq!(stored.hash, Some(hash(b"NEWER")));
            })
            .await
        }
        #[cfg(unix)]
        "serving requires a matching signature" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                let _ = env
                    .seed_file(
                        "doc.txt",
                        b"SERVED",
                        env.peer_version(1),
                        env.peer,
                        1_000,
                        false,
                    )
                    .await;
                let wanted = hash(b"SERVED");
                let candidates = env
                    .store
                    .live_files_with_hash(FOLDER, &wanted, 16)
                    .await
                    .expect("candidates");
                let root = env.root.clone();
                assert!(serve::open_servable(&root, &wanted, &candidates).is_some());
                std::fs::write(env.abs("doc.txt"), b"SERVED-AND-MORE").expect("rewrite");
                assert!(
                    serve::open_servable(&root, &wanted, &candidates).is_none(),
                    "a file that no longer matches its signature must not be served"
                );
                std::fs::remove_file(env.abs("doc.txt")).expect("remove");
                std::fs::write(env.abs("elsewhere.txt"), b"SERVED").expect("other");
                std::os::unix::fs::symlink(env.abs("elsewhere.txt"), env.abs("doc.txt"))
                    .expect("symlink");
                assert!(
                    serve::open_servable(&root, &wanted, &candidates).is_none(),
                    "a symlink must not be followed"
                );
                std::fs::create_dir_all(env.abs("real")).expect("real dir");
                std::fs::write(env.abs("real/x.txt"), b"VIA-LINK").expect("real file");
                std::os::unix::fs::symlink(env.abs("real"), env.abs("link")).expect("dir symlink");
                let real_sig = super::sys::lstat(&env.abs("real/x.txt"))
                    .expect("stat")
                    .sig();
                let through_link = vec![(
                    RelativePath::try_new("link/x.txt").expect("path"),
                    Some(real_sig),
                    8,
                )];
                assert!(
                    serve::open_servable(&root, &hash(b"VIA-LINK"), &through_link).is_none(),
                    "a symlinked ancestor must not be traversed"
                );
                let parked = env.actor.ctx.parked_dir();
                std::fs::create_dir_all(&parked).expect("parked dir");
                std::fs::write(parked.join(commit::hash_hex(&wanted)), b"SERVED").expect("park");
                assert!(
                    serve::open_servable(&root, &wanted, &candidates).is_some(),
                    "a parked file with the hash must be served"
                );
            })
            .await
        }
        "exchange keeps a same-size rewrite" => {
            Box::pin(async move {
                let env = new_env("t6", true, vec![]).await;
                let target = env.abs("doc.txt");
                std::fs::write(&target, b"old-content").expect("old");
                super::sys::set_mtime(&target, 1_000_000_000).expect("mtime");
                let old_sig = super::sys::lstat(&target).expect("stat").sig();
                std::fs::write(&target, b"NEW-CONTENT").expect("same size rewrite");
                super::sys::set_mtime(&target, 2_000_000_000).expect("mtime");
                let tmp = env.actor.ctx.tmp_dir();
                std::fs::create_dir_all(&tmp).expect("tmp");
                let staged = tmp.join("staged-exchange");
                std::fs::write(&staged, b"incoming").expect("stage");
                let outcome = commit::commit_file(
                    &env.root,
                    &RelativePath::try_new("doc.txt").expect("path"),
                    &staged,
                    Some(old_sig),
                    None,
                    &|_| false,
                )
                .expect("commit");
                assert!(
                    matches!(outcome.displaced, Displaced::Changed(..)),
                    "an in-place rewrite of the same size must be detected"
                );
            })
            .await
        }
        "overwrite parks displaced content a need wants" => {
            Box::pin(async move {
                let env = new_env("t6", true, vec![]).await;
                let target = env.abs("doc.txt");
                std::fs::write(&target, b"WANTED").expect("old");
                let sig = super::sys::lstat(&target).expect("stat").sig();
                let wanted = hash(b"WANTED");
                let tmp = env.actor.ctx.tmp_dir();
                std::fs::create_dir_all(&tmp).expect("tmp");
                let staged = tmp.join("staged-exchange");
                std::fs::write(&staged, b"incoming").expect("stage");
                let outcome = commit::commit_file(
                    &env.root,
                    &RelativePath::try_new("doc.txt").expect("path"),
                    &staged,
                    Some(sig),
                    Some(wanted),
                    &|h| *h == wanted,
                )
                .expect("commit");
                assert!(matches!(outcome.displaced, Displaced::Parked(_)));
                assert_eq!(
                    std::fs::read(env.actor.ctx.parked_dir().join(commit::hash_hex(&wanted)))
                        .expect("parked"),
                    b"WANTED"
                );
                assert_eq!(env.disk_bytes("doc.txt"), b"incoming".to_vec());
            })
            .await
        }
        "stale epoch batch records no progress" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                let epoch = env.actor.ctx.status().epoch;
                let index_id = env.row().await.index_id;
                for (batch_epoch, expect_progress) in [(epoch + 1, false), (epoch, true)] {
                    let batch = IndexBatch {
                        folder_id: FOLDER,
                        index_id,
                        files: Vec::new(),
                        last_seq: 5,
                        epoch: batch_epoch,
                    };
                    env.actor.apply_batch(env.peer, batch).await;
                    let progress = env
                        .store
                        .progress_for(FOLDER, &env.peer)
                        .await
                        .expect("progress");
                    assert_eq!(
                        progress.is_some(),
                        expect_progress,
                        "progress must follow the session epoch (batch epoch {batch_epoch})"
                    );
                }
            })
            .await
        }
        "case collision detection" => {
            Box::pin(async move {
                let dirs = TempDir::new().expect("temp dir");
                let dir = dirs.path().to_path_buf();
                std::fs::write(dir.join("Doc.TXT"), b"existing").expect("existing");
                assert!(
                    commit::case_collides(&dir, "doc.txt"),
                    "a case-variant name must be reported as a collision"
                );
                assert!(
                    !commit::case_collides(&dir, "Doc.TXT"),
                    "the exact name is not a collision"
                );
                assert!(
                    !commit::case_collides(&dir, "unrelated.txt"),
                    "unrelated names are not collisions"
                );
                let env = new_env("t6", true, vec![]).await;
                std::fs::write(env.abs("OTHER.TXT"), b"other").expect("other case");
                let ignores_case = env.abs("other.txt").exists();
                let staged_dir = env.actor.ctx.tmp_dir();
                std::fs::create_dir_all(&staged_dir).expect("tmp");
                let staged_file = staged_dir.join("staged-case");
                std::fs::write(&staged_file, b"incoming").expect("stage");
                let outcome = commit::commit_file(
                    &env.root,
                    &RelativePath::try_new("other.txt").expect("path"),
                    &staged_file,
                    None,
                    None,
                    &|_| false,
                );
                assert_eq!(
                    outcome.is_err(),
                    ignores_case,
                    "a collision fires exactly when the filesystem ignores case"
                );
                if !ignores_case {
                    assert_eq!(env.disk_bytes("other.txt"), b"incoming".to_vec());
                }
                assert_eq!(env.disk_bytes("OTHER.TXT"), b"other".to_vec());
            })
            .await
        }
        "late pull keeps an unscanned local edit" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                let _ = env
                    .seed_file("doc.txt", b"A", env.peer_version(1), env.peer, 1_000, false)
                    .await;
                let remote = env.file(
                    "doc.txt",
                    Kind::File,
                    fld(1, Some(hash(b"B")), false),
                    env.peer_version(2),
                    env.peer,
                );
                env.apply_batch(vec![remote]).await;
                assert_eq!(
                    env.need_state("doc.txt").as_deref(),
                    Some(needs::STATE_PULL)
                );
                std::fs::write(env.abs("doc.txt"), b"LOCAL-EDIT").expect("local edit");
                let tmp = env.actor.ctx.tmp_dir();
                std::fs::create_dir_all(&tmp).expect("tmp");
                let staged = tmp.join("pulled.part");
                std::fs::write(&staged, b"B").expect("stage");
                env.actor
                    .handle_pull_done(
                        RelativePath::try_new("doc.txt").expect("path"),
                        staged,
                        None,
                    )
                    .await;
                assert!(
                    survives(&env, b"LOCAL-EDIT"),
                    "the unscanned local edit must survive on disk or as a copy"
                );
                let stored = env.stored_file("doc.txt").await.expect("row");
                assert!(
                    stored.version.get(env.local_replica).is_some(),
                    "the local edit must be authored: {:?}",
                    stored.version
                );
            })
            .await
        }
        "stale pull target is re-compared before commit" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                let _ = env
                    .seed_file("doc.txt", b"A", env.peer_version(1), env.peer, 1_000, false)
                    .await;
                std::fs::write(env.abs("doc.txt"), b"LOCAL-EDIT").expect("local edit");
                env.settle().await;
                let remote = env.file(
                    "doc.txt",
                    Kind::File,
                    fld(1, Some(hash(b"B")), false),
                    env.peer_version(2),
                    env.peer,
                );
                env.put_pull_need("doc.txt", remote);
                let tmp = env.actor.ctx.tmp_dir();
                std::fs::create_dir_all(&tmp).expect("tmp");
                let staged = tmp.join("pulled.part");
                std::fs::write(&staged, b"B").expect("stage");
                env.actor
                    .handle_pull_done(
                        RelativePath::try_new("doc.txt").expect("path"),
                        staged,
                        None,
                    )
                    .await;
                assert!(
                    survives(&env, b"LOCAL-EDIT"),
                    "a pull whose target no longer dominates must not discard the local edit"
                );
                let stored = env.stored_file("doc.txt").await.expect("row");
                assert!(
                    stored.version.get(env.local_replica).is_some(),
                    "the version must not regress: {:?}",
                    stored.version
                );
            })
            .await
        }
        "same-size rewrite with a restored mtime is kept by a pull" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                let _ = env
                    .seed_file("doc.txt", b"A", env.peer_version(1), env.peer, 1_000, false)
                    .await;
                let remote = env.file(
                    "doc.txt",
                    Kind::File,
                    fld(1, Some(hash(b"B")), false),
                    env.peer_version(2),
                    env.peer,
                );
                env.apply_batch(vec![remote]).await;
                std::fs::write(env.abs("doc.txt"), b"L").expect("same-size rewrite");
                super::sys::set_mtime(env.abs("doc.txt").as_path(), 1_000).expect("restore mtime");
                let tmp = env.actor.ctx.tmp_dir();
                std::fs::create_dir_all(&tmp).expect("tmp");
                let staged = tmp.join("pulled.part");
                std::fs::write(&staged, b"B").expect("stage");
                env.actor
                    .handle_pull_done(
                        RelativePath::try_new("doc.txt").expect("path"),
                        staged,
                        None,
                    )
                    .await;
                assert!(
                    survives(&env, b"L"),
                    "a same-size rewrite with a restored mtime must not be overwritten"
                );
            })
            .await
        }
        #[cfg(unix)]
        "tombstone through a symlinked ancestor fails" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                let outside = env.root.parent().expect("parent").join("outside");
                std::fs::create_dir_all(&outside).expect("outside");
                std::fs::write(outside.join("secret.txt"), b"SECRET").expect("secret");
                std::os::unix::fs::symlink(&outside, env.abs("link")).expect("symlink");
                let tombstone = env.file(
                    "link/secret.txt",
                    Kind::File,
                    fld(0, None, true),
                    env.peer_version(1),
                    env.peer,
                );
                env.apply_batch(vec![tombstone]).await;
                assert!(
                    outside.join("secret.txt").exists(),
                    "a file outside the folder must not be deleted"
                );
                assert_eq!(
                    env.need_state("link/secret.txt").as_deref(),
                    Some(needs::STATE_FAILED)
                );
            })
            .await
        }
        "paused folder drops a finished pull" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                let _ = env
                    .seed_file("doc.txt", b"A", env.peer_version(1), env.peer, 1_000, false)
                    .await;
                let remote = env.file(
                    "doc.txt",
                    Kind::File,
                    fld(1, Some(hash(b"B")), false),
                    env.peer_version(2),
                    env.peer,
                );
                env.apply_batch(vec![remote]).await;
                let staged = env.root.parent().expect("parent").join("staged.part");
                std::fs::write(&staged, b"B").expect("stage");
                env.actor.pause("root missing").await;
                env.actor
                    .handle_pull_done(
                        RelativePath::try_new("doc.txt").expect("path"),
                        staged,
                        None,
                    )
                    .await;
                assert_eq!(env.disk_bytes("doc.txt"), b"A".to_vec());
                let stored = env.stored_file("doc.txt").await.expect("row");
                assert_eq!(stored.hash, Some(hash(b"A")));
                assert_eq!(
                    env.need_state("doc.txt").as_deref(),
                    Some(needs::STATE_PULL),
                    "the need must stay armed for the resume"
                );
            })
            .await
        }
        "paused folder refuses conflict resolution" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                let origin = RelativePath::try_new("doc.txt").expect("path");
                let copy = origin
                    .conflict_file_name(999, &env.device, &hash(b"COPY"), None)
                    .expect("copy name");
                let _ = env
                    .seed_file(
                        "doc.txt",
                        b"ORIG",
                        env.peer_version(1),
                        env.peer,
                        1_000,
                        false,
                    )
                    .await;
                let _ = env
                    .seed_file(
                        copy.as_str(),
                        b"COPY",
                        env.local_version(1),
                        env.device,
                        999,
                        false,
                    )
                    .await;
                env.actor.pause("unmounted").await;
                env.actor
                    .handle_command(ApiCommand::ResolveConflict {
                        copy_path: copy.clone(),
                        action: ResolveAction::KeepMine,
                    })
                    .await;
                assert!(env.abs(copy.as_str()).is_file());
                assert!(!env.stored_file(copy.as_str()).await.expect("row").deleted);
            })
            .await
        }
        "keep-theirs refuses when the origin changed on disk" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                let origin = RelativePath::try_new("doc.txt").expect("path");
                let copy = origin
                    .conflict_file_name(999, &env.device, &hash(b"COPY"), None)
                    .expect("copy name");
                let _ = env
                    .seed_file(
                        "doc.txt",
                        b"ORIG",
                        env.peer_version(1),
                        env.peer,
                        1_000,
                        false,
                    )
                    .await;
                let _ = env
                    .seed_file(
                        copy.as_str(),
                        b"COPY",
                        env.local_version(1),
                        env.device,
                        999,
                        false,
                    )
                    .await;
                std::fs::write(env.abs("doc.txt"), b"EDITED-SINCE").expect("edit origin");
                env.actor
                    .handle_command(ApiCommand::ResolveConflict {
                        copy_path: copy.clone(),
                        action: ResolveAction::KeepTheirs,
                    })
                    .await;
                assert_eq!(
                    env.disk_bytes("doc.txt"),
                    b"EDITED-SINCE".to_vec(),
                    "an origin edited since the last scan must not be overwritten"
                );
                assert!(env.abs(copy.as_str()).is_file());
            })
            .await
        }
        "outbound pages a large index without stalling" => {
            Box::pin(async move {
                use crate::net::session::FolderExchange;
                let mut env = new_env("t6", true, vec![]).await;
                let mut writes = Vec::new();
                for i in 0..5_001u64 {
                    writes.push(FileWrite {
                        file: env.file(
                            &format!("f{i}"),
                            Kind::File,
                            fld(1, Some(hash(b"x")), false),
                            env.peer_version(1),
                            env.peer,
                        ),
                        local_sig: None,
                        ignored: Some(false),
                    });
                }
                let seqs = env.actor.alloc_seqs(writes.len());
                let mut tx = env.store.begin_folder_tx(FOLDER).await.expect("tx");
                tx.put_files(&writes, &seqs, 0).await.expect("put");
                tx.commit().await.expect("commit");
                let registry = FolderRegistry::new();
                registry.register(env.actor.ctx.clone());
                let exchange = serve::LocalFolderExchange {
                    registry,
                    store: env.store.clone(),
                    trust: env.actor.trust.clone(),
                    offers: Arc::new(serve::Offers::default()),
                    clock: env.actor.options.clock.clone(),
                };
                let entry = crate::net::messages::FolderState {
                    folder_id: FOLDER,
                    shared: true,
                    name_hint: "t6".into(),
                    index_id: 0,
                    max_seq: 0,
                    progress: None,
                    vouches: vec![],
                    epoch: 0,
                    restart: false,
                    paused: false,
                    worktree: false,
                };
                let mut rx = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    exchange.outbound(&env.peer, &entry, false),
                )
                .await
                .expect("outbound must return its receiver at once");
                let mut total = 0usize;
                let drained = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    while let Some(batch) = rx.recv().await {
                        total += batch.files.len();
                    }
                })
                .await;
                assert!(drained.is_ok(), "the producer must finish");
                assert_eq!(total, 5_001);
            })
            .await
        }
        "forward batch waits for a full mailbox" => {
            Box::pin(async move {
                use crate::net::session::FolderExchange;
                let env = new_env("t6", true, vec![]).await;
                let registry = FolderRegistry::new();
                let (tx, mut rx) = mpsc::channel::<FolderMsg>(1);
                registry.register_sender(FOLDER, tx.clone());
                tx.send(FolderMsg::Wake).await.expect("fill");
                let exchange = serve::LocalFolderExchange {
                    registry,
                    store: env.store.clone(),
                    trust: env.actor.trust.clone(),
                    offers: Arc::new(serve::Offers::default()),
                    clock: env.actor.options.clock.clone(),
                };
                let batch = IndexBatch {
                    folder_id: FOLDER,
                    index_id: 1,
                    files: vec![],
                    last_seq: 0,
                    epoch: 0,
                };
                let peer = env.peer;
                let forward =
                    tokio::spawn(async move { exchange.forward_batch(&peer, batch).await });
                tokio::task::yield_now().await;
                assert!(matches!(rx.recv().await, Some(FolderMsg::Wake)));
                let next = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
                    .await
                    .expect("the batch must arrive once the mailbox drains");
                let Some(FolderMsg::RemoteBatch(_, _, done)) = next else {
                    panic!("the batch must arrive");
                };
                done.send(crate::folder::BatchOutcome {
                    violations: 3,
                    resync: false,
                })
                .expect("reply");
                let applied = forward.await.expect("forward");
                assert_eq!(applied.violations, 3);
            })
            .await
        }
        "the published state starts from the real index id" => {
            Box::pin(async move {
                use crate::net::session::FolderExchange;
                let env = new_env("t6", true, vec![]).await;
                env.actor.ctx.set_shared(env.peer, true);
                let registry = FolderRegistry::new();
                registry.register(env.actor.ctx.clone());
                let exchange = serve::LocalFolderExchange {
                    registry,
                    store: env.store.clone(),
                    trust: env.actor.trust.clone(),
                    offers: Arc::new(serve::Offers::default()),
                    clock: env.actor.options.clock.clone(),
                };
                let published = exchange.published(&env.peer, FOLDER).expect("published");
                let expected = env.row().await.index_id;
                assert_ne!(expected, 0);
                assert_eq!(published.index_id, expected);
            })
            .await
        }
        "hostile rows are counted as violations" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                let hashless = env.file(
                    "doc.txt",
                    Kind::File,
                    fld(1, None, false),
                    env.peer_version(1),
                    env.peer,
                );
                let wide = Version::from_pairs((0..=MAX_AXES as u64).map(|a| (a, 1)).collect());
                let oversize = env.file(
                    "wide.txt",
                    Kind::File,
                    fld(1, Some(hash(b"W")), false),
                    wide,
                    env.peer,
                );
                let reserved = [
                    "sub/.Git/config",
                    "sub/.g\u{200c}it/config",
                    ".Synche/folder.toml",
                    ".syn\u{feff}che/folder.toml",
                    ".\u{17f}ynche/folder.toml",
                ];
                let mut batch = vec![hashless, oversize];
                batch.extend(reserved.map(|rel| {
                    env.file(
                        rel,
                        Kind::File,
                        fld(1, Some(hash(b"H")), false),
                        env.peer_version(1),
                        env.peer,
                    )
                }));
                assert_eq!(env.apply_batch(batch).await, 7);
                assert!(env.stored_file("wide.txt").await.is_none());
                for rel in reserved {
                    assert!(env.stored_file(rel).await.is_none(), "{rel:?}");
                    assert!(env.need_state(rel).is_none(), "{rel:?}");
                }
            })
            .await
        }
        "commit onto an absent target refuses an appeared file" => {
            Box::pin(async move {
                let env = new_env("t6", true, vec![]).await;
                std::fs::write(env.abs("doc.txt"), b"APPEARED").expect("appeared");
                let tmp = env.actor.ctx.tmp_dir();
                std::fs::create_dir_all(&tmp).expect("tmp");
                let staged = tmp.join("staged-new");
                std::fs::write(&staged, b"incoming").expect("stage");
                let Err(error) = commit::commit_file(
                    &env.root,
                    &RelativePath::try_new("doc.txt").expect("path"),
                    &staged,
                    None,
                    None,
                    &|_| false,
                ) else {
                    panic!("an appeared target must not be replaced");
                };
                assert!(commit::is_target_moved(&error));
                assert_eq!(env.disk_bytes("doc.txt"), b"APPEARED".to_vec());
            })
            .await
        }
        "changed displaced content is kept as a copy or quarantined" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                let tmp = env.actor.ctx.tmp_dir();
                std::fs::create_dir_all(&tmp).expect("tmp");
                let displaced = tmp.join("displaced-file");
                std::fs::write(&displaced, b"DISPLACED").expect("displaced");
                let origin = RelativePath::try_new("doc.txt").expect("path");
                let base = env.peer_version(1);
                let mut bs = BatchState::new();
                env.actor
                    .keep_displaced(&displaced, &origin, &base, &mut bs)
                    .await;
                env.actor.flush(&mut bs).await;
                assert!(!displaced.exists(), "the displaced file must leave tmp");
                assert!(
                    survives(&env, b"DISPLACED"),
                    "the displaced content must be kept as a conflict copy"
                );
                let odd = tmp.join("displaced-dir");
                std::fs::create_dir_all(odd.join("inner")).expect("dir");
                let mut bs = BatchState::new();
                env.actor
                    .keep_displaced(&odd, &origin, &base, &mut bs)
                    .await;
                assert!(
                    !odd.exists(),
                    "a displaced entry that cannot be a copy leaves tmp"
                );
                assert!(env.abs(".synche/displaced").is_dir());
            })
            .await
        }
        #[cfg(unix)]
        "symlink loser leaves a copy" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                std::os::unix::fs::symlink("local-target", env.abs("ln")).expect("symlink");
                env.settle().await;
                let local = env.stored_file("ln").await.expect("row");
                assert_eq!(local.kind, Kind::Symlink);
                let mut remote = env.file(
                    "ln",
                    Kind::File,
                    fld(3, Some(hash(b"abc")), false),
                    env.peer_version(1),
                    env.peer,
                );
                remote.mtime_ns = i64::MAX;
                env.apply_batch(vec![remote]).await;
                let copies: Vec<_> = std::fs::read_dir(&env.root)
                    .expect("dir")
                    .filter_map(Result::ok)
                    .filter(|entry| entry.file_name().to_string_lossy().contains("_CONFLICT_"))
                    .collect();
                assert!(
                    copies.iter().any(|entry| std::fs::read_link(entry.path())
                        .is_ok_and(|target| target == std::path::Path::new("local-target"))),
                    "the displaced symlink must be kept as a symlink copy"
                );
            })
            .await
        }
        "local directory winning a conflict writes the merged row" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                tokio::fs::create_dir_all(env.abs("box"))
                    .await
                    .expect("dir");
                env.settle().await;
                let local = env.stored_file("box").await.expect("row");
                let mut remote = env.file(
                    "box",
                    Kind::Symlink,
                    fld(0, None, false),
                    env.peer_version(1),
                    env.peer,
                );
                remote.symlink_target = Some("elsewhere".to_string());
                env.apply_batch(vec![remote]).await;
                let stored = env.stored_file("box").await.expect("row");
                assert!(env.abs("box").is_dir(), "the local directory stays");
                assert_eq!(stored.kind, Kind::Dir);
                assert!(
                    std::fs::read_dir(&env.root)
                        .expect("dir")
                        .filter_map(Result::ok)
                        .any(|entry| entry.file_name().to_string_lossy().contains("_CONFLICT_")),
                    "the losing symlink must be kept as a copy"
                );
                assert!(
                    stored.version.get(env.peer_replica).is_some(),
                    "the merged row must dominate the peer's claim: {:?} vs {:?}",
                    stored.version,
                    local.version
                );
            })
            .await
        }
        #[cfg(unix)]
        "ancestor swapped for a symlink before a pull commit" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                let _ = env.seed_dir_row("sub", env.peer_version(1), env.peer).await;
                let _ = env
                    .seed_file(
                        "sub/a.txt",
                        b"OLD",
                        env.peer_version(1),
                        env.peer,
                        1_000,
                        false,
                    )
                    .await;
                let remote = env.file(
                    "sub/a.txt",
                    Kind::File,
                    fld(3, Some(hash(b"NEW")), false),
                    env.peer_version(2),
                    env.peer,
                );
                env.apply_batch(vec![remote]).await;
                let root = env.root.clone();
                env.actor.hook = Some(Arc::new(move |point| {
                    if point == "before_commit" {
                        std::fs::rename(root.join("sub"), root.join("sub.real"))
                            .expect("move aside");
                        std::os::unix::fs::symlink("sub.real", root.join("sub")).expect("swap");
                    }
                }));
                let staged = env.root.parent().expect("parent").join("staged-t6.part");
                std::fs::write(&staged, b"NEW").expect("stage");
                env.actor
                    .handle_pull_done(
                        RelativePath::try_new("sub/a.txt").expect("path"),
                        staged,
                        None,
                    )
                    .await;
                assert_eq!(
                    std::fs::read(env.abs("sub.real/a.txt")).expect("kept"),
                    b"OLD".to_vec(),
                    "nothing may be written through the swapped ancestor"
                );
            })
            .await
        }
        #[cfg(unix)]
        "tombstone through an ancestor swapped for a symlink" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                let _ = env.seed_dir_row("sub", env.peer_version(1), env.peer).await;
                let _ = env
                    .seed_file(
                        "sub/a.txt",
                        b"KEEP",
                        env.peer_version(1),
                        env.peer,
                        1_000,
                        false,
                    )
                    .await;
                let root = env.root.clone();
                env.actor.hook = Some(Arc::new(move |point| {
                    if point == "before_delete" {
                        std::fs::rename(root.join("sub"), root.join("sub.real"))
                            .expect("move aside");
                        std::os::unix::fs::symlink("sub.real", root.join("sub")).expect("swap");
                    }
                }));
                let tomb = env.file(
                    "sub/a.txt",
                    Kind::File,
                    fld(0, None, true),
                    env.peer_version(2),
                    env.peer,
                );
                env.apply_batch(vec![tomb]).await;
                assert_eq!(
                    std::fs::read(env.abs("sub.real/a.txt")).expect("kept"),
                    b"KEEP".to_vec(),
                    "nothing may be deleted through the swapped ancestor"
                );
            })
            .await
        }
        "tombstone commit keeps a file rewritten after the recheck" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                let _ = env
                    .seed_file(
                        "doc.txt",
                        b"OLD",
                        env.peer_version(1),
                        env.peer,
                        1_000,
                        false,
                    )
                    .await;
                let path = env.abs("doc.txt");
                env.actor.hook = Some(Arc::new(move |point| {
                    if point == "before_delete" {
                        std::fs::write(&path, b"REWRITTEN-AFTER-RECHECK").expect("rewrite");
                    }
                }));
                let tomb = env.file(
                    "doc.txt",
                    Kind::File,
                    fld(0, None, true),
                    env.peer_version(2),
                    env.peer,
                );
                env.apply_batch(vec![tomb]).await;
                assert!(!env.abs("doc.txt").exists());
                assert!(
                    survives(&env, b"REWRITTEN-AFTER-RECHECK"),
                    "the rewritten content must be kept as a copy"
                );
                assert!(env.stored_file("doc.txt").await.expect("row").deleted);
            })
            .await
        }
        "directory over a file keeps a file rewritten after the recheck" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                let _ = env
                    .seed_file("node", b"OLD", env.peer_version(1), env.peer, 1_000, false)
                    .await;
                let path = env.abs("node");
                env.actor.hook = Some(Arc::new(move |point| {
                    if point == "before_delete" {
                        std::fs::write(&path, b"REWRITTEN-AFTER-RECHECK").expect("rewrite");
                    }
                }));
                let dir = env.file(
                    "node",
                    Kind::Dir,
                    fld(0, None, false),
                    env.peer_version(2),
                    env.peer,
                );
                env.apply_batch(vec![dir]).await;
                assert!(env.abs("node").is_dir());
                assert!(
                    survives(&env, b"REWRITTEN-AFTER-RECHECK"),
                    "the rewritten content must be kept as a copy"
                );
            })
            .await
        }
        "paused folder drops a remote batch" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                let _ = env
                    .seed_file(
                        "keep.txt",
                        b"KEEP",
                        env.peer_version(1),
                        env.peer,
                        1_000,
                        false,
                    )
                    .await;
                env.actor.pause("root missing").await;
                let tomb = env.file(
                    "keep.txt",
                    Kind::File,
                    fld(0, None, true),
                    env.peer_version(2),
                    env.peer,
                );
                let fresh = env.file(
                    "fresh",
                    Kind::Dir,
                    fld(0, None, false),
                    env.peer_version(1),
                    env.peer,
                );
                let mut hostile = env.file(
                    "bad.txt",
                    Kind::File,
                    fld(1, None, false),
                    env.peer_version(1),
                    env.peer,
                );
                hostile.seq = 9;
                assert_eq!(env.apply_batch(vec![tomb, fresh, hostile]).await, 0);
                assert_eq!(env.disk_bytes("keep.txt"), b"KEEP".to_vec());
                assert!(!env.abs("fresh").exists());
                assert!(!env.stored_file("keep.txt").await.expect("row").deleted);
                assert!(env.stored_file("fresh").await.is_none());
                assert!(
                    env.store
                        .progress_for(FOLDER, &env.peer)
                        .await
                        .expect("progress")
                        .is_none(),
                    "a dropped batch records no progress"
                );
            })
            .await
        }
        #[cfg(unix)]
        "tmp sweep quarantines displaced content and expires links" => {
            Box::pin(async move {
                let env = new_env("t6", true, vec![]).await;
                let tmp = env.actor.ctx.tmp_dir();
                let parked = env.actor.ctx.parked_dir();
                std::fs::create_dir_all(&tmp).expect("tmp");
                std::fs::write(tmp.join("doc.txt.1-1.del.displaced"), b"PRECIOUS")
                    .expect("displaced");
                let stale_link = commit::part_path(
                    &tmp,
                    &RelativePath::try_new("gone.lnk").expect("path"),
                    &hash(b"GONE"),
                )
                .with_extension("part.link");
                std::os::unix::fs::symlink("target", &stale_link).expect("stale link");
                commit::sweep_tmp(&tmp, &parked, &env.actor.needs).expect("sweep");
                assert!(
                    std::fs::symlink_metadata(&stale_link).is_err(),
                    "an unwanted staged link is expired"
                );
                let quarantined: Vec<_> = std::fs::read_dir(env.abs(".synche/displaced"))
                    .expect("quarantine")
                    .filter_map(Result::ok)
                    .collect();
                assert!(
                    quarantined
                        .iter()
                        .any(|entry| std::fs::read(entry.path()).is_ok_and(|b| b == b"PRECIOUS")),
                    "displaced content moves to the quarantine instead of being deleted"
                );
                let target = RelativePath::try_new("restore.txt").expect("path");
                let stem = format!("{}.7.del", commit::path_key(&target));
                let held = tmp.join(format!("{stem}{}", commit::DISPLACED_SUFFIX));
                std::fs::write(&held, b"RESTORED").expect("displaced");
                std::fs::write(
                    tmp.join(format!("{stem}{}", commit::ORIGIN_SUFFIX)),
                    target.as_str(),
                )
                .expect("sidecar");
                commit::sweep_tmp(&tmp, &parked, &env.actor.needs).expect("sweep restore");
                assert_eq!(
                    std::fs::read(env.abs("restore.txt")).expect("origin"),
                    b"RESTORED".to_vec(),
                    "an unhandled displaced delete is restored to its absent origin"
                );
                assert!(std::fs::symlink_metadata(&held).is_err());
                assert!(
                    !std::fs::read_dir(env.abs(".synche/displaced"))
                        .expect("quarantine")
                        .filter_map(Result::ok)
                        .any(|entry| std::fs::read(entry.path()).is_ok_and(|b| b == b"RESTORED"))
                );
                let numbered = tmp.join(format!(
                    "{}.del.displaced.3",
                    commit::path_key(&RelativePath::try_new("numbered.txt").expect("path"))
                ));
                std::fs::write(&numbered, b"NUMBERED").expect("numbered displaced");
                let spaced = RelativePath::try_new(" spaced.txt ").expect("spaced path");
                let spaced_stem = format!("{}.9.del", commit::path_key(&spaced));
                std::fs::write(
                    tmp.join(format!("{spaced_stem}{}", commit::DISPLACED_SUFFIX)),
                    b"SPACED",
                )
                .expect("spaced displaced");
                std::fs::write(
                    tmp.join(format!("{spaced_stem}{}", commit::ORIGIN_SUFFIX)),
                    spaced.as_str(),
                )
                .expect("spaced sidecar");
                let outside = env._dirs.path().join("outside");
                std::fs::create_dir_all(&outside).expect("outside dir");
                std::os::unix::fs::symlink(&outside, env.abs("ln")).expect("ancestor link");
                let linked = RelativePath::try_new("ln/through.txt").expect("linked path");
                let linked_stem = format!("{}.10.del", commit::path_key(&linked));
                std::fs::write(
                    tmp.join(format!("{linked_stem}{}", commit::DISPLACED_SUFFIX)),
                    b"THROUGH",
                )
                .expect("linked displaced");
                std::fs::write(
                    tmp.join(format!("{linked_stem}{}", commit::ORIGIN_SUFFIX)),
                    linked.as_str(),
                )
                .expect("linked sidecar");
                commit::sweep_tmp(&tmp, &parked, &env.actor.needs).expect("sweep extensions");
                assert!(
                    std::fs::read_dir(env.abs(".synche/displaced"))
                        .expect("quarantine")
                        .filter_map(Result::ok)
                        .any(|entry| std::fs::read(entry.path()).is_ok_and(|b| b == b"NUMBERED")),
                    "a numbered displaced name is quarantined, not unlinked"
                );
                assert_eq!(
                    std::fs::read(env.abs(" spaced.txt ")).expect("spaced origin"),
                    b"SPACED".to_vec(),
                    "the sidecar path is read verbatim"
                );
                assert!(!env.abs("spaced.txt").exists());
                assert!(!outside.join("through.txt").exists());
                assert!(
                    std::fs::read_dir(env.abs(".synche/displaced"))
                        .expect("quarantine")
                        .filter_map(Result::ok)
                        .any(|entry| std::fs::read(entry.path()).is_ok_and(|b| b == b"THROUGH")),
                    "a restore over a symlinked ancestor quarantines instead of writing through"
                );
            })
            .await
        }
        "failed pull of a replaced need records nothing" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                let old = env.file(
                    "doc.txt",
                    Kind::File,
                    fld(1, Some(hash(b"A")), false),
                    env.peer_version(1),
                    env.peer,
                );
                let new = env.file(
                    "doc.txt",
                    Kind::File,
                    fld(1, Some(hash(b"B")), false),
                    env.peer_version(2),
                    env.peer,
                );
                env.put_pull_need("doc.txt", new.clone());
                let path = RelativePath::try_new("doc.txt").expect("path");
                let tracked = env.actor.needs.get(&path).expect("need").row.clone();
                let mut stale = tracked.clone();
                stale.target = old;
                let staged = env.root.parent().expect("parent").join("fail.part");
                std::fs::write(&staged, b"A").expect("stage");
                env.actor.fail_pull(&stale, &staged, "mismatch").await;
                assert_eq!(
                    env.actor.needs.get(&path).expect("need").row.attempts,
                    0,
                    "a replaced need keeps its own backoff"
                );
                std::fs::write(&staged, b"B").expect("stage");
                env.actor.fail_pull(&tracked, &staged, "mismatch").await;
                assert_eq!(env.actor.needs.get(&path).expect("need").row.attempts, 1);
            })
            .await
        }
        "move aside failure keeps the replaced content" => {
            Box::pin(async move {
                let env = new_env("t6", true, vec![]).await;
                let target = env.abs("doc.txt");
                std::fs::write(&target, b"old-content").expect("old");
                let old_sig = super::sys::lstat(&target).expect("stat").sig();
                std::fs::write(&target, b"newer-and-longer-content").expect("changed");
                let tmp = env.actor.ctx.tmp_dir();
                std::fs::create_dir_all(&tmp).expect("tmp");
                let staged = tmp.join("staged-aside");
                std::fs::write(&staged, b"incoming").expect("stage");
                for n in 0..1000u32 {
                    let aside = if n == 0 {
                        "staged-aside.displaced".to_string()
                    } else {
                        format!("staged-aside.displaced.{n}")
                    };
                    std::fs::write(tmp.join(aside), b"").expect("aside blocker");
                }
                let error = commit::commit_file(
                    &env.root,
                    &RelativePath::try_new("doc.txt").expect("path"),
                    &staged,
                    Some(old_sig),
                    None,
                    &|_| false,
                )
                .expect_err("move aside must fail with every name taken");
                assert_eq!(
                    env.disk_bytes("doc.txt"),
                    b"newer-and-longer-content".to_vec(),
                    "a failed move aside must swap the pre-commit disk content back"
                );
                assert_eq!(
                    std::fs::read(&staged).expect("staged"),
                    b"incoming".to_vec()
                );
                assert!(!commit::is_target_moved(&error));
            })
            .await
        }
        "long nested path tombstone deletes" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                let deep = format!(
                    "{}.txt",
                    (0..24)
                        .map(|i| format!("seg{i:0>8}"))
                        .collect::<Vec<_>>()
                        .join("/")
                );
                let abs = env.abs(&deep);
                tokio::fs::create_dir_all(abs.parent().expect("parent"))
                    .await
                    .expect("dirs");
                std::fs::write(&abs, b"DEEP").expect("deep file");
                let row = env.file(
                    &deep,
                    Kind::File,
                    fld(4, Some(hash(b"DEEP")), false),
                    env.peer_version(1),
                    env.peer,
                );
                let sig = super::sys::lstat(&abs).expect("stat").sig();
                env.put_row(row, Some(sig), false).await;
                let tombstone = env.file(
                    &deep,
                    Kind::File,
                    fld(0, None, true),
                    env.peer_version(2),
                    env.peer,
                );
                env.apply_batch(vec![tombstone]).await;
                assert!(!abs.exists(), "a long nested path must still be deletable");
                let stored = env.stored_file(&deep).await.expect("row");
                assert!(stored.deleted, "the tombstone must be recorded");
                assert_eq!(env.need_state(&deep), None, "no failed need may remain");
            })
            .await
        }
        "tombstone rows never match disk content" => {
            Box::pin(async move {
                let env = new_env("t6", true, vec![]).await;
                let mut row = env.file(
                    "doc.txt",
                    Kind::File,
                    fld(1, Some(hash(b"A")), false),
                    env.peer_version(1),
                    env.peer,
                );
                let content = super::author::DiskContent::Regular {
                    hash: hash(b"A"),
                    executable: false,
                };
                assert!(super::author::disk_matches_row(&content, &row));
                row.deleted = true;
                assert!(!super::author::disk_matches_row(&content, &row));
            })
            .await
        }
        #[cfg(unix)]
        "symlink conflict copy waits for the holdoff" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                std::os::unix::fs::symlink("local-target", env.abs("ln")).expect("symlink");
                env.settle().await;
                env.actor
                    .options
                    .holdoff
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                let mut remote = env.file(
                    "ln",
                    Kind::File,
                    fld(3, Some(hash(b"abc")), false),
                    env.peer_version(1),
                    env.peer,
                );
                remote.mtime_ns = i64::MAX;
                env.apply_batch(vec![remote]).await;
                let copies = std::fs::read_dir(&env.root)
                    .expect("dir")
                    .filter_map(Result::ok)
                    .filter(|entry| entry.file_name().to_string_lossy().contains("_CONFLICT_"))
                    .count();
                assert_eq!(copies, 0, "no copy is authored while the holdoff is on");
                assert!(
                    std::fs::read_link(env.abs("ln")).is_ok(),
                    "the local symlink stays"
                );
            })
            .await
        }
        "a batch trusts the stored records without verifying them again" => {
            Box::pin(async move {
                let mut env = new_env("t6", true, vec![]).await;
                let rows = env
                    .store
                    .test_exec("UPDATE replicas SET sig = zeroblob(64)", &[])
                    .await;
                assert_eq!(rows, 2, "the seeded peer record and our own");
                let remote = env.file(
                    "dir",
                    Kind::Dir,
                    fld(0, None, false),
                    env.peer_version(1),
                    env.peer,
                );
                env.apply_batch(vec![remote]).await;
                assert!(
                    env.abs("dir").is_dir(),
                    "signatures are checked at ingest, never per applied row"
                );
            })
            .await
        }
        other => panic!("unknown T6 row: {other}"),
    }
}

const T7_ROWS: &[&str] = &[
    "offline deleted tree is tombstoned deepest first",
    "matching marker tombstones offline deletes",
    "marker missing at start pauses",
    "marker missing before a runtime rescan pauses",
    "marker gone mid-walk stops before the next tombstone chunk",
    "hinted rescan of a missing file with the marker gone pauses",
    "dev change with equal generation runs restore mode",
    "a root that comes back incomplete deletes nothing",
    "interrupted restore resumes in restore mode",
    "older backup marker re-adopts",
    "in-place restore re-adopts",
    "replaced root fails the guard",
    "git exclude line is written once",
    "git exclude line needs a capable git",
    "foreign adoption re-adopts",
    "foreign folder id pauses",
    #[cfg(unix)]
    "unreadable subtree is not tombstoned",
    "nested mount is not descended",
    "marker generation ahead rotates the index",
    "store generation ahead re-adopts",
    "crash between marker and store writes rotates",
    "offer into a foreign marker adopts after confirmation",
    #[cfg(unix)]
    "unreadable file keeps its row and reports an item error",
    "delete after a generation bump does not pause",
    "remote batch bumps the generation",
    #[cfg(unix)]
    "readdir failure is an error not a short listing",
    #[cfg(unix)]
    "non-utf8 and non-normalized names are item errors",
    "hint buffer coalesces and overflows to a rescan",
    "linked worktree exclude goes to the common directory",
    "unmounted root drops a remote batch",
    "unmounted root drops a finished pull",
    "store guard failure drops a batch without pausing",
    "hinted scan keeps restore pending",
    "chunked scan stops when the marker vanishes between chunks",
    "restore chunks never tombstone absent rows",
    "persisted user pause survives a restart",
    "readopt resumes the folder",
    "watch limit error is noted",
    "a dev change keeps the old root dev until the restore walk completes",
    "a failed marker write leaves the store generation",
];

#[tokio::test]
async fn t7_marker_and_scan_safety() {
    for name in T7_ROWS {
        run_t7_row(name).await;
    }
}

async fn run_t7_row(name: &str) {
    match name {
        "matching marker tombstones offline deletes" => Box::pin(async move {
            let mut env = new_env("t7", true, vec![]).await;
            env.settle().await;
            let file = env
                .seed_file(
                    "a.txt",
                    b"CONTENT",
                    env.peer_version(1),
                    env.peer,
                    1_000,
                    false,
                )
                .await;
            std::fs::remove_file(env.abs("a.txt")).expect("offline delete");
            env.actor.run_scan(None).await;
            let stored = env.stored_file("a.txt").await.expect("row");
            assert!(stored.deleted, "the offline delete must become a tombstone");
            assert!(stored.version.get(env.local_replica).is_some());
            assert!(
                stored.version.compare(&file.version) == crate::model::Cmp::Dominates,
                "the tombstone must dominate the deleted version"
            );
        })
        .await,
        "offline deleted tree is tombstoned deepest first" => Box::pin(async move {
            let mut env = new_env("t7", true, vec![]).await;
            env.settle().await;
            let _ = env.seed_dir_row("d", env.peer_version(1), env.peer).await;
            let _ = env.seed_dir_row("d/e", env.peer_version(1), env.peer).await;
            let _ = env
                .seed_file(
                    "d/e/f.txt",
                    b"F",
                    env.peer_version(1),
                    env.peer,
                    1_000,
                    false,
                )
                .await;
            std::fs::remove_dir_all(env.abs("d")).expect("offline delete");
            env.actor.run_scan(None).await;
            let mut seqs = Vec::new();
            for path in ["d/e/f.txt", "d/e", "d"] {
                let stored = env.stored_file(path).await.expect("row");
                assert!(stored.deleted, "{path} must be tombstoned");
                seqs.push(stored.seq);
            }
            assert!(
                seqs[0] < seqs[1] && seqs[1] < seqs[2],
                "children must be tombstoned before their parents: {seqs:?}"
            );
        })
        .await,
        "marker missing at start pauses" => Box::pin(async move {
            let mut env = new_env("t7", true, vec![]).await;
            let _ = env
                .seed_file(
                    "a.txt",
                    b"CONTENT",
                    env.peer_version(1),
                    env.peer,
                    1_000,
                    false,
                )
                .await;
            tokio::fs::remove_dir_all(env.abs(".synche"))
                .await
                .expect("rm marker");
            let _ = env.actor.initialize().await;
            assert!(
                matches!(env.actor.state, super::FolderStateKind::Paused(_)),
                "a missing marker with a non-empty root must pause: {:?}",
                env.actor.state
            );
            let stored = env.stored_file("a.txt").await.expect("row");
            assert!(!stored.deleted, "no tombstones while paused");
            let mut empty = new_env("t7", true, vec![]).await;
            tokio::fs::remove_dir_all(empty.abs(".synche"))
                .await
                .expect("rm marker");
            let _ = empty.actor.initialize().await;
            assert!(
                matches!(empty.actor.state, super::FolderStateKind::Paused(_)),
                "an empty root must also pause: {:?}",
                empty.actor.state
            );
        })
        .await,
        "marker missing before a runtime rescan pauses" => Box::pin(async move {
            let mut env = new_env("t7", true, vec![]).await;
            let _ = env
                .seed_file(
                    "a.txt",
                    b"CONTENT",
                    env.peer_version(1),
                    env.peer,
                    1_000,
                    false,
                )
                .await;
            std::fs::remove_file(env.abs("a.txt")).expect("delete file");
            tokio::fs::remove_dir_all(env.abs(".synche"))
                .await
                .expect("rm marker");
            env.actor.run_scan(None).await;
            assert!(
                matches!(env.actor.state, super::FolderStateKind::Paused(_)),
                "the runtime rescan must pause on the missing marker"
            );
            let stored = env.stored_file("a.txt").await.expect("row");
            assert!(!stored.deleted, "no tombstones while paused");
        })
        .await,
        "marker gone mid-walk stops before the next tombstone chunk" => Box::pin(async move {
            let mut env = new_env("t7", true, vec![]).await;
            env.settle().await;
            let _ = env
                .seed_file(
                    "b.txt",
                    b"KEEP",
                    env.peer_version(1),
                    env.peer,
                    1_000,
                    false,
                )
                .await;
            let root = super::sys::DirHandle::open_root(&env.root).expect("open root");
            let snapshot = marker::read_through(&root).expect("marker snapshot");
            std::fs::remove_file(env.abs(".synche/folder.toml")).expect("marker gone");
            match env.actor.light_guard(&root, &snapshot).await {
                super::scan::GuardResult::Paused(_) => {}
                other => panic!("the guard must pause on a changed marker: {other:?}"),
            }
            std::fs::remove_file(env.abs("b.txt")).expect("delete b");
            env.actor.run_scan(None).await;
            let stored = env.stored_file("b.txt").await.expect("row");
            assert!(
                !stored.deleted,
                "no tombstone may commit after the guard fails"
            );
        })
        .await,
        "hinted rescan of a missing file with the marker gone pauses" => Box::pin(async move {
            let mut env = new_env("t7", true, vec![]).await;
            let _ = env
                .seed_file(
                    "c.txt",
                    b"CONTENT",
                    env.peer_version(1),
                    env.peer,
                    1_000,
                    false,
                )
                .await;
            std::fs::remove_file(env.abs("c.txt")).expect("delete file");
            tokio::fs::remove_dir_all(env.abs(".synche"))
                .await
                .expect("rm marker");
            env.actor
                .run_scan(Some(vec![RelativePath::try_new("c.txt").expect("path")]))
                .await;
            assert!(matches!(env.actor.state, super::FolderStateKind::Paused(_)));
            let stored = env.stored_file("c.txt").await.expect("row");
            assert!(
                !stored.deleted,
                "no tombstone from a hinted rescan without a marker"
            );
        })
        .await,
        "dev change with equal generation runs restore mode" => Box::pin(async move {
            let mut env = new_env("t7", true, vec![]).await;
            let _ = env
                .seed_file(
                    "keep.txt",
                    b"KEEP",
                    env.peer_version(1),
                    env.peer,
                    1_000,
                    false,
                )
                .await;
            let _ = env
                .seed_file(
                    "gone.txt",
                    b"GONE",
                    env.peer_version(1),
                    env.peer,
                    1_000,
                    false,
                )
                .await;
            std::fs::remove_file(env.abs("gone.txt")).expect("backup misses the file");
            let index_id = env.row().await.index_id;
            env.store
                .set_progress(FOLDER, &env.peer, index_id, 50)
                .await
                .expect("seed progress");
            env.set_flags(false, Some(999_999), Some(1), None).await;
            env.actor.restore_mode = false;
            env.actor.run_scan(None).await;
            assert!(
                env.stored_file("gone.txt").await.is_none(),
                "restore mode drops the missing row without a tombstone"
            );
            let stored = env.stored_file("keep.txt").await.expect("kept row");
            assert!(!stored.deleted, "no tombstones in restore mode");
            let row = env.row().await;
            assert!(!row.restore_pending, "the completed walk clears the flag");
            assert!(
                row.root_dev != 999_999,
                "the final chunk writes the real root dev: {:?}",
                row.root_dev
            );
            assert!(
                env.store
                    .progress_for(FOLDER, &env.peer)
                    .await
                    .expect("progress")
                    .is_none(),
                "restore mode deletes the progress rows"
            );
        })
        .await,
        "a root that comes back incomplete deletes nothing" => Box::pin(async move {
            let mut env = new_env("t7", true, vec![]).await;
            for name in ["keep.txt", "late.txt"] {
                let _ = env
                    .seed_file(name, b"DATA", env.peer_version(1), env.peer, 1_000, false)
                    .await;
            }
            let away = env.root.with_extension("away");
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            std::fs::rename(&env.root, &away).expect("root goes away");
            env.actor.run_scan(None).await;
            assert_eq!(env.actor.state.paused_reason(), Some(marker::ROOT_MISSING));
            std::fs::create_dir(&env.root).expect("empty mount point");
            env.actor.resume_returned_root().await;
            assert!(env.actor.state.paused(), "an empty root must not resume");
            marker::write(
                &env.root,
                &marker::read_via_path(&away)
                    .ok()
                    .and_then(|found| match found {
                        marker::MarkerState::Present(marker) => Some(marker),
                        _ => None,
                    })
                    .expect("marker"),
            )
            .expect("copied marker");
            env.actor.root_retry_at = 0;
            env.actor.resume_returned_root().await;
            assert!(env.actor.state.paused(), "a copy in progress must not resume");
            std::fs::remove_dir_all(&env.root).expect("mount point goes");
            std::fs::remove_file(away.join("late.txt")).expect("not copied yet");
            std::fs::rename(&away, &env.root).expect("root comes back");
            env.actor.root_retry_at = 0;
            env.actor.resume_returned_root().await;
            assert!(!env.actor.state.paused(), "the returned root resumes");
            assert!(env.actor.ctx.status().warning.is_none());
            assert!(
                env.stored_file("late.txt").await.is_none(),
                "a file missing from a returned root is fetched again, not tombstoned"
            );
            assert!(!env.stored_file("keep.txt").await.expect("row").deleted);
        })
        .await,
        "interrupted restore resumes in restore mode" => Box::pin(async move {
            let mut env = new_env("t7", true, vec![]).await;
            let _ = env
                .seed_file(
                    "gone.txt",
                    b"GONE",
                    env.peer_version(1),
                    env.peer,
                    1_000,
                    false,
                )
                .await;
            std::fs::remove_file(env.abs("gone.txt")).expect("file missing");
            let real_dev = super::sys::lstat(&env.root).expect("stat").dev;
            env.set_flags(true, Some(999_999), Some(1), None).await;
            env.actor.restore_mode = true;
            env.actor.run_scan(None).await;
            let row = env.row().await;
            assert!(!row.restore_pending, "the completed scan clears the flag");
            assert_eq!(
                row.root_dev, real_dev,
                "root_dev is written when the scan completes"
            );
            assert!(
                env.stored_file("gone.txt").await.is_none(),
                "the missing row is dropped, not tombstoned"
            );
        })
        .await,
        "older backup marker re-adopts" => Box::pin(async move {
            let mut env = new_env("t7", true, vec![]).await;
            let _ = env
                .seed_file(
                    "edited.txt",
                    b"BACKUP-VERSION",
                    env.peer_version(1),
                    env.peer,
                    1_000,
                    false,
                )
                .await;
            env.set_flags(false, Some(999_999), Some(5), None).await;
            let old_adoption = env.row().await.adoption_id;
            marker::write(&env.root, &marker::Marker::new(FOLDER, old_adoption, 4))
                .expect("backup marker");
            std::fs::write(env.abs("edited.txt"), b"EDITED-AFTER-BACKUP")
                .expect("edit after backup");
            std::fs::write(env.abs("fresh.txt"), b"CREATED-AFTER-BACKUP")
                .expect("create after backup");
            std::fs::remove_file(env.abs("edited.txt-old")).ok();
            env.actor.run_scan(None).await;
            let row = env.row().await;
            assert_ne!(
                row.adoption_id, old_adoption,
                "the folder must re-adopt with a new adoption id"
            );
            let all = env.store.files_for_folder(FOLDER).await.expect("rows");
            assert!(
                all.iter().all(|stored| !stored.file.deleted),
                "re-adoption must not author tombstones"
            );
            assert!(
                env.store
                    .progress_for(FOLDER, &env.peer)
                    .await
                    .expect("progress")
                    .is_none(),
                "re-adopt deletes progress rows"
            );
            let edited = all
                .iter()
                .find(|stored| stored.file.path.as_str() == "edited.txt")
                .expect("edited row");
            assert_eq!(
                edited.file.hash,
                Some(hash(b"EDITED-AFTER-BACKUP")),
                "the edited file is authored as new"
            );
            assert!(edited.file.version.get(env.local_replica).is_some());
            assert!(
                all.iter()
                    .any(|stored| stored.file.path.as_str() == "fresh.txt"),
                "the created-after-backup file is authored as new"
            );
            assert!(
                !all.iter()
                    .any(|stored| stored.file.path.as_str() == "gone-row.txt"),
                "nothing tombstoned"
            );
        })
        .await,
        "in-place restore re-adopts" => Box::pin(async move {
            let mut env = new_env("t7", true, vec![]).await;
            env.set_flags(false, None, Some(7), None).await;
            let adoption = env.row().await.adoption_id;
            marker::write(&env.root, &marker::Marker::new(FOLDER, adoption, 5))
                .expect("restored marker");
            let decision = marker::decide(
                &env.actor.ctx.spec,
                &env.root,
                Some(env.row().await),
                marker::read_via_path(&env.root).expect("marker"),
                Some(super::sys::lstat(&env.root).expect("stat")),
                false,
                false,
            );
            assert!(
                matches!(decision, StartDecision::Readopt { .. }),
                "a generation behind the store must re-adopt: {decision:?}"
            );
            env.actor.cached_row_adoption = Some(adoption);
            env.actor.run_scan(None).await;
            assert_ne!(env.row().await.adoption_id, adoption);
        })
        .await,
        "replaced root fails the guard" => Box::pin(async move {
            let env = new_env("t7", true, vec![]).await;
            let root = super::sys::DirHandle::open_root(&env.root).expect("open root");
            let snapshot = marker::read_through(&root).expect("snapshot");
            std::fs::rename(&env.root, env.root.with_file_name("moved-aside")).expect("move root");
            std::fs::create_dir_all(&env.root).expect("new root");
            match env.actor.light_guard(&root, &snapshot).await {
                super::scan::GuardResult::Paused(_) => {}
                other => panic!("the replaced root must fail the guard: {other:?}"),
            }
        })
        .await,
        "git exclude line is written once" => Box::pin(async move {
            let dirs = TempDir::new().expect("temp dir");
            let repo = dirs.path().join("repo");
            let status = std::process::Command::new("git")
                .args(["init", "-q"])
                .arg(&repo)
                .status()
                .expect("git init");
            assert!(status.success(), "git init must succeed");
            let root = repo.join("sub");
            std::fs::create_dir_all(&root).expect("root");
            let mut env = new_env("t7", false, vec![]).await;
            let ctx = FolderCtx::new(env.actor.ctx.spec.clone(), root.clone());
            env.actor.ctx = ctx.clone();
            env.actor.adopt_folder(1).await.expect("adopt");
            marker::write_exclude_line(&root, crate::git::probe().await);
            marker::write_exclude_line(&root, crate::git::probe().await);
            let exclude = std::fs::read_to_string(repo.join(".git/info/exclude")).expect("exclude");
            let hits = exclude
                .lines()
                .filter(|line| line.contains("sub/.synche/"))
                .count();
            assert_eq!(
                hits, 1,
                "the exclude entry must be written exactly once: {exclude:?}"
            );
        })
        .await,
        "git exclude line needs a capable git" => Box::pin(async move {
            let dirs = TempDir::new().expect("temp dir");
            let repo = dirs.path().join("repo");
            let status = std::process::Command::new("git")
                .args(["init", "-q"])
                .arg(&repo)
                .status()
                .expect("git init");
            assert!(status.success(), "git init must succeed");
            let exclude = repo.join(".git/info/exclude");
            let before = std::fs::read(&exclude).ok();
            for git in [
                GitCapability::default(),
                GitCapability::from_version_output("git version 2.47.0"),
            ] {
                marker::write_exclude_line(&repo, git);
                assert_eq!(
                    std::fs::read(&exclude).ok(),
                    before,
                    "nothing is written under .git with {git:?}"
                );
            }
        })
        .await,
        "foreign adoption re-adopts" => Box::pin(async move {
            let mut env = new_env("t7", true, vec![]).await;
            std::fs::write(env.abs("a.txt"), b"CONTENT").expect("file");
            let generation = env.row().await.generation;
            marker::write(
                &env.root,
                &marker::Marker::new(FOLDER, 0xDEAD_u128, generation),
            )
            .expect("foreign marker");
            let _ = env.actor.initialize().await;
            let row = env.row().await;
            let marker_state = marker::read_via_path(&env.root).expect("marker");
            assert!(
                matches!(&marker_state, marker::MarkerState::Present(m) if m.adoption_id() == Some(row.adoption_id)),
                "the marker must be rewritten with the new adoption"
            );
            assert!(
                env.stored_file("a.txt").await.is_some(),
                "the disk file is authored as new"
            );
            let all = env.store.files_for_folder(FOLDER).await.expect("rows");
            assert!(all.iter().all(|stored| !stored.file.deleted));
        })
        .await,
        "foreign folder id pauses" => Box::pin(async move {
            let mut env = new_env("t7", true, vec![]).await;
            marker::write(&env.root, &marker::Marker::new(0xBADF00D_u128, 1, 1))
                .expect("foreign marker");
            let _ = env.actor.initialize().await;
            let paused_reason = match &env.actor.state {
                super::FolderStateKind::Paused(reason) => Some(reason.clone()),
                other => panic!("a different folder at the path must pause: {other:?}"),
            };
            assert!(
                paused_reason
                    .as_deref()
                    .is_some_and(|r| r.contains("mismatch"))
            );
        })
        .await,
        #[cfg(unix)]
        "unreadable subtree is not tombstoned" => Box::pin(async move {
            let mut env = new_env("t7", true, vec![]).await;
            env.settle().await;
            let _ = env
                .seed_file(
                    "locked/deep.txt",
                    b"DEEP",
                    env.peer_version(1),
                    env.peer,
                    1_000,
                    false,
                )
                .await;
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(env.abs("locked"), std::fs::Permissions::from_mode(0o000))
                    .expect("lock");
            }
            env.actor.run_scan(None).await;
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(env.abs("locked"), std::fs::Permissions::from_mode(0o755))
                    .expect("unlock");
            }
            let stored = env.stored_file("locked/deep.txt").await.expect("row");
            assert!(!stored.deleted, "an unlistable subtree must not tombstone");
            let warning = env.actor.ctx.status().warning;
            assert!(
                warning.as_ref().is_some_and(|w| w.contains("locked")),
                "the folder must show a walk warning: {warning:?}"
            );
            let errors = env
                .store
                .item_errors_for_folder(FOLDER)
                .await
                .expect("errors");
            assert!(
                errors.iter().any(|row| row.path.as_str() == "locked"),
                "the unreadable subdirectory must be an item error: {errors:?}"
            );
        })
        .await,
        "nested mount is not descended" => Box::pin(async move {
            let mut env = new_env("t7", true, vec![]).await;
            let _ = env
                .seed_file(
                    "sub/inner.txt",
                    b"INNER",
                    env.peer_version(1),
                    env.peer,
                    1_000,
                    false,
                )
                .await;
            let real_dev = super::sys::lstat(&env.root).expect("stat").dev;
            let rules = IgnoreRules::new(vec![]);
            let mut live = std::collections::HashMap::new();
            let inner_sig = super::sys::lstat(env.abs("sub/inner.txt").as_path())
                .expect("stat")
                .sig();
            live.insert(
                RelativePath::try_new("sub/inner.txt").expect("path"),
                (
                    env.stored_file("sub/inner.txt").await.expect("row"),
                    Some(inner_sig),
                ),
            );
            let output = run_walk(WalkInput {
                root: env.root.clone(),
                ignore_rules: rules,
                live,
                scopes: vec![Scope::All],
                root_dev: real_dev.wrapping_add(1),
                local_worktrees: Vec::new().into(),
                kept_ignores: super::ignore::KeptIgnores::default(),
                stop: tokio::sync::watch::channel(false).1,
            });
            assert!(
                output
                    .warnings
                    .iter()
                    .any(|warning| warning.contains("nested mount at sub")),
                "the nested mount must be reported: {:?}",
                output.warnings
            );
            assert!(
                !output
                    .missing
                    .iter()
                    .any(|(path, _)| path.as_str() == "sub/inner.txt"),
                "rows under the mount must not tombstone"
            );
        })
        .await,
        "marker generation ahead rotates the index" => Box::pin(async move {
            let mut env = new_env("t7", true, vec![]).await;
            let _ = env
                .seed_file(
                    "gone.txt",
                    b"GONE",
                    env.peer_version(1),
                    env.peer,
                    1_000,
                    false,
                )
                .await;
            std::fs::remove_file(env.abs("gone.txt")).expect("missing after restore");
            let _ = env
                .seed_file(
                    "here.txt",
                    b"HERE",
                    env.peer_version(1),
                    env.peer,
                    1_000,
                    false,
                )
                .await;
            env.set_flags(false, None, Some(4), None).await;
            let adoption = env.row().await.adoption_id;
            let old_index = env.row().await.index_id;
            marker::write(&env.root, &marker::Marker::new(FOLDER, adoption, 6))
                .expect("newer marker");
            let index_before = env.row().await.index_id;
            env.store
                .set_progress(FOLDER, &env.peer, index_before, 42)
                .await
                .expect("progress");
            env.actor.cached_row_adoption = Some(adoption);
            env.actor.run_scan(None).await;
            let row = env.row().await;
            assert_ne!(row.index_id, old_index, "the index id must rotate");
            assert!(
                !row.restore_pending,
                "the completed restore scan clears the flag"
            );
            assert!(
                env.store
                    .progress_for(FOLDER, &env.peer)
                    .await
                    .expect("progress")
                    .is_none(),
                "progress rows are deleted"
            );
            assert!(
                env.stored_file("gone.txt").await.is_none(),
                "restore mode drops the missing row without a tombstone"
            );
            let here = env.stored_file("here.txt").await.expect("row");
            assert!(!here.deleted);
        })
        .await,
        "store generation ahead re-adopts" => Box::pin(async move {
            let mut env = new_env("t7", true, vec![]).await;
            env.set_flags(false, None, Some(7), None).await;
            let adoption = env.row().await.adoption_id;
            marker::write(&env.root, &marker::Marker::new(FOLDER, adoption, 4))
                .expect("older marker");
            let decision = marker::decide(
                &env.actor.ctx.spec,
                &env.root,
                Some(env.row().await),
                marker::read_via_path(&env.root).expect("marker"),
                Some(super::sys::lstat(&env.root).expect("stat")),
                false,
                false,
            );
            assert!(matches!(decision, StartDecision::Readopt { .. }));
            env.actor.cached_row_adoption = Some(adoption);
            env.actor.run_scan(None).await;
            assert_ne!(env.row().await.adoption_id, adoption, "re-adopt");
        })
        .await,
        "crash between marker and store writes rotates" => Box::pin(async move {
            let mut env = new_env("t7", true, vec![]).await;
            let _ = env
                .seed_file(
                    "here.txt",
                    b"HERE",
                    env.peer_version(1),
                    env.peer,
                    1_000,
                    false,
                )
                .await;
            env.set_flags(false, None, Some(4), None).await;
            let adoption = env.row().await.adoption_id;
            let old_index = env.row().await.index_id;
            marker::write(&env.root, &marker::Marker::new(FOLDER, adoption, 5))
                .expect("ahead marker");
            env.actor.cached_row_adoption = Some(adoption);
            env.actor.run_scan(None).await;
            let row = env.row().await;
            assert_ne!(
                row.index_id, old_index,
                "outside ahead means a store restore"
            );
            let here = env.stored_file("here.txt").await.expect("row");
            assert!(
                !here.deleted && here.hash == Some(hash(b"HERE")),
                "nothing is lost on the store-restore path"
            );
        })
        .await,
        "offer into a foreign marker adopts after confirmation" => Box::pin(async move {
            let mut env = new_env("t7", false, vec![]).await;
            std::fs::write(env.abs("a.txt"), b"CONTENT").expect("file");
            let unmarked = marker::check_offer_target(&env.store, &env.root, &env.actor.ctx.spec)
                .await
                .expect("offer check");
            assert!(
                matches!(unmarked, OfferCheck::NeedsConfirmation),
                "a non-empty unmarked directory needs confirmation: {unmarked:?}"
            );
            marker::write(&env.root, &marker::Marker::new(0xBADF00D_u128, 77, 1))
                .expect("foreign marker");
            let check = marker::check_offer_target(&env.store, &env.root, &env.actor.ctx.spec)
                .await
                .expect("offer check");
            assert!(
                matches!(check, OfferCheck::NeedsConfirmation),
                "a foreign marker needs confirmation: {check:?}"
            );
            let mut tx = env.store.begin_folder_tx(0xBADF00D_u128).await.expect("tx");
            tx.ensure_folder_row("other").await.expect("foreign row");
            tx.commit().await.expect("commit");
            let refused = marker::check_offer_target(&env.store, &env.root, &env.actor.ctx.spec)
                .await
                .expect("offer check");
            assert!(
                matches!(refused, OfferCheck::Refused),
                "a marker of a folder this device already syncs is refused: {refused:?}"
            );
            env.actor.adopt_folder(1).await.expect("adopt");
            let row = env.row().await;
            let marker_state = marker::read_via_path(&env.root).expect("marker");
            assert!(
                matches!(&marker_state, marker::MarkerState::Present(m) if m.folder_id() == Some(FOLDER) && m.adoption_id() == Some(row.adoption_id)),
                "the marker must be rewritten for the offered folder"
            );
            env.actor.run_scan(None).await;
            assert!(
                env.stored_file("a.txt").await.is_some(),
                "existing files are authored as new on adopt"
            );
        })
        .await,
        #[cfg(unix)]
        "unreadable file keeps its row and reports an item error" => Box::pin(async move {
            use std::os::unix::fs::PermissionsExt;
            let mut env = new_env("t7", true, vec![]).await;
            let seeded = env
                .seed_file("doc.txt", b"A", env.peer_version(1), env.peer, 1_000, false)
                .await;
            std::fs::write(env.abs("doc.txt"), b"AB").expect("rewrite");
            std::fs::set_permissions(env.abs("doc.txt"), std::fs::Permissions::from_mode(0o000))
                .expect("lock");
            env.settle().await;
            std::fs::set_permissions(env.abs("doc.txt"), std::fs::Permissions::from_mode(0o644))
                .expect("unlock");
            let stored = env.stored_file("doc.txt").await.expect("row");
            assert_eq!(stored.hash, seeded.hash, "the row must stay unchanged");
            assert_eq!(stored.version, seeded.version);
            let errors = env
                .store
                .item_errors_for_folder(FOLDER)
                .await
                .expect("errors");
            assert!(
                errors.iter().any(|row| row.path.as_str() == "doc.txt"),
                "the unreadable file must be an item error: {errors:?}"
            );
        })
        .await,
        "delete after a generation bump does not pause" => Box::pin(async move {
            let mut env = new_env("t7", true, vec![]).await;
            let _ = env
                .seed_file("doc.txt", b"A", env.peer_version(1), env.peer, 1_000, false)
                .await;
            env.settle().await;
            std::fs::remove_file(env.abs("doc.txt")).expect("delete");
            env.actor.last_generation_bump_ms = 0;
            env.settle().await;
            let stored = env.stored_file("doc.txt").await.expect("row");
            assert!(stored.deleted, "the delete must be tombstoned");
            assert!(
                !env.actor.state.paused(),
                "the bump must not pause the scan"
            );
        })
        .await,
        "remote batch bumps the generation" => Box::pin(async move {
            let mut env = new_env("t7", true, vec![]).await;
            env.actor.last_generation_bump_ms = 0;
            let before = env.row().await.generation;
            let remote = env.file(
                "fresh",
                Kind::Dir,
                fld(0, None, false),
                env.peer_version(1),
                env.peer,
            );
            env.apply_batch(vec![remote]).await;
            assert!(env.row().await.generation > before);
            env.actor.last_generation_bump_ms = 0;
            env.actor.restore_mode = true;
            let guarded = env.row().await.generation;
            let remote = env.file(
                "second",
                Kind::Dir,
                fld(0, None, false),
                env.peer_version(1),
                env.peer,
            );
            env.apply_batch(vec![remote]).await;
            assert!(
                env.row().await.generation > guarded,
                "index commits bump the generation when the guard does not"
            );
        })
        .await,
        #[cfg(unix)]
        "readdir failure is an error not a short listing" => Box::pin(async move {
            let dirs = TempDir::new().expect("temp dir");
            std::fs::write(dirs.path().join("a"), b"1").expect("a");
            std::fs::write(dirs.path().join("b"), b"2").expect("b");
            let handle = super::sys::DirHandle::open_root(dirs.path()).expect("open");
            let calls = std::cell::Cell::new(0u32);
            let result = handle.entries_with(|dir| {
                calls.set(calls.get() + 1);
                if calls.get() == 2 {
                    unsafe { libc::close(-1) };
                    std::ptr::null_mut()
                } else {
                    unsafe { libc::readdir(dir) }
                }
            });
            assert!(
                result.is_err(),
                "a mid-listing error must not look complete"
            );
            assert_eq!(handle.entries().expect("full listing").len(), 2);
        })
        .await,
        #[cfg(unix)]
        "non-utf8 and non-normalized names are item errors" => Box::pin(async move {
            use std::os::unix::ffi::OsStrExt;
            let mut env = new_env("t7", true, vec![]).await;
            let written = std::fs::write(
                env.abs("")
                    .join(std::ffi::OsStr::from_bytes(b"bad-\xff.txt")),
                b"x",
            );
            assert!(
                written.is_ok() || cfg!(target_os = "macos"),
                "non-utf8 name: {written:?}"
            );
            let unsyncable = 1 + usize::from(written.is_ok());
            std::fs::write(env.abs("nfd-e\u{301}.txt"), b"y").expect("nfd name");
            env.settle().await;
            let errors = env
                .store
                .item_errors_for_folder(FOLDER)
                .await
                .expect("errors");
            assert!(
                errors.len() >= unsyncable,
                "every unsyncable name must be reported: {errors:?}"
            );
            assert!(
                env.stored_file("nfd-e\u{301}.txt").await.is_none(),
                "an unnormalized name must not be indexed"
            );
        })
        .await,
        "hint buffer coalesces and overflows to a rescan" => Box::pin(async move {
            let env = new_env("t7", true, vec![]).await;
            let ctx = env.actor.ctx.clone();
            let one = RelativePath::try_new("a.txt").expect("path");
            ctx.push_hints(false, [one.clone(), one.clone()]);
            let taken = ctx.take_hints();
            assert!(!taken.rescan);
            assert_eq!(taken.paths.len(), 1);
            assert!(!ctx.has_hints());
            let many: Vec<_> = (0..5_000)
                .map(|i| RelativePath::try_new(&format!("f{i}")).expect("path"))
                .collect();
            ctx.push_hints(false, many);
            let taken = ctx.take_hints();
            assert!(
                taken.rescan,
                "an overflowing buffer must fall back to a rescan"
            );
            assert!(taken.paths.is_empty());
        })
        .await,
        "linked worktree exclude goes to the common directory" => Box::pin(async move {
            let dirs = TempDir::new().expect("temp dir");
            let repo = dirs.path().join("repo");
            let git = |args: &[&str], cwd: &std::path::Path| {
                let status = std::process::Command::new("git")
                    .args(["-c", "user.email=t@t", "-c", "user.name=t"])
                    .args(args)
                    .current_dir(cwd)
                    .status()
                    .expect("git");
                assert!(status.success(), "git {args:?}");
            };
            std::fs::create_dir_all(&repo).expect("repo");
            git(&["init", "-q"], &repo);
            git(&["commit", "-q", "--allow-empty", "-m", "x"], &repo);
            let linked = dirs.path().join("linked");
            git(
                &["worktree", "add", "-q", linked.to_str().expect("utf8")],
                &repo,
            );
            marker::write_exclude_line(&linked, crate::git::probe().await);
            let exclude =
                std::fs::read_to_string(repo.join(".git/info/exclude")).expect("common exclude");
            assert!(
                exclude.lines().any(|line| line.trim() == "/.synche/"),
                "the linked worktree root pattern must land in the common exclude: {exclude:?}"
            );
        })
        .await,
        "unmounted root drops a remote batch" => Box::pin(async move {
            let mut env = new_env("t7", true, vec![]).await;
            let _ = env
                .seed_file(
                    "keep.txt",
                    b"KEEP",
                    env.peer_version(1),
                    env.peer,
                    1_000,
                    false,
                )
                .await;
            tokio::fs::remove_dir_all(env.abs(".synche"))
                .await
                .expect("unmount");
            let tomb = env.file(
                "keep.txt",
                Kind::File,
                fld(0, None, true),
                env.peer_version(2),
                env.peer,
            );
            let fresh = env.file(
                "fresh.txt",
                Kind::File,
                fld(1, Some(hash(b"F")), false),
                env.peer_version(1),
                env.peer,
            );
            env.apply_batch(vec![tomb, fresh]).await;
            assert_eq!(env.disk_bytes("keep.txt"), b"KEEP".to_vec());
            assert!(!env.stored_file("keep.txt").await.expect("row").deleted);
            assert!(env.stored_file("fresh.txt").await.is_none());
            assert!(env.need_state("fresh.txt").is_none());
            assert!(
                env.store
                    .progress_for(FOLDER, &env.peer)
                    .await
                    .expect("progress")
                    .is_none()
            );
            assert!(matches!(env.actor.state, super::FolderStateKind::Paused(_)));
        })
        .await,
        "unmounted root drops a finished pull" => Box::pin(async move {
            let mut env = new_env("t7", true, vec![]).await;
            let _ = env
                .seed_file("doc.txt", b"A", env.peer_version(1), env.peer, 1_000, false)
                .await;
            let remote = env.file(
                "doc.txt",
                Kind::File,
                fld(1, Some(hash(b"B")), false),
                env.peer_version(2),
                env.peer,
            );
            env.apply_batch(vec![remote]).await;
            let staged = env.root.parent().expect("parent").join("unmount.part");
            std::fs::write(&staged, b"B").expect("stage");
            tokio::fs::remove_dir_all(env.abs(".synche"))
                .await
                .expect("unmount");
            env.actor
                .handle_pull_done(RelativePath::try_new("doc.txt").expect("path"), staged, None)
                .await;
            assert_eq!(env.disk_bytes("doc.txt"), b"A".to_vec());
            assert_eq!(
                env.stored_file("doc.txt").await.expect("row").hash,
                Some(hash(b"A"))
            );
            assert!(matches!(env.actor.state, super::FolderStateKind::Paused(_)));
        })
        .await,
        "chunked scan stops when the marker vanishes between chunks" => Box::pin(async move {
            let mut env = new_env("t7", true, vec![]).await;
            env.settle().await;
            for name in ["a.txt", "b.txt", "c.txt"] {
                let _ = env
                    .seed_file(name, b"X", env.peer_version(1), env.peer, 1_000, false)
                    .await;
            }
            for name in ["a.txt", "b.txt", "c.txt"] {
                std::fs::remove_file(env.abs(name)).expect("offline delete");
            }
            env.actor.options.chunk_rows = 1;
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let marker_dir = env.abs(".synche");
            env.actor.hook = Some(Arc::new(move |point| {
                if point == "scan_chunk"
                    && calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1
                {
                    std::fs::remove_dir_all(&marker_dir).expect("unmount mid-scan");
                }
            }));
            env.actor.run_scan(None).await;
            let mut tombstoned = 0;
            for name in ["a.txt", "b.txt", "c.txt"] {
                if env.stored_file(name).await.expect("row").deleted {
                    tombstoned += 1;
                }
            }
            assert_eq!(
                tombstoned, 1,
                "only the chunk committed before the marker vanished may tombstone"
            );
            assert!(matches!(env.actor.state, super::FolderStateKind::Paused(_)));
        })
        .await,
        "a dev change keeps the old root dev until the restore walk completes" => Box::pin(async move {
            let mut env = new_env("t7", true, vec![]).await;
            let _ = env
                .seed_file(
                    "gone.txt",
                    b"GONE",
                    env.peer_version(1),
                    env.peer,
                    1_000,
                    false,
                )
                .await;
            std::fs::remove_file(env.abs("gone.txt")).expect("missing from backup");
            std::fs::write(env.abs("new1.txt"), b"N1").expect("new1");
            std::fs::write(env.abs("new2.txt"), b"N2").expect("new2");
            env.set_flags(false, Some(999_999), Some(1), None).await;
            env.actor.options.chunk_rows = 1;
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let marker_dir = env.abs(".synche");
            env.actor.hook = Some(Arc::new(move |point| {
                if point == "scan_chunk"
                    && calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1
                {
                    std::fs::remove_dir_all(&marker_dir).expect("unmount mid-scan");
                }
            }));
            env.actor.run_scan(None).await;
            assert!(matches!(env.actor.state, super::FolderStateKind::Paused(_)));
            assert!(
                env.stored_file("new1.txt").await.is_some(),
                "the walk stops between chunks"
            );
            let row = env.row().await;
            assert!(row.restore_pending, "the interrupted restore stays pending");
            assert_eq!(
                row.root_dev, 999_999,
                "root_dev is written only with the final restore chunk"
            );
        })
        .await,
        "a failed marker write leaves the store generation" => Box::pin(async move {
            let mut env = new_env("t7", true, vec![]).await;
            env.settle().await;
            let blocker = env.abs(".synche/folder.toml.tmp");
            let before = env.row().await.generation;
            env.actor.last_generation_bump_ms = 0;
            std::fs::create_dir(&blocker).expect("block the marker write");
            env.actor.run_scan(None).await;
            std::fs::remove_dir(&blocker).expect("unblock");
            assert_eq!(
                env.row().await.generation,
                before,
                "the scan guard writes the marker before the store"
            );
            env.actor.last_generation_bump_ms = 0;
            env.actor.restore_mode = true;
            let remote = env.file(
                "fresh",
                Kind::Dir,
                fld(0, None, false),
                env.peer_version(1),
                env.peer,
            );
            std::fs::create_dir(&blocker).expect("block the marker write");
            env.apply_batch(vec![remote]).await;
            std::fs::remove_dir(&blocker).expect("unblock");
            assert!(
                env.stored_file("fresh").await.is_some(),
                "the batch commits"
            );
            assert_eq!(
                env.row().await.generation,
                before,
                "the post-commit bump writes the marker before the store"
            );
        })
        .await,
        "restore chunks never tombstone absent rows" => Box::pin(async move {
            let mut env = new_env("t7", true, vec![]).await;
            for name in ["gone1.txt", "gone2.txt"] {
                let _ = env
                    .seed_file(name, b"GONE", env.peer_version(1), env.peer, 1_000, false)
                    .await;
                std::fs::remove_file(env.abs(name)).expect("missing from backup");
            }
            std::fs::write(env.abs("new1.txt"), b"N1").expect("new1");
            std::fs::write(env.abs("new2.txt"), b"N2").expect("new2");
            env.set_flags(true, Some(999_999), Some(1), None).await;
            env.actor.restore_mode = true;
            env.actor.options.chunk_rows = 1;
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let marker_dir = env.abs(".synche");
            env.actor.hook = Some(Arc::new(move |point| {
                if point == "scan_chunk"
                    && calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1
                {
                    std::fs::remove_dir_all(&marker_dir).expect("unmount mid-scan");
                }
            }));
            env.actor.run_scan(None).await;
            assert!(
                matches!(env.actor.state, super::FolderStateKind::Paused(_)),
                "the vanished marker must stop the destructive final chunk"
            );
            assert!(
                env.stored_file("new1.txt").await.is_some(),
                "the chunk committed before the guard fired stays"
            );
            assert!(
                env.stored_file("new2.txt").await.is_none(),
                "the final chunk must not commit after the marker vanished"
            );
            for name in ["gone1.txt", "gone2.txt"] {
                let row = env
                    .stored_file(name)
                    .await
                    .unwrap_or_else(|| panic!("{name} must stay until restore completes"));
                assert!(
                    !row.deleted,
                    "{name} must never be tombstoned in restore mode"
                );
            }
            assert!(
                env.row().await.restore_pending,
                "the interrupted restore stays pending"
            );
        })
        .await,
        "persisted user pause survives a restart" => Box::pin(async move {
            let mut env = new_env("t7", true, vec![]).await;
            env.actor.handle_command(super::ApiCommand::Pause).await;
            env.actor.state = super::FolderStateKind::Active;
            std::fs::write(env.abs("fresh.txt"), b"FRESH").expect("fresh");
            env.actor.initialize().await.expect("initialize");
            assert!(
                matches!(&env.actor.state, super::FolderStateKind::Paused(reason) if reason == "paused by user")
            );
            assert!(
                env.stored_file("fresh.txt").await.is_none(),
                "a user-paused folder must not scan at start"
            );
        })
        .await,
        "readopt resumes the folder" => Box::pin(async move {
            Box::pin(async move {
                let mut env = new_env("t7", true, vec![]).await;
                env.actor.handle_command(super::ApiCommand::Pause).await;
                env.actor.state = super::FolderStateKind::Active;
                env.actor.services_started = false;
                env.actor.initialize().await.expect("initialize");
                assert!(matches!(env.actor.state, super::FolderStateKind::Paused(_)));
                let tmp = env.actor.ctx.tmp_dir();
                std::fs::create_dir_all(&tmp).expect("tmp");
                let stale = commit::part_path(
                    &tmp,
                    &RelativePath::try_new("stale.txt").expect("path"),
                    &hash(b"STALE"),
                );
                std::fs::write(&stale, b"STALE").expect("stale part");
                env.actor.handle_command(super::ApiCommand::Readopt).await;
                assert!(matches!(env.actor.state, super::FolderStateKind::Active));
                assert!(
                    std::fs::symlink_metadata(&stale).is_err(),
                    "readopt must sweep tmp when the startup skipped the services"
                );
            })
            .await
        })
        .await,
        "watch limit error is noted" => Box::pin(async move {
            let env = new_env("t7", true, vec![]).await;
            let other = notify::Error::generic("boom");
            assert!(!super::watch::note_watch_limit(&env.actor.ctx, &other));
            assert!(!env.actor.ctx.take_watch_limit());
            let limit = notify::Error::new(notify::ErrorKind::MaxFilesWatch);
            assert!(super::watch::note_watch_limit(&env.actor.ctx, &limit));
            assert!(env.actor.ctx.take_watch_limit());
        })
        .await,
        "store guard failure drops a batch without pausing" => Box::pin(async move {
            let mut env = new_env("t7", true, vec![]).await;
            let remote = env.file(
                "doc.txt",
                Kind::File,
                fld(1, Some(hash(b"B")), false),
                env.peer_version(1),
                env.peer,
            );
            let epoch = env.actor.ctx.status().epoch;
            let index_id = env.row().await.index_id;
            let batch = IndexBatch {
                folder_id: FOLDER,
                index_id,
                files: vec![remote],
                last_seq: 0,
                epoch,
            };
            env.actor.store.close().await;
            env.actor.apply_batch(env.peer, batch).await;
            env.actor
                .run_scan(Some(vec![RelativePath::try_new("doc.txt").expect("path")]))
                .await;
            assert!(
                matches!(env.actor.state, super::FolderStateKind::Active),
                "a transient guard failure must not pause the folder or the scan"
            );
        })
        .await,
        "hinted scan keeps restore pending" => Box::pin(async move {
            Box::pin(async move {
                let mut env = new_env("t7", true, vec![]).await;
                let gone = env
                    .seed_file(
                        "gone1.txt",
                        b"GONE",
                        env.peer_version(1),
                        env.peer,
                        1_000,
                        false,
                    )
                    .await;
                std::fs::remove_file(env.abs("gone1.txt")).expect("delete from disk");
                std::fs::write(env.abs("new1.txt"), b"NEW").expect("new file");
                env.actor.restore_mode = true;
                env.actor.last_generation_bump_ms = 0;
                env.set_flags(true, None, None, None).await;
                env.actor
                    .run_scan(Some(vec![RelativePath::try_new("new1.txt").expect("path")]))
                    .await;
                assert!(
                    env.row().await.restore_pending,
                    "a generation bump during a restore must keep restore pending"
                );
                env.actor.state = super::FolderStateKind::Active;
                env.actor.initialize().await.expect("initialize");
                if let Some(row) = env.stored_file("gone1.txt").await {
                    assert!(
                        !row.deleted,
                        "a restart mid-restore must never tombstone missing rows"
                    );
                }
                let _ = gone;
            })
            .await
        })
        .await,
        other => panic!("unknown T7 row: {other}"),
    }
}
