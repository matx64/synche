use super::command::{GitEnv, GitError, WorkTree};
use super::fetch::{self, HelperPaths, SyncError};
use super::refs;
use super::state::note_key;
use super::{Backoff, GitDeps, GitService, helper, pipe, remotes, socket};
use crate::util::sync::MutexExt;

const TEST_LOCK_RETRIES: [Duration; 3] = [
    Duration::from_millis(10),
    Duration::from_millis(20),
    Duration::from_millis(40),
];
use crate::folder::pull_worker::PullWorker;
use crate::folder::serve::{FolderFileServer, LocalFolderExchange, Offers};
use crate::folder::{FolderHandle, FolderOptions, FolderRegistry, FolderSpec, SpawnArgs};
use crate::git::GitCapability;
use crate::identity::{DeviceKey, NoWhois, TrustStore, fresh_instance, now_unix_ms};
use crate::model::{DeviceId, FolderId};
use crate::net::codec::{self, TAG_GIT_OPEN, TAG_GIT_REPLY};
use crate::net::git_port::GitPeer as _;
use crate::net::messages::{
    GitOpen, GitReply, GitService as Service, Head, ObjectFormat, RepoState, WorktreeInfo,
};
use crate::net::registry::SessionSet;
use crate::net::session::{SessionConfig, SessionDeps};
use crate::net::session_types::CloseSignal;
use crate::net::sim::pair;
use crate::net::transfer::STREAM_GIT;
use crate::store::{Store, StoreLimits};
use crate::util::paths::RelativePath;
use std::ffi::OsString;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncWriteExt, duplex, sink};

const HELPER_ENV: &str = "SYNCHE_TEST_GIT_HELPER";
const SHARED: FolderId = 0xA1;
const PRIVATE: FolderId = 0xB2;
const ORPHANS: FolderId = 0xC3;
const WAIT: Duration = Duration::from_secs(30);

struct TestClock(std::sync::atomic::AtomicI64);

impl TestClock {
    fn start() -> Arc<Self> {
        Arc::new(TestClock(std::sync::atomic::AtomicI64::new(0)))
    }

    fn advance(&self, ms: i64) {
        self.0.fetch_add(ms, std::sync::atomic::Ordering::Relaxed);
    }
}

impl crate::folder::WallClock for TestClock {
    fn now_ms(&self) -> i64 {
        crate::identity::now_unix_ms() + self.0.load(std::sync::atomic::Ordering::Relaxed)
    }
}

struct Device {
    id: DeviceId,
    root: PathBuf,
    store: Arc<Store>,
    trust: Arc<TrustStore>,
    sessions: Arc<SessionSet>,
    registry: Arc<FolderRegistry>,
    puller: Arc<PullWorker>,
    exchange: Arc<LocalFolderExchange>,
    files: Arc<FolderFileServer>,
    git: Arc<GitService>,
    clock: Arc<TestClock>,
    folders: Vec<FolderHandle>,
}

impl Device {
    async fn start(base: &Path, helper: &Path, global: &Path) -> Device {
        let data = base.join("data");
        let config = base.join("config");
        let root = base.join("folder");
        for dir in [&data, &config, &root] {
            std::fs::create_dir_all(dir).expect("device dirs");
        }
        std::fs::write(
            config.join("config.toml"),
            format!("home_path = \"{}\"\n", base.display()),
        )
        .expect("config");
        let clock = TestClock::start();
        let key = DeviceKey::load_or_create(&data).await.expect("key");
        let store = Arc::new(
            Store::open(
                &data,
                key.id(),
                Arc::new(key.clone()),
                now_unix_ms(),
                StoreLimits::default(),
            )
            .await
            .expect("store"),
        );
        let loaded = crate::config::load(&config).await.expect("config load");
        let trust = TrustStore::new(
            loaded.doc,
            config,
            key.id(),
            store.clone(),
            Arc::new(NoWhois),
        );
        let sessions = SessionSet::new(key.id());
        let registry = FolderRegistry::new();
        let puller = PullWorker::new(store.clone(), registry.clone(), sessions.clone());
        let exchange = Arc::new(LocalFolderExchange {
            registry: registry.clone(),
            store: store.clone(),
            trust: trust.clone(),
            offers: Arc::new(Offers::default()),
            clock: clock.clone(),
        });
        let files = Arc::new(FolderFileServer {
            store: store.clone(),
            registry: registry.clone(),
        });
        let git = GitService::start(GitDeps {
            device: key.id(),
            registry: registry.clone(),
            store: store.clone(),
            trust: trust.clone(),
            capability: ready(),
            bin_dir: data.join("bin"),
            socket: data.join("run/git.sock"),
            helper: helper.to_path_buf(),
            env: hermetic(base, global),
            backoff: Backoff {
                first: Duration::from_millis(50),
                cap: Duration::from_millis(200),
                blocked_cap: Duration::from_millis(200),
            },
            grace: Duration::from_millis(300),
            needs_poll: Duration::from_millis(25),
            lock_retries: TEST_LOCK_RETRIES.to_vec(),
            host: None,
        })
        .expect("git service");
        Device {
            id: key.id(),
            root,
            store,
            trust,
            sessions,
            registry,
            puller,
            exchange,
            files,
            git,
            clock: clock.clone(),
            folders: Vec::new(),
        }
    }

    fn add_folder(
        &mut self,
        folder_id: FolderId,
        root: PathBuf,
        ignore: &str,
        peer: Option<DeviceId>,
    ) {
        let handle = crate::folder::spawn(SpawnArgs {
            spec: FolderSpec {
                folder_id,
                name: format!("{folder_id:x}"),
                ignore_patterns: vec![ignore.to_string()],
            },
            root,
            store: self.store.clone(),
            device: self.id,
            trust: self.trust.clone(),
            registry: self.registry.clone(),
            options: FolderOptions {
                puller: Some(self.puller.clone()),
                git: ready(),
                worktree_hold_ms: 3_000,
                clock: self.clock.clone(),
                ..FolderOptions::default()
            },
            mailbox: 128,
        });
        if let Some(peer) = peer {
            handle.ctx.set_shared(peer, true);
        }
        self.folders.push(handle);
    }

    fn advance_clock(&self, ms: i64) {
        self.clock.advance(ms);
    }

    fn session_deps(&self) -> SessionDeps {
        SessionDeps {
            trust: self.trust.clone(),
            store: self.store.clone(),
            folders: self.exchange.clone(),
            files: self.files.clone(),
            sessions: self.sessions.clone(),
            close_signal: CloseSignal::default(),
            config: SessionConfig::new(fresh_instance().expect("instance")),
            admitted: None,
            git: Some(self.git.clone()),
        }
    }

    fn warning(&self) -> String {
        self.folders[0].ctx.warning().unwrap_or_default()
    }

    fn repo_paths(&self) -> Vec<String> {
        self.folders[0]
            .ctx
            .repos()
            .into_iter()
            .map(|repo| {
                repo.path
                    .map(|path| path.as_str().to_string())
                    .unwrap_or_default()
            })
            .collect()
    }

    async fn ask(&self, peer: DeviceId, folder_id: FolderId, repo: &str) -> GitReply {
        let request = GitOpen {
            folder_id,
            repo: repo.to_string(),
            service: Service::UploadPack,
        };
        let payload = codec::encode(TAG_GIT_OPEN, &request).expect("encode");
        loop {
            let link = self.sessions.link(&peer).expect("live session");
            let (mut tx, mut rx) = link.open_bi().await.expect("stream");
            tx.write_all(&[STREAM_GIT]).await.expect("type");
            codec::write_frame(&mut tx, TAG_GIT_OPEN, &payload)
                .await
                .expect("open");
            let (tag, reply) = tokio::time::timeout(WAIT, codec::read_frame(&mut rx))
                .await
                .expect("reply in time")
                .expect("reply");
            assert_eq!(tag, TAG_GIT_REPLY);
            match postcard::from_bytes(&reply).expect("decode") {
                GitReply::Busy => tokio::time::sleep(Duration::from_millis(50)).await,
                reply => return reply,
            }
        }
    }
}

fn hermetic(home: &Path, global: &Path) -> Vec<(OsString, OsString)> {
    [
        ("GIT_CONFIG_GLOBAL", global.as_os_str()),
        ("GIT_CONFIG_NOSYSTEM", "1".as_ref()),
        ("HOME", home.as_os_str()),
    ]
    .map(|(name, value)| (name.into(), value.to_os_string()))
    .into()
}

fn hostile_config(dir: &Path) -> (PathBuf, PathBuf) {
    let template = dir.join("template");
    let hooks = template.join("hooks");
    std::fs::create_dir_all(&hooks).expect("hooks");
    let ran = dir.join("hook-ran");
    let hook = hooks.join("reference-transaction");
    std::fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", ran.display())).expect("hook");
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).expect("executable");
    let config = dir.join("hostile.gitconfig");
    std::fs::write(
        &config,
        format!(
            "[core]\n\thooksPath = {}\n[init]\n\ttemplateDir = {}\n",
            hooks.display(),
            template.display()
        ),
    )
    .expect("config");
    (config, ran)
}

fn bad_commit(repo: &Path) -> String {
    let tree = git(repo, &["rev-parse", "HEAD^{tree}"]);
    let mut child = command(
        repo,
        &[
            "hash-object",
            "-t",
            "commit",
            "-w",
            "--literally",
            "--stdin",
        ],
    )
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .spawn()
    .expect("git runs");
    write!(
        child.stdin.take().expect("stdin"),
        "tree {tree}\nauthor t 0 +0000\ncommitter t 0 +0000\n\nbad\n"
    )
    .expect("commit body");
    let output = child.wait_with_output().expect("git finishes");
    assert!(output.status.success());
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn announced(repo: &str) -> RepoState {
    RepoState {
        folder_id: SHARED,
        repo: repo.to_string(),
        object_format: ObjectFormat::Sha1,
        head: Head::Unborn("main".to_string()),
        head_stamp: (0, DeviceId::from_bytes([0; 32])),
        worktrees: Vec::new(),
        linked: Vec::new(),
        unlinked: Vec::new(),
        marks: Vec::new(),
        refs: [0; 32],
    }
}

async fn prepare(b: &Device, repo: &str) -> Result<WorkTree, SyncError> {
    fetch::prepare(
        &b.folders[0].ctx,
        &b.registry,
        &b.store,
        &announced(repo),
        ready(),
        &b.git.env,
        &b.git.lock_retries,
    )
    .await
}

fn ready() -> GitCapability {
    GitCapability::from_version_output("git version 2.48.0")
}

fn command(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid");
    command
}

fn git(dir: &Path, args: &[&str]) -> String {
    for delay in [0, 250, 500, 1_000] {
        if delay > 0 {
            std::thread::sleep(Duration::from_millis(delay));
        }
        let output = command(dir, args).output().expect("git runs");
        if output.status.success() {
            return String::from_utf8_lossy(&output.stdout).trim().to_string();
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("index.lock"), "git {args:?}: {stderr}");
    }
    panic!("git {args:?}: index.lock stayed held");
}

fn oid(dir: &Path, name: &str) -> Option<String> {
    if !dir.join(".git").exists() {
        return None;
    }
    let output = command(dir, &["rev-parse", "--quiet", "--verify", name])
        .output()
        .expect("git runs");
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn symbolic(dir: &Path) -> Option<String> {
    let output = command(dir, &["symbolic-ref", "--quiet", "HEAD"])
        .output()
        .expect("git runs");
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn commit(repo: &Path, content: &str) -> String {
    commit_file(repo, "notes.txt", content)
}

fn commit_file(repo: &Path, name: &str, content: &str) -> String {
    std::fs::create_dir_all(repo).expect("repo dir");
    if !repo.join(".git").exists() {
        git(repo, &["init", "--quiet", "--initial-branch=main"]);
    }
    std::fs::write(repo.join(name), content).expect("file");
    git(repo, &["add", name]);
    git(repo, &["commit", "--quiet", "-m", content]);
    git(repo, &["rev-parse", "HEAD"])
}

fn commit_tree(repo: &Path, parent: &str, message: &str) -> String {
    let tree = git(repo, &["rev-parse", &format!("{parent}^{{tree}}")]);
    git(repo, &["commit-tree", &tree, "-p", parent, "-m", message])
}

fn heads(repo: &Path) -> String {
    git(
        repo,
        &[
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/heads",
        ],
    )
}

fn detached(repo: &Path) -> bool {
    !std::fs::read_to_string(repo.join(".git/HEAD"))
        .expect("HEAD")
        .starts_with("ref:")
}

fn clean(repo: &Path) -> bool {
    git(repo, &["status", "--porcelain", "--untracked-files=no"]).is_empty()
}

fn divergences(b: &Device) -> Vec<(String, String, u32, u32)> {
    let mut rows = Vec::new();
    for per_device in b.folders[0].ctx.git_divergences().values() {
        for (device, entries) in per_device {
            let device = crate::util::paths::device_id_text(*device);
            rows.extend(
                entries
                    .iter()
                    .map(|row| (row.branch.clone(), device.clone(), row.ahead, row.behind)),
            );
        }
    }
    rows
}

async fn quiet(x: &Device, y: &Device, repo: &str) -> bool {
    for (me, other) in [(x, y), (y, x)] {
        let key = (me.folders[0].ctx.spec.folder_id, repo.to_string());
        let tree = me.git.work_tree(me.root.join(repo));
        let Ok(raws) = super::state::worktree_list(&tree).await else {
            return false;
        };
        let Ok((mut now, _, _)) =
            super::state::read_state(&me.git, &tree, &me.folders[0].ctx, &key.1, raws).await
        else {
            return false;
        };
        let Ok(Some((counter, device, _, _))) = me.store.git_stamp(key.0, &key.1).await else {
            return false;
        };
        let Ok(device) = <[u8; 32]>::try_from(device.as_slice()) else {
            return false;
        };
        now.head_stamp = (counter.max(0) as u64, DeviceId::from_bytes(device));
        let announced = me
            .git
            .repos
            .locked()
            .get(&key)
            .and_then(|local| local.state.clone());
        now.marks = announced
            .as_ref()
            .map(|state| state.marks.clone())
            .unwrap_or_default();
        if announced.as_ref() != Some(&now) {
            return false;
        }
        let peers = other.git.peers.locked();
        let Some(heard) = peers.get(&me.id).and_then(|peer| peer.heard.get(&key)) else {
            return false;
        };
        if heard.state != now || !heard.done || heard.running {
            return false;
        }
    }
    true
}

async fn heard_catches(x: &Device, y: &Device, repo: &str) -> bool {
    let key = (x.folders[0].ctx.spec.folder_id, repo.to_string());
    let tree = y.git.work_tree(y.root.join(repo));
    let Ok(raws) = super::state::worktree_list(&tree).await else {
        return false;
    };
    let Ok((mut now, _, _)) =
        super::state::read_state(&x.git, &tree, &x.folders[0].ctx, &key.1, raws).await
    else {
        return false;
    };
    let Ok(Some((counter, device, _, _))) = y.store.git_stamp(key.0, &key.1).await else {
        return false;
    };
    let Ok(device) = <[u8; 32]>::try_from(device.as_slice()) else {
        return false;
    };
    now.head_stamp = (counter.max(0) as u64, DeviceId::from_bytes(device));
    let peers = x.git.peers.locked();
    peers
        .get(&y.id)
        .and_then(|peer| peer.heard.get(&key))
        .is_some_and(|heard| {
            now.marks.clone_from(&heard.state.marks);
            heard.state == now && heard.done && !heard.running
        })
}

async fn until_quiet(x: &Device, y: &Device, repo: &str) {
    let deadline = tokio::time::Instant::now() + WAIT;
    let mut streak = 0;
    while streak < 3 {
        assert!(tokio::time::Instant::now() < deadline, "timed out: quiet");
        streak = if quiet(x, y, repo).await {
            streak + 1
        } else {
            0
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + WAIT;
    while !done() {
        assert!(tokio::time::Instant::now() < deadline, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn act_as_helper(url: &str) -> ! {
    let socket = std::env::var_os(helper::SOCKET_ENV).expect("socket");
    let input = std::fs::File::open("/dev/fd/3").expect("helper input");
    let output = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/fd/4")
        .expect("helper output");
    let code = match helper::run(url, &socket, input, output) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("synche: {error}");
            128
        }
    };
    std::process::exit(code)
}

fn helper_script(dir: &Path) -> PathBuf {
    let path = dir.join("helper.sh");
    let binary = std::env::current_exe().expect("test binary");
    std::fs::write(
        &path,
        format!(
            "#!/bin/sh\n{HELPER_ENV}=\"$2\" exec '{}' --exact git::service::tests::t12_git_transport --nocapture --quiet 3<&0 4>&1 1>&2 </dev/null\n",
            binary.display()
        ),
    )
    .expect("helper script");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("executable");
    path
}

async fn held_index_lock(dir: &Path) {
    let repo = dir.join("locked");
    std::fs::create_dir_all(repo.join(".git")).expect("git dir");
    let lock = repo.join(".git/index.lock");
    std::fs::write(&lock, "").expect("lock");
    let started = tokio::time::Instant::now();
    let outcome = WorkTree::with_retries(
        repo,
        GitEnv::from([]),
        std::sync::Arc::from(TEST_LOCK_RETRIES.as_slice()),
    )
    .write_unbounded(|| tokio::process::Command::new("false"))
    .await;
    assert!(
        matches!(outcome, Err(GitError::Locked { ran: false })),
        "held index.lock"
    );
    assert_eq!(
        started.elapsed(),
        Duration::from_millis(70),
        "retry schedule"
    );
    assert!(lock.exists(), "the lock is never removed");
}

async fn slow_fetch(dir: &Path) {
    let repo = dir.join("slow");
    std::fs::create_dir_all(&repo).expect("repo");
    git(&repo, &["init", "--quiet"]);
    let bin_dir = dir.join("slow-bin");
    std::fs::create_dir_all(&bin_dir).expect("bin");
    let script = bin_dir.join(helper::HELPER_NAME);
    std::fs::write(&script, "#!/bin/sh\nsleep 0.3\nexit 1\n").expect("script");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("executable");
    let tree = WorkTree::with_retries(
        repo,
        hermetic(dir, Path::new("/dev/null")).into(),
        std::sync::Arc::from(super::LOCK_RETRY_DELAYS.as_slice()),
    );
    let helper = HelperPaths {
        bin_dir,
        address: dir.join("unused.sock").into(),
    };
    let outcome = fetch::pull(
        &tree,
        "synche://peer/a1/",
        "+refs/heads/*:refs/remotes/peer/*",
        &helper,
    )
    .await;
    assert!(
        matches!(outcome, Err(SyncError::Git(GitError::Failed(_)))),
        "a fetch has no wall-clock limit: {outcome:?}"
    );
}

async fn stalls() {
    let rows = [
        ("silence", 0, Some(std::io::ErrorKind::TimedOut), 60),
        ("progress every 59 s", 5, None, 295),
    ];
    for (row, bytes, want, seconds) in rows {
        let (_request, request_from) = duplex(64);
        let (mut response, response_from) = duplex(64);
        let started = tokio::time::Instant::now();
        let feed = async {
            for _ in 0..bytes {
                tokio::time::sleep(Duration::from_secs(59)).await;
                response.write_all(b"x").await.expect("progress");
            }
            if bytes == 0 {
                std::future::pending::<()>().await;
            }
            drop(response);
        };
        let proxied = tokio::time::timeout(
            Duration::from_secs(3600),
            pipe::proxy(request_from, sink(), response_from, sink()),
        );
        tokio::pin!(proxied);
        let outcome = tokio::select! {
            outcome = &mut proxied => outcome,
            () = feed => proxied.await,
        };
        let outcome = outcome.expect(row);
        assert_eq!(outcome.err().map(|error| error.kind()), want, "{row}");
        assert_eq!(started.elapsed(), Duration::from_secs(seconds), "{row}");
    }
}

fn retry_delays() {
    let backoff = Backoff {
        first: Duration::from_secs(5),
        cap: Duration::from_secs(900),
        blocked_cap: Duration::from_secs(60),
    };
    let rows = [
        ("first failure", 1, false, 5),
        ("doubles", 3, false, 20),
        ("below the cap", 8, false, 640),
        ("capped", 9, false, 900),
        ("no overflow", u32::MAX, false, 900),
        ("nothing was packed", 4, true, 40),
        ("nothing was packed, capped", 5, true, 60),
    ];
    for (row, failures, blocked, seconds) in rows {
        assert_eq!(
            backoff.delay(failures, blocked),
            Duration::from_secs(seconds),
            "{row}"
        );
    }
}

async fn remote_names(dir: &Path) {
    let long = "x".repeat(100);
    let wide = "é".repeat(40);
    let rows = [
        (
            "spaces",
            "Bob's MacBook Pro",
            "Bob's-MacBook-Pro".to_string(),
        ),
        ("slashes", "a/b", "a-b".to_string()),
        ("dots at the ends", "..hidden..", "hidden".to_string()),
        ("lock suffix", "box.lock.", "box".to_string()),
        ("reflog syntax", "a@{1}", "a-1}".to_string()),
        ("bare at sign", "@", "device".to_string()),
        (
            "globs and controls",
            "a\tb*c?[d]^e~f:g\\h",
            "a-b-c--d]-e-f-g-h".to_string(),
        ),
        ("leading dash", "-rf", "rf".to_string()),
        ("empty", "", "device".to_string()),
        ("long", long.as_str(), "x".repeat(64)),
        ("long multibyte", wide.as_str(), "é".repeat(32)),
    ];
    for (row, device_name, want) in rows {
        let name = remotes::sanitize(device_name);
        assert_eq!(name, want, "{row}");
        git(
            dir,
            &["check-ref-format", &format!("refs/remotes/{name}/main")],
        );
    }

    let data = dir.join("names");
    std::fs::create_dir_all(&data).expect("data");
    let key = DeviceKey::generate().expect("key");
    let open = async || {
        Store::open(
            &data,
            key.id(),
            Arc::new(key.clone()),
            now_unix_ms(),
            StoreLimits::default(),
        )
        .await
        .expect("store")
    };
    let store = open().await;
    let device = |byte: u8| DeviceId::from_bytes([byte; 32]);
    let rows = [
        ("first of a name", 1, "laptop", "laptop"),
        ("collision ignores case", 2, "Laptop", "Laptop-2"),
        ("second collision", 3, "laptop", "laptop-3"),
        ("origin is reserved", 4, "origin", "origin-2"),
        ("a renamed device keeps its name", 1, "desktop", "laptop"),
    ];
    for (row, byte, device_name, want) in rows {
        let name = remotes::remote_name(&store, &device(byte), device_name)
            .await
            .expect("name");
        assert_eq!(name, want, "{row}");
    }
    store.shutdown_clean().await.expect("shutdown");
    store.close().await;
    let store = open().await;
    let name = remotes::remote_name(&store, &device(2), "other")
        .await
        .expect("name");
    assert_eq!(name, "Laptop-2", "the name survives a restart");
    store.close().await;
}

async fn refused_bootstraps(a: DeviceId, b: &Device) {
    let outside = b.root.with_file_name("outside");
    std::fs::create_dir_all(&outside).expect("outside");
    std::os::unix::fs::symlink(&outside, b.root.join("link")).expect("symlink");
    std::fs::create_dir_all(b.root.join("tree")).expect("worktree");
    std::fs::write(
        b.root.join("tree/.git"),
        "gitdir: /elsewhere/.git/worktrees/tree\n",
    )
    .expect("pointer");
    for dir in ["bare/objects", "bare/refs"] {
        std::fs::create_dir_all(b.root.join(dir)).expect("bare");
    }
    std::fs::write(b.root.join("bare/HEAD"), "ref: refs/heads/main\n").expect("bare head");
    let escape = b.root.with_file_name("escape");
    for dir in [
        escape.clone(),
        outside.join("inner"),
        b.root.join(".git/inner"),
        b.root.join(".synche/inner"),
        b.root.join("skipped"),
        b.root.join("tree/inner"),
    ] {
        std::fs::create_dir_all(dir).expect("target");
    }
    let rows = [
        ("parent traversal", "../escape", escape),
        ("absolute path", "/escape", PathBuf::from("/escape")),
        ("inside .git", ".git/inner", b.root.join(".git/inner")),
        (
            "inside .synche",
            ".synche/inner",
            b.root.join(".synche/inner"),
        ),
        ("through a symlink", "link/inner", outside.join("inner")),
        ("ignored", "skipped", b.root.join("skipped")),
        (
            "under a worktree boundary",
            "tree/inner",
            b.root.join("tree/inner"),
        ),
        ("bare repository", "bare", b.root.join("bare")),
        (
            "directory that has not arrived",
            "absent",
            b.root.join("absent"),
        ),
    ];
    for (row, repo, directory) in rows {
        let outcome = prepare(b, repo).await;
        assert!(
            matches!(outcome, Err(SyncError::Skipped(_))),
            "{row} from {a}"
        );
        assert!(!directory.join(".git").exists(), "{row} initialised");
    }
}

async fn transport(dir: &Path) {
    let script = helper_script(dir);
    let (hostile, hook_ran) = hostile_config(dir);
    let mut a = Device::start(&dir.join("a"), &script, Path::new("/dev/null")).await;
    let mut b = Device::start(&dir.join("b"), &script, &hostile).await;
    a.trust.pair(b.id, "beta").await.expect("pair");
    b.trust.pair(a.id, "alpha box").await.expect("pair");

    let first = commit(&a.root, "one");
    git(&a.root, &["tag", "v1"]);
    git(&a.root, &["branch", "side"]);
    git(
        &a.root,
        &["worktree", "add", "--quiet", "-b", "linked", "wt"],
    );
    commit(&a.root.join("hidden"), "hidden");
    let outside = a.root.with_file_name("outside");
    commit(&outside, "outside");
    let private = a.root.with_file_name("private");
    commit(&private, "private");
    std::fs::create_dir_all(a.root.join("later")).expect("later");
    std::fs::write(a.root.join("later/plain.txt"), "plain").expect("file");
    let (a_id, b_id) = (a.id, b.id);
    a.add_folder(SHARED, a.root.clone(), "hidden/", Some(b_id));
    a.add_folder(PRIVATE, private, "", None);
    b.add_folder(SHARED, b.root.clone(), "skipped/", Some(a_id));
    let link = pair();
    let _dialer = tokio::spawn(crate::net::session::run(
        Arc::new(link.dialer),
        b.id,
        true,
        a.session_deps(),
    ));
    let _acceptor = tokio::spawn(crate::net::session::run(
        Arc::new(link.acceptor),
        a.id,
        false,
        b.session_deps(),
    ));

    let repo = b.root.clone();
    let tracked = |branch: &str| oid(&repo, &format!("refs/remotes/alpha-box/{branch}"));
    eventually("the repository is created and fetched", || {
        tracked("main").as_ref() == Some(&first) && tracked("side").as_ref() == Some(&first)
    })
    .await;
    eventually("branches, HEAD and the index follow the peer", || {
        heads(&repo)
            == format!(
                "refs/heads/linked {first}\nrefs/heads/main {first}\nrefs/heads/side {first}"
            )
            && git(&repo, &["symbolic-ref", "HEAD"]) == "refs/heads/main"
            && clean(&repo)
            && std::fs::read_to_string(repo.join("notes.txt")).is_ok_and(|c| c == "one")
    })
    .await;
    assert_eq!(git(&repo, &["remote"]), "", "no remote is configured");
    assert_eq!(git(&repo, &["tag"]), "", "tags are not fetched");
    assert!(
        !repo.join(".git/hooks").exists(),
        "no template hooks are copied"
    );
    let exclude = std::fs::read_to_string(repo.join(".git/info/exclude")).expect("exclude");
    assert!(exclude.lines().any(|line| line == "/.synche/"));

    let second = commit(&a.root, "two");
    eventually(
        "a new commit arrives and the worktree is clean at it",
        || {
            tracked("main").as_ref() == Some(&second)
                && oid(&repo, "refs/heads/main").as_ref() == Some(&second)
                && clean(&repo)
        },
    )
    .await;
    assert_eq!(git(&repo, &["symbolic-ref", "HEAD"]), "refs/heads/main");
    assert_eq!(
        std::fs::read_to_string(repo.join("notes.txt")).expect("file"),
        "two"
    );
    assert_eq!(
        oid(&a.root, "refs/heads/main"),
        Some(second.clone()),
        "nothing is pushed"
    );

    git(&a.root, &["update-ref", "refs/heads/side", &second]);
    eventually("a branch that is not checked out arrives", || {
        tracked("side").as_ref() == Some(&second)
            && oid(&repo, "refs/heads/side").as_ref() == Some(&second)
            && git(&repo, &["symbolic-ref", "HEAD"]) == "refs/heads/main"
    })
    .await;
    git(&a.root, &["branch", "--quiet", "-D", "side"]);
    eventually("a branch deleted here is kept on the peer", || {
        oid(&repo, "refs/heads/side").as_ref() == Some(&second)
            && tracked("side").as_ref() == Some(&second)
    })
    .await;
    git(&b.root, &["update-ref", "refs/heads/parked", &second]);
    eventually("a fresh branch arrives on the peer", || {
        oid(&repo, "refs/heads/parked").as_ref() == Some(&second)
            && tracked("parked").as_ref() == Some(&second)
    })
    .await;
    until_quiet(&a, &b, "").await;
    git(&a.root, &["branch", "--quiet", "-D", "parked"]);
    let deadline = tokio::time::Instant::now() + WAIT;
    while !a
        .store
        .git_deleted(SHARED, "")
        .await
        .expect("deleted rows")
        .contains(&"parked".to_string())
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out: the deletion is recorded"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let guard = commit_file(&b.root, "parked.txt", "parked");
    eventually("a locally deleted branch is not resurrected", || {
        oid(&a.root, "refs/heads/main").as_ref() == Some(&guard)
            && oid(&repo, "refs/heads/parked").as_ref() == Some(&second)
            && oid(&a.root, "refs/heads/parked").is_none()
    })
    .await;
    git(&a.root, &["update-ref", "refs/heads/parked", &second]);
    let deadline = tokio::time::Instant::now() + WAIT;
    while a
        .store
        .git_deleted(SHARED, "")
        .await
        .expect("deleted rows")
        .contains(&"parked".to_string())
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out: the recreation clears the guard"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let kept = commit_file(&b.root, "parked2.txt", "parked two");
    eventually("a recreated branch survives announcements", || {
        oid(&a.root, "refs/heads/main").as_ref() == Some(&kept)
            && oid(&a.root, "refs/heads/parked").as_ref() == Some(&second)
    })
    .await;
    until_quiet(&a, &b, "").await;
    let side_base = git(&a.root, &["rev-parse", "refs/heads/main"]);
    let side_tip = commit_tree(&a.root, &side_base, "side work");
    git(&a.root, &["update-ref", "refs/heads/side", &side_tip]);
    eventually("a branch the peer moves is followed", || {
        oid(&repo, "refs/heads/side").as_ref() == Some(&side_tip)
    })
    .await;
    let local_side = commit_tree(&repo, &side_tip, "local side");
    git(&repo, &["update-ref", "refs/heads/side", &local_side]);
    until_quiet(&a, &b, "").await;
    git(&repo, &["checkout", "--quiet", "side"]);
    eventually(
        "a local commit on a checked-out branch is announced",
        || oid(&a.root, "refs/remotes/beta/side").as_ref() == Some(&local_side),
    )
    .await;
    until_quiet(&a, &b, "").await;
    git(&repo, &["checkout", "--quiet", "main"]);
    until_quiet(&a, &b, "").await;
    assert!(
        !b.warning().contains("head diverged"),
        "the checked-out branch leaves no note"
    );
    git(&b.root, &["update-ref", "refs/heads/keep", &second]);
    eventually("a branch for divergent local work arrives", || {
        oid(&a.root, "refs/remotes/beta/keep").as_ref() == Some(&second)
            && oid(&a.root, "refs/heads/keep").as_ref() == Some(&second)
    })
    .await;

    until_quiet(&a, &b, "").await;
    git(&a.root, &["checkout", "--quiet", "-b", "topic"]);
    let third = commit(&a.root, "three");
    eventually("a branch switch on the peer is followed", || {
        git(&repo, &["symbolic-ref", "HEAD"]) == "refs/heads/topic"
            && oid(&repo, "refs/heads/topic").as_ref() == Some(&third)
            && clean(&repo)
    })
    .await;
    assert_eq!(
        std::fs::read_to_string(repo.join("notes.txt")).expect("file"),
        "three"
    );
    until_quiet(&a, &b, "").await;
    git(&a.root, &["checkout", "--quiet", "main"]);
    let fourth = commit(&a.root, "four");
    eventually("the switch back is followed", || {
        assert!(
            git(&a.root, &["symbolic-ref", "HEAD"]) == "refs/heads/main",
            "a local switch was undone"
        );
        oid(&a.root, "refs/heads/main").as_ref() == Some(&fourth)
            && oid(&repo, "refs/heads/main").as_ref() == Some(&fourth)
            && oid(&repo, "refs/heads/topic").as_ref() == Some(&third)
    })
    .await;
    until_quiet(&a, &b, "").await;
    git(&a.root, &["checkout", "--quiet", "-b", "sync"]);
    eventually("the sync branch arrives on the peer", || {
        oid(&repo, "refs/heads/sync").as_ref() == Some(&fourth)
    })
    .await;
    git(&repo, &["switch", "--quiet", "sync"]);
    eventually("a genuine switch on the peer is followed", || {
        git(&a.root, &["symbolic-ref", "HEAD"]) == "refs/heads/sync"
            && oid(&a.root, "refs/heads/sync").as_ref() == Some(&fourth)
    })
    .await;
    until_quiet(&a, &b, "").await;
    assert_eq!(
        git(&a.root, &["symbolic-ref", "HEAD"]),
        "refs/heads/sync",
        "the peer switches to a branch the device is not on"
    );
    git(&repo, &["branch", "--quiet", "away", &fourth]);
    git(&repo, &["switch", "--quiet", "away"]);
    eventually("the second genuine switch is followed too", || {
        assert!(
            git(&repo, &["symbolic-ref", "HEAD"]) == "refs/heads/away",
            "a local switch was undone"
        );
        git(&a.root, &["symbolic-ref", "HEAD"]) == "refs/heads/away"
            && oid(&a.root, "refs/heads/away").as_ref() == Some(&fourth)
    })
    .await;
    until_quiet(&a, &b, "").await;

    until_quiet(&a, &b, "").await;
    git(&repo, &["switch", "--quiet", "sync"]);
    let key = (SHARED, String::new());
    let sync_stamp = |dir: &Device| {
        dir.git
            .repos
            .locked()
            .get(&key)
            .and_then(|local| local.state.as_ref())
            .filter(|state| state.head == Head::Branch("sync".to_string(), fourth.clone()))
            .map(|state| state.head_stamp)
    };
    eventually("the user switch is announced and heard", || {
        sync_stamp(&b).is_some_and(|stamp| {
            a.git
                .peers
                .locked()
                .get(&b.id)
                .and_then(|peer| peer.heard.get(&key))
                .is_some_and(|heard| heard.state.head_stamp == stamp)
        })
    })
    .await;
    until_quiet(&a, &b, "").await;
    until_quiet(&a, &b, "").await;
    git(&a.root, &["checkout", "--quiet", "-b", "race"]);
    until_quiet(&a, &b, "").await;
    eventually("a higher stamp wins the race", || {
        git(&repo, &["symbolic-ref", "HEAD"]) == "refs/heads/race"
            && git(&a.root, &["symbolic-ref", "HEAD"]) == "refs/heads/race"
            && oid(&repo, "refs/heads/race") == oid(&a.root, "refs/heads/race")
    })
    .await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(
        git(&a.root, &["symbolic-ref", "HEAD"]) == "refs/heads/race",
        "the convergence is stable"
    );
    git(&a.root, &["checkout", "--quiet", "main"]);
    git(&repo, &["switch", "--quiet", "main"]);
    until_quiet(&a, &b, "").await;
    git(
        &a.root,
        &["branch", "--quiet", "-D", "race", "sync", "away"],
    );
    git(&repo, &["branch", "--quiet", "-D", "sync"]);
    until_quiet(&a, &b, "").await;

    until_quiet(&a, &b, "").await;
    let gate = refs::holds::open(".");
    let fifth = commit(&a.root, "five");
    eventually("the follow is held", || refs::holds::is_held(".")).await;
    let local_tip = commit_file(&b.root, "local.txt", "local");
    refs::holds::release(&gate);
    eventually("a concurrent commit diverges and keeps both tips", || {
        oid(&repo, "refs/heads/main").as_ref() == Some(&local_tip)
            && tracked("main").as_ref() == Some(&fifth)
            && git(&repo, &["diff", "--cached", "--name-only"]).is_empty()
            && divergences(&b)
                == vec![(
                    "main".to_string(),
                    crate::util::paths::device_id_text(a_id),
                    1,
                    1,
                )]
    })
    .await;
    assert_eq!(
        divergences(&b),
        vec![(
            "main".to_string(),
            crate::util::paths::device_id_text(a_id),
            1,
            1
        )],
        "the divergence is recorded with ahead and behind: {:?}",
        divergences(&b)
    );
    until_quiet(&a, &b, "").await;
    let merged_tree = git(&repo, &["merge-tree", "--write-tree", &local_tip, &fifth]);
    let merged = git(
        &repo,
        &[
            "commit-tree",
            &merged_tree,
            "-p",
            &local_tip,
            "-p",
            &fifth,
            "-m",
            "merge",
        ],
    );
    git(
        &repo,
        &["update-ref", "refs/heads/main", &merged, &local_tip],
    );
    eventually("the resolution fast-forwards the peer", || {
        oid(&a.root, "refs/heads/main").as_ref() == Some(&merged)
    })
    .await;
    assert_eq!(
        git(&repo, &["merge-base", "--is-ancestor", &fifth, &merged]),
        "",
        "nothing is lost"
    );
    assert_eq!(
        git(&repo, &["merge-base", "--is-ancestor", &local_tip, &merged]),
        "",
        "nothing is lost"
    );
    eventually("the divergence clears", || divergences(&b).is_empty()).await;

    until_quiet(&a, &b, "").await;
    let sixth = commit(&a.root, "six");
    until_quiet(&a, &b, "").await;
    assert!(
        oid(&repo, "refs/heads/main").as_ref() == Some(&sixth)
            && git(&repo, &["symbolic-ref", "HEAD"]) == "refs/heads/main",
        "main reaches six on both sides"
    );
    git(&a.root, &["checkout", "--quiet", "--detach"]);
    until_quiet(&a, &b, "").await;
    assert!(
        oid(&repo, "HEAD").as_ref() == Some(&sixth)
            && detached(&repo)
            && oid(&repo, "refs/heads/main").as_ref() == Some(&sixth),
        "a detached head on the peer is followed"
    );
    until_quiet(&a, &b, "").await;
    git(&a.root, &["checkout", "--quiet", "-b", "rel"]);
    let seventh = commit(&a.root, "seven");
    until_quiet(&a, &b, "").await;
    git(&a.root, &["checkout", "--quiet", "--detach"]);
    until_quiet(&a, &b, "").await;
    assert!(
        oid(&repo, "HEAD").as_ref() == Some(&seventh)
            && detached(&repo)
            && oid(&repo, "refs/heads/rel").as_ref() == Some(&seventh)
            && !b.warning().contains("head diverged in .:"),
        "a peer commit followed by a detach is followed without a note"
    );
    until_quiet(&a, &b, "").await;
    git(&a.root, &["checkout", "--quiet", "rel"]);
    until_quiet(&a, &b, "").await;
    assert!(
        symbolic(&repo).as_deref() == Some("refs/heads/rel")
            && oid(&repo, "HEAD").as_ref() == Some(&seventh),
        "a local detached head re-attaches at the same tip"
    );
    until_quiet(&a, &b, "").await;
    git(&a.root, &["checkout", "--quiet", "main"]);
    until_quiet(&a, &b, "").await;
    assert!(
        git(&repo, &["symbolic-ref", "HEAD"]) == "refs/heads/main",
        "the head follows the peer back to main"
    );
    let settled = commit_tree(&a.root, &sixth, "settled");
    git(
        &a.root,
        &["update-ref", "refs/heads/main", &settled, &sixth],
    );
    git(&a.root, &["checkout", "--quiet", "--detach", "main~1"]);
    eventually("a detach at an ancestor of the branch is followed", || {
        oid(&repo, "HEAD").as_ref() == Some(&sixth) && detached(&repo)
    })
    .await;
    let stray = git(
        &a.root,
        &["commit-tree", "main^{tree}", "-p", "main", "-m", "stray"],
    );
    git(&repo, &["checkout", "--quiet", "main"]);
    until_quiet(&a, &b, "").await;
    git(&a.root, &["branch", "bent", &stray]);
    until_quiet(&a, &b, "").await;
    let bent_tip = git(
        &repo,
        &[
            "commit-tree",
            &format!("{sixth}^{{tree}}"),
            "-p",
            &sixth,
            "-m",
            "bent",
        ],
    );
    git(&repo, &["update-ref", "refs/heads/bent", &bent_tip, &stray]);
    until_quiet(&a, &b, "").await;
    git(&a.root, &["checkout", "--quiet", "--detach", "bent"]);
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out: the unreachable detach is processed"
        );
        let processed = b
            .git
            .peers
            .locked()
            .get(&a.id)
            .and_then(|peer| peer.heard.get(&key))
            .is_some_and(|heard| {
                heard.done && !heard.running && heard.state.head == Head::Detached(stray.clone())
            });
        if processed {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        symbolic(&repo).as_deref() == Some("refs/heads/main")
            && oid(&repo, "HEAD").as_ref() == Some(&settled),
        "a detach at a commit no branch tip reaches is refused"
    );
    git(&a.root, &["branch", "--quiet", "-D", "bent"]);
    git(&repo, &["update-ref", "refs/heads/bent", &stray, &bent_tip]);
    until_quiet(&a, &b, "").await;
    git(&a.root, &["checkout", "--quiet", "main"]);
    eventually("the head follows the peer back to main again", || {
        symbolic(&repo).as_deref() == Some("refs/heads/main")
            && oid(&repo, "HEAD").as_ref() == Some(&settled)
    })
    .await;

    until_quiet(&a, &b, "").await;
    let edit_gate = refs::holds::open(".");
    let aside = commit_file(&a.root, "aside.txt", "aside");
    std::fs::write(a.root.join("HEAD"), "not a ref").expect("HEAD file");
    std::fs::write(a.root.join("notes.txt"), "local edit").expect("edit");
    eventually("the follow parks with the uncommitted edit", || {
        refs::holds::is_held(".")
            && repo.join("HEAD").is_file()
            && std::fs::read_to_string(repo.join("notes.txt"))
                .is_ok_and(|content| content == "local edit")
    })
    .await;
    refs::holds::release(&edit_gate);
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out: the follow applied the peer commit"
        );
        let done = b
            .git
            .peers
            .locked()
            .get(&a.id)
            .and_then(|peer| peer.heard.get(&key))
            .is_some_and(|heard| {
                heard.done
                    && !heard.running
                    && heard.state.head == Head::Branch("main".to_string(), aside.clone())
            });
        if done {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    eventually(
        "the follow kept the uncommitted edit and refreshed the index",
        || {
            oid(&repo, "refs/heads/main").as_ref() == Some(&aside)
                && std::fs::read_to_string(repo.join("notes.txt"))
                    .is_ok_and(|content| content == "local edit")
                && git(
                    &repo,
                    &["status", "--porcelain", "--", "notes.txt", "aside.txt"],
                ) == "M notes.txt"
        },
    )
    .await;
    std::fs::remove_file(a.root.join("HEAD")).expect("remove HEAD file");

    let lock = repo.join(".git/index.lock");
    let held = refs::holds::open(".");
    let eighth = commit(&a.root, "eight");
    eventually("the follow is held again", || refs::holds::is_held(".")).await;
    std::fs::write(&lock, "").expect("lock");
    refs::holds::release(&held);
    eventually("the lock is surfaced by the follow", || {
        b.warning() == "waiting for git lock in ."
    })
    .await;
    assert_eq!(
        oid(&repo, "refs/heads/main"),
        Some(aside.clone()),
        "nothing moved"
    );
    assert!(lock.exists(), "the lock is never removed");
    assert_eq!(
        git(&repo, &["symbolic-ref", "HEAD"]),
        "refs/heads/main",
        "the head is still attached"
    );
    std::fs::remove_file(&lock).expect("unlock");
    eventually("the follow resumes after the lock", || {
        oid(&repo, "refs/heads/main").as_ref() == Some(&eighth) && b.warning().is_empty()
    })
    .await;
    let ninth = commit(&a.root, "nine");
    eventually("the follow keeps going after the lock", || {
        tracked("main").as_ref() == Some(&ninth)
    })
    .await;

    git(&repo, &["remote", "add", "alpha-box", "/nowhere"]);
    git(
        &repo,
        &["update-ref", "refs/remotes/alpha-box/other", &first],
    );
    let tenth = commit(&a.root, "ten");
    eventually("a configured remote is left alone", || {
        b.warning().contains("already configured")
    })
    .await;
    assert_eq!(tracked("other"), Some(first.clone()));
    assert_eq!(tracked("main"), Some(ninth));
    git(&repo, &["remote", "remove", "alpha-box"]);
    eventually("the fetch resumes", || {
        tracked("main").as_ref() == Some(&tenth)
            && oid(&repo, "refs/heads/main").as_ref() == Some(&tenth)
    })
    .await;

    eventually("the plain directory arrives", || {
        b.root.join("later/plain.txt").exists()
    })
    .await;
    let later = commit(&a.root.join("later"), "later");
    eventually("a .git created in a synced directory is noticed", || {
        oid(&b.root.join("later"), "refs/remotes/alpha-box/main").as_ref() == Some(&later)
    })
    .await;
    let nested = b.root.join("later");
    eventually("the nested repository bootstraps and follows", || {
        git(&nested, &["symbolic-ref", "HEAD"]) == "refs/heads/main"
            && oid(&nested, "refs/heads/main").as_ref() == Some(&later)
            && clean(&nested)
    })
    .await;

    let two = a.root.join("repo2");
    commit_file(&two, "one.txt", "one");
    let two_head = git(&two, &["rev-parse", "HEAD"]);
    let twin = b.root.join("repo2");
    std::fs::create_dir_all(&twin).expect("repo2 dir");
    git(&twin, &["init", "--quiet", "--initial-branch=seed"]);
    git(
        &twin,
        &[
            "fetch",
            "--quiet",
            two.to_str().expect("utf-8"),
            "refs/heads/*:refs/heads/*",
        ],
    );
    git(&twin, &["checkout", "--quiet", "main"]);
    git(&twin, &["switch", "--quiet", "-c", "mine"]);
    let winner = |dir: &std::path::Path| git(dir, &["symbolic-ref", "HEAD"]);
    eventually(
        "two clones seeded on different branches converge on one",
        || {
            !winner(&two).is_empty()
                && winner(&two) == winner(&twin)
                && oid(&two, "refs/heads/mine").as_ref() == Some(&two_head)
                && oid(&twin, "refs/heads/main").as_ref() == Some(&two_head)
                && clean(&two)
                && clean(&twin)
        },
    )
    .await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(winner(&two), winner(&twin), "the convergence is stable");
    git(&two, &["switch", "--quiet", "main"]);
    git(&twin, &["switch", "--quiet", "main"]);
    eventually("both clones settle on main", || {
        git(&two, &["symbolic-ref", "HEAD"]) == "refs/heads/main"
            && git(&twin, &["symbolic-ref", "HEAD"]) == "refs/heads/main"
            && oid(&two, "HEAD").as_ref() == Some(&two_head)
            && oid(&twin, "HEAD").as_ref() == Some(&two_head)
            && clean(&two)
            && clean(&twin)
    })
    .await;
    until_quiet(&a, &b, "").await;
    let agreed = commit_file(&two, "two.txt", "two");
    eventually("the commit reaches the twin", || {
        oid(&two, "refs/heads/main").as_ref() == Some(&agreed)
            && oid(&twin, "refs/heads/main").as_ref() == Some(&agreed)
    })
    .await;
    until_quiet(&a, &b, "").await;
    until_quiet(&a, &b, "repo2").await;
    git(&two, &["switch", "--quiet", "-c", "hop"]);
    eventually("the intermediate branch is followed", || {
        git(&twin, &["symbolic-ref", "HEAD"]) == "refs/heads/hop"
    })
    .await;
    until_quiet(&a, &b, "").await;
    git(&two, &["switch", "--quiet", "mine"]);
    eventually("a switch on the peer is followed once", || {
        git(&twin, &["symbolic-ref", "HEAD"]) == "refs/heads/mine"
            && oid(&twin, "refs/heads/main").as_ref() == Some(&agreed)
    })
    .await;
    until_quiet(&a, &b, "").await;
    let solo = commit_file(&two, "three.txt", "three");
    eventually("the twin takes the commit on the branch", || {
        oid(&twin, "refs/heads/mine").as_ref() == Some(&solo)
    })
    .await;
    until_quiet(&a, &b, "").await;
    git(&two, &["switch", "--quiet", "-c", "solo"]);
    eventually("the next switch is followed as well", || {
        git(&twin, &["symbolic-ref", "HEAD"]) == "refs/heads/solo"
            && oid(&twin, "HEAD").as_ref() == Some(&solo)
            && clean(&twin)
    })
    .await;
    let settled = git(&twin, &["rev-parse", "HEAD"]);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(
        git(&twin, &["rev-parse", "HEAD"]),
        settled,
        "the head is stable"
    );
    assert!(
        !b.warning().contains("head diverged in repo2"),
        "no divergence note remains"
    );

    git(&twin, &["checkout", "--quiet", "--orphan", "orphan"]);
    eventually("an orphan checkout is kept", || {
        git(&twin, &["symbolic-ref", "HEAD"]) == "refs/heads/orphan" && oid(&twin, "HEAD").is_none()
    })
    .await;
    let during_orphan = commit_file(&two, "orphan.txt", "orphan");
    let key2 = (b.folders[0].ctx.spec.folder_id, "repo2".to_string());
    until_quiet(&a, &b, "").await;
    eventually("the twin processes the announcement", || {
        b.git
            .peers
            .locked()
            .get(&a.id)
            .and_then(|peer| peer.heard.get(&key2))
            .is_some_and(|heard| {
                heard.done
                    && !heard.running
                    && heard.state.head == Head::Branch("solo".to_string(), during_orphan.clone())
            })
    })
    .await;
    assert_eq!(
        git(&twin, &["symbolic-ref", "HEAD"]),
        "refs/heads/orphan",
        "the orphan checkout survives peer announcements"
    );
    git(&twin, &["checkout", "--quiet", "main"]);
    eventually("the twin returns to main", || {
        git(&twin, &["symbolic-ref", "HEAD"]) == "refs/heads/main"
            && oid(&twin, "refs/heads/solo").as_ref() == Some(&during_orphan)
    })
    .await;

    {
        let deadline = tokio::time::Instant::now() + WAIT;
        let mut streak = 0;
        loop {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out: repo2 announcements settle"
            );
            streak = if quiet(&a, &b, "repo2").await && quiet(&b, &a, "repo2").await {
                streak + 1
            } else {
                0
            };
            if streak >= 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        git(&twin, &["switch", "--quiet", "-c", "zz"]);
        git(&twin, &["switch", "--quiet", "main"]);
        let before = a
            .git
            .peers
            .locked()
            .get(&b.id)
            .and_then(|peer| peer.heard.get(&key2))
            .map(|heard| heard.state.head_stamp);
        git(&two, &["checkout", "--quiet", "--force", "mine"]);
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out: the twin hears the peer's branch"
            );
            if heard_catches(&b, &a, "repo2").await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let gate = refs::holds::open("announce:repo2");
        git(&twin, &["branch", "park", "main"]);
        eventually("the announce read parks", || {
            refs::holds::is_held("announce:repo2")
        })
        .await;
        git(&twin, &["checkout", "--quiet", "--force", "mine"]);
        refs::holds::release(&gate);
        eventually("the parked snapshot's frame is applied", || {
            a.git
                .peers
                .locked()
                .get(&b.id)
                .and_then(|peer| peer.heard.get(&key2))
                .is_some_and(|heard| {
                    Some(heard.state.head_stamp) != before && heard.done && !heard.running
                })
        })
        .await;
        eventually("the peer follows the real branch again", || {
            git(&two, &["symbolic-ref", "HEAD"]) == "refs/heads/mine"
        })
        .await;
        git(&two, &["checkout", "--quiet", "--force", "main"]);
        git(&twin, &["checkout", "--quiet", "--force", "main"]);
    }

    {
        let lock = b.git.repo_lock(&(SHARED, String::new()));
        let _guard = lock.lock().await;
        git(
            &a.root,
            &["update-ref", "refs/heads/bad", &bad_commit(&a.root)],
        );
        let tree = b.git.work_tree(repo.clone());
        let url = socket::url(&a.id, SHARED, "");
        let heads = "+refs/heads/*:refs/remotes/alpha-box/*";
        let outcome = fetch::pull(&tree, &url, heads, &b.git.helper).await;
        assert!(
            matches!(outcome, Err(SyncError::Git(GitError::Failed(_)))),
            "a malformed object is refused: {outcome:?}"
        );
        assert_eq!(tracked("bad"), None);
        git(&a.root, &["update-ref", "-d", "refs/heads/bad"]);

        let head_tree = git(&a.root, &["rev-parse", "HEAD^{tree}"]);
        let parent = git(&a.root, &["rev-parse", "HEAD"]);
        let rows = [
            ("stash", Some("refs/stash"), false),
            (
                "remote-tracking ref",
                Some("refs/remotes/other/main"),
                false,
            ),
            ("notes", Some("refs/notes/review"), false),
            ("tag", Some("refs/tags/v2"), false),
            ("custom namespace", Some("refs/custom/x"), false),
            ("unreferenced commit", None, false),
            ("advertised branch", Some("refs/heads/ctl"), true),
        ];
        for (row, name, served) in rows {
            let oid = git(
                &a.root,
                &["commit-tree", &head_tree, "-p", &parent, "-m", row],
            );
            if let Some(name) = name {
                git(&a.root, &["update-ref", name, &oid]);
            }
            let outcome = fetch::pull(&tree, &url, &oid, &b.git.helper).await;
            let present = command(&repo, &["cat-file", "-e", &oid])
                .status()
                .expect("git runs")
                .success();
            assert_eq!((outcome.is_ok(), present), (served, served), "{row}");
            if let Some(name) = name {
                git(&a.root, &["update-ref", "-d", name]);
            }
        }
    }

    let copy = b.root.join("later");
    std::fs::remove_dir_all(copy.join(".git")).expect("remove .git");
    let note = "git repository removed here, not recreated: later";
    eventually("a repository removed here is noted", || b.warning() == note).await;
    let newer = commit(&a.root.join("later"), "newer");
    let outcome = prepare(&b, "later").await;
    assert!(
        matches!(outcome, Err(SyncError::Skipped(_))),
        "a removed repository is not recreated"
    );
    assert!(!copy.join(".git").exists());
    assert_eq!(b.warning(), note);
    git(&copy, &["init", "--quiet", "--initial-branch=main"]);
    eventually("a repository the user recreates is fetched again", || {
        oid(&copy, "refs/remotes/alpha-box/main").as_ref() == Some(&newer)
            && git(&copy, &["symbolic-ref", "HEAD"]) == "refs/heads/main"
            && oid(&copy, "refs/heads/main").as_ref() == Some(&newer)
            && clean(&copy)
            && b.warning().is_empty()
    })
    .await;
    assert!(!hook_ran.exists(), "no configured hook runs");

    let absolute = outside.to_str().expect("utf-8").to_string();
    let rows = [
        ("scanned repository", SHARED, "", GitReply::Accepted),
        ("nested repository", SHARED, "later", GitReply::Accepted),
        ("unshared folder", PRIVATE, "", GitReply::Unshared),
        ("unknown path", SHARED, "nothing", GitReply::NotARepo),
        (
            "repository the scan never recorded",
            SHARED,
            "hidden",
            GitReply::NotARepo,
        ),
        ("parent traversal", SHARED, "../outside", GitReply::NotARepo),
        (
            "absolute path",
            SHARED,
            absolute.as_str(),
            GitReply::NotARepo,
        ),
        ("git directory", SHARED, ".git", GitReply::NotARepo),
        ("linked worktree", SHARED, "wt", GitReply::NotARepo),
    ];
    for (row, folder_id, path, want) in rows {
        assert_eq!(b.ask(a.id, folder_id, path).await, want, "{row}");
    }
    std::fs::remove_dir_all(a.root.join("later/.git")).expect("remove .git");
    eventually("a removed .git is noticed", || {
        !a.repo_paths().contains(&"later".to_string())
    })
    .await;
    assert_eq!(b.ask(a.id, SHARED, "later").await, GitReply::NotARepo);

    refused_bootstraps(a.id, &b).await;

    let worktrees_of = |dir: &std::path::Path| {
        git(dir, &["worktree", "list", "--porcelain"])
            .lines()
            .filter_map(|line| line.strip_prefix("worktree "))
            .map(str::to_string)
            .collect::<Vec<String>>()
    };
    let bwt = b.root.join("wt");
    eventually("an announced worktree exists on the peer", || {
        std::fs::symlink_metadata(bwt.join(".git")).is_ok()
            && symbolic(&bwt).as_deref() == Some("refs/heads/linked")
            && oid(&bwt, "HEAD").as_ref() == Some(&first)
            && std::fs::read_to_string(bwt.join("notes.txt")).is_ok_and(|content| content == "one")
    })
    .await;
    let wt_commit = commit_file(&a.root.join("wt"), "notes.txt", "worktree edit");
    eventually(
        "a worktree commit moves the peer's worktree branch and index",
        || {
            oid(&bwt, "HEAD").as_ref() == Some(&wt_commit)
                && oid(&repo, "refs/heads/linked").as_ref() == Some(&wt_commit)
                && clean(&bwt)
        },
    )
    .await;

    until_quiet(&a, &b, "").await;
    let repo_key = (SHARED, String::new());
    let grove_tip = git(&a.root, &["rev-parse", "refs/heads/main"]);
    let gate_follow = refs::holds::open(".");
    let mut injected = a
        .git
        .repos
        .locked()
        .get(&repo_key)
        .and_then(|local| local.state.clone())
        .expect("the announced state");
    injected.worktrees.push(WorktreeInfo {
        path: "gtree".to_string(),
        head: Head::Branch("grove".to_string(), grove_tip.clone()),
    });
    let deadline = tokio::time::Instant::now() + WAIT;
    while !refs::holds::is_held(".") {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out: the follow parks on the injected worktree"
        );
        b.git.received(&a.id, injected.clone());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let gate_announce = refs::holds::open("announce:");
    git(
        &a.root,
        &[
            "worktree",
            "add",
            "--quiet",
            "--relative-paths",
            "-b",
            "grove",
            "gtree",
        ],
    );
    eventually("the announce read parks with the worktree", || {
        refs::holds::is_held("announce:")
    })
    .await;
    let deadline = tokio::time::Instant::now() + WAIT;
    let mut held = 0usize;
    while held == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out: rows under the missing worktree are held"
        );
        held = b
            .store
            .needs_for_folder(SHARED)
            .await
            .expect("needs")
            .into_iter()
            .filter(|row| row.state == "held" && row.path.as_str().starts_with("gtree/"))
            .count();
        if held == 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    let updated = commit_file(&a.root.join("gtree"), "notes.txt", "one two three");
    let updated_size = std::fs::metadata(a.root.join("gtree/notes.txt"))
        .expect("updated file")
        .len();
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let stored = b
            .store
            .needs_for_folder(SHARED)
            .await
            .expect("needs")
            .into_iter()
            .find(|row| row.state == "held" && row.path.as_str() == "gtree/notes.txt");
        if stored.is_some_and(|row| row.target.size == updated_size) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out: a newer target replaces the held row"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let old = b.folders.remove(0);
    old.shutdown().await;
    b.add_folder(SHARED, b.root.clone(), "skipped/", Some(a.id));
    assert!(
        b.store
            .needs_for_folder(SHARED)
            .await
            .expect("needs")
            .iter()
            .any(|row| row.state == "held" && row.path.as_str().starts_with("gtree/")),
        "held rows survive the restart"
    );
    b.advance_clock(4_000);
    eventually(
        "the expired holdback applies the newer files without git",
        || {
            std::fs::symlink_metadata(b.root.join("gtree/notes.txt"))
                .is_ok_and(|meta| meta.is_file())
                && std::fs::read_to_string(b.root.join("gtree/notes.txt"))
                    .is_ok_and(|content| content == "one two three")
                && !b.root.join("gtree/.git").exists()
        },
    )
    .await;
    refs::holds::release(&gate_announce);
    refs::holds::release(&gate_follow);
    eventually("the worktree is repaired from the applied files", || {
        std::fs::symlink_metadata(b.root.join("gtree/.git")).is_ok()
            && symbolic(&b.root.join("gtree")).as_deref() == Some("refs/heads/grove")
            && oid(&b.root.join("gtree"), "HEAD").as_ref() == Some(&updated)
            && !b.root.join(".git/worktrees/gtree").exists()
    })
    .await;
    until_quiet(&a, &b, "").await;

    b.git
        .set_mark(
            &repo_key,
            "restored",
            super::marks::Mark {
                counter: 1,
                removed: false,
            },
        )
        .await
        .expect("a mark without file rows");
    commit_file(&a.root.join("wt"), ".gitignore", "built/\n");
    eventually("the ignore file of the worktree reaches the peer", || {
        b.root.join("wt/.gitignore").exists() && clean(&b.root.join("wt"))
    })
    .await;
    std::fs::create_dir_all(b.root.join("wt/built")).expect("built directory");
    std::fs::write(b.root.join("wt/built/out.txt"), "keep").expect("built file");
    std::fs::create_dir_all(b.root.join("wt/pkg/web/skipped")).expect("ignored directory");
    std::fs::write(b.root.join("wt/pkg/web/skipped/inner.txt"), "keep").expect("ignored file");
    eventually("the new directories reach the first device", || {
        a.root.join("wt/pkg/web").is_dir()
    })
    .await;
    until_quiet(&a, &b, "").await;
    git(&a.root, &["worktree", "remove", "wt"]);
    let registered = |device: &Device| {
        worktrees_of(&device.root)
            .iter()
            .any(|path| path.ends_with("/wt"))
    };
    eventually(
        "a removed worktree with an ignored file stays, with a note",
        || {
            b.warning()
                .contains("kept here: wt: it still has files here (")
        },
    )
    .await;
    assert!(
        std::fs::symlink_metadata(b.root.join("wt/notes.txt")).is_err() && registered(&b),
        "the dropped worktree empties and stays registered"
    );
    assert_eq!(
        std::fs::read_to_string(b.root.join("wt/pkg/web/skipped/inner.txt"))
            .as_deref()
            .ok(),
        Some("keep"),
        "the ignored file survives the drop"
    );
    std::fs::write(b.root.join("barrier.txt"), "seen").expect("barrier file");
    eventually("a later file outside the kept worktree syncs", || {
        a.root.join("barrier.txt").exists()
    })
    .await;
    assert!(
        std::fs::symlink_metadata(a.root.join("wt")).is_err(),
        "the peer that kept it does not bring it back"
    );
    std::fs::remove_dir_all(b.root.join("wt/built")).expect("built directory");
    std::fs::remove_dir_all(b.root.join("wt/pkg/web/skipped")).expect("ignored directory");
    eventually("the emptied worktree is removed on the peer", || {
        std::fs::symlink_metadata(b.root.join("wt")).is_err()
            && !registered(&b)
            && !b.warning().contains("kept here")
    })
    .await;
    assert!(
        oid(&b.root, "refs/heads/linked").is_some(),
        "the branch stays"
    );
    assert!(
        !b.git.marks(&repo_key).await.expect("marks")["restored"].removed,
        "a worktree the folder lost without deleting it is not a removal"
    );
    git(&b.root, &["worktree", "add", "--quiet", "wt", "linked"]);
    eventually("a worktree added again after a removal syncs", || {
        registered(&a) && registered(&b) && clean(&a.root.join("wt"))
    })
    .await;

    until_quiet(&a, &b, "").await;
    let evil_tip = git(&a.root, &["rev-parse", "refs/heads/main"]);
    let outside = dir.join("outside");
    std::fs::create_dir_all(&outside).expect("outside directory");
    std::fs::create_dir_all(b.root.join("leafdir")).expect("leaf directory");
    #[cfg(unix)]
    {
        let _ = std::fs::remove_file(b.root.join("esc"));
        std::os::unix::fs::symlink(&outside, b.root.join("esc")).expect("symlink");
        let _ = std::fs::remove_dir_all(b.root.join("leafdir"));
        std::os::unix::fs::symlink(&outside, b.root.join("leafdir")).expect("leaf symlink");
    }
    let mut crafted = a
        .git
        .repos
        .locked()
        .get(&repo_key)
        .and_then(|local| local.state.clone())
        .expect("the announced state");
    crafted.worktrees = vec![
        WorktreeInfo {
            path: "esc/wt".to_string(),
            head: Head::Branch("main".to_string(), evil_tip.clone()),
        },
        WorktreeInfo {
            path: ".git/x".to_string(),
            head: Head::Branch("main".to_string(), evil_tip.clone()),
        },
        WorktreeInfo {
            path: "leafdir".to_string(),
            head: Head::Branch("main".to_string(), evil_tip.clone()),
        },
    ];
    b.git.received(&a.id, crafted);
    eventually("a symlinked ancestor path is refused", || {
        b.folders[0]
            .ctx
            .git_note(crate::folder::GitNote::Worktree, &note_key("", "esc/wt"))
            .is_some_and(|note| note.contains("symlink or not a directory"))
    })
    .await;
    eventually("a symlinked worktree leaf is refused", || {
        b.folders[0]
            .ctx
            .git_note(crate::folder::GitNote::Worktree, &note_key("", "leafdir"))
            .is_some_and(|note| note.contains("symlink or not a directory"))
    })
    .await;
    assert!(
        std::fs::symlink_metadata(outside.join(".git")).is_err(),
        "the symlinked leaf never reached the victim directory"
    );
    eventually("a .git component path is refused", || {
        b.folders[0]
            .ctx
            .git_note(crate::folder::GitNote::Worktree, &note_key("", ".git/x"))
            .is_some_and(|note| note.contains("path contains .git"))
    })
    .await;
    assert!(
        std::fs::symlink_metadata(b.root.join("esc/wt")).is_err(),
        "the symlinked path never reached git"
    );
    assert!(
        std::fs::symlink_metadata(b.root.join(".git/x")).is_err(),
        "the .git path never reached git"
    );
    let restored = a
        .git
        .repos
        .locked()
        .get(&repo_key)
        .and_then(|local| local.state.clone())
        .expect("the announced state");
    b.git.received(&a.id, restored);

    until_quiet(&a, &b, "").await;
    git(&a.root, &["worktree", "add", "--quiet", "pvt"]);
    let private_file = std::fs::read_to_string(a.root.join("pvt/notes.txt")).expect("pvt file");
    eventually("the private worktree syncs to the peer", || {
        std::fs::symlink_metadata(b.root.join("pvt/.git")).is_ok()
            && std::fs::read_to_string(b.root.join("pvt/notes.txt"))
                .is_ok_and(|content| content == private_file)
            && clean(&b.root.join("pvt"))
    })
    .await;
    b.trust
        .modify_config(|doc| doc.set_local_worktree(SHARED, "pvt", true))
        .await
        .expect("config");
    b.folders[0]
        .ctx
        .set_local_worktrees(vec![RelativePath::try_new("pvt").expect("path")]);
    until_quiet(&a, &b, "").await;
    assert!(
        std::fs::symlink_metadata(a.root.join("pvt/.git")).is_ok()
            && std::fs::read_to_string(a.root.join("pvt/notes.txt"))
                .is_ok_and(|content| content == private_file)
            && worktrees_of(&a.root)
                .iter()
                .any(|path| path.ends_with("/pvt")),
        "marking local-only leaves the peer's worktree alone"
    );
    assert!(
        std::fs::symlink_metadata(b.root.join("pvt/.git")).is_ok()
            && std::fs::read_to_string(b.root.join("pvt/notes.txt"))
                .is_ok_and(|content| content == private_file),
        "the local-only files survive"
    );
    assert!(
        !a.git
            .peers
            .locked()
            .get(&b.id)
            .and_then(|peer| peer.heard.get(&repo_key))
            .is_some_and(|heard| heard.state.worktrees.iter().any(|row| row.path == "pvt")),
        "the local-only worktree is not announced"
    );
    let staged = git(&b.root.join("pvt"), &["status", "--porcelain"]);
    let held = oid(&b.root, "refs/heads/pvt");
    commit(&a.root, "hold");
    until_quiet(&a, &b, "").await;
    assert!(
        !b.warning().contains("checked out in an unsynced worktree"),
        "the checkout note waits for a held-back branch"
    );
    commit(&a.root.join("pvt"), "private edit");
    let private_tip = git(&a.root.join("pvt"), &["rev-parse", "HEAD"]);
    eventually("the private commit reaches the peer's remote ref", || {
        oid(&b.root, "refs/remotes/alpha-box/pvt").as_ref() == Some(&private_tip)
    })
    .await;
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out: the held-back announcement was processed"
        );
        let processed = {
            let now = a
                .git
                .repos
                .locked()
                .get(&repo_key)
                .and_then(|local| local.state.clone());
            now.is_some_and(|now| {
                b.git
                    .peers
                    .locked()
                    .get(&a.id)
                    .and_then(|peer| peer.heard.get(&repo_key))
                    .is_some_and(|heard| heard.done && !heard.running && heard.state == now)
            })
        };
        if processed {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    eventually(
        "a branch checked out in an unsynced worktree is noted",
        || {
            b.warning()
                .contains("branch pvt checked out in an unsynced worktree: pvt")
        },
    )
    .await;
    assert_eq!(
        oid(&b.root, "refs/heads/pvt"),
        held,
        "the branch checked out in an unsynced worktree did not move"
    );
    assert_eq!(
        git(&b.root.join("pvt"), &["status", "--porcelain"]),
        staged,
        "the unsynced worktree stayed where it was"
    );
    b.trust
        .modify_config(|doc| doc.set_local_worktree(SHARED, "pvt", false))
        .await
        .expect("config");
    b.folders[0].ctx.set_local_worktrees(vec![]);
    commit(&a.root, "wake");
    until_quiet(&a, &b, "").await;
    eventually("the note clears when the worktree rejoins", || {
        !b.warning().contains("checked out in an unsynced worktree")
    })
    .await;
    assert!(
        std::fs::symlink_metadata(a.root.join("pvt/.git")).is_ok()
            && oid(&a.root.join("pvt"), "HEAD").as_ref() == Some(&private_tip)
            && std::fs::symlink_metadata(b.root.join("pvt/.git")).is_ok()
            && oid(&b.root.join("pvt"), "HEAD").as_ref() == Some(&private_tip),
        "unmarking leaves both copies registered"
    );

    until_quiet(&a, &b, "").await;

    let mut c = Device::start(&dir.join("c"), &script, Path::new("/dev/null")).await;
    let orphan = c.root.join("orphan");
    commit(&orphan, "orphan");
    c.add_folder(ORPHANS, c.root.clone(), "", None);
    let recorded = |removed| vec![("orphan".to_string(), removed)];
    let deadline = tokio::time::Instant::now() + WAIT;
    while c.store.git_repos(ORPHANS).await.expect("repos") != recorded(false) {
        assert!(tokio::time::Instant::now() < deadline, "repo is recorded");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    std::fs::remove_dir_all(orphan.join(".git")).expect("remove .git");
    let note = "git repository removed here, not recreated: orphan";
    eventually("a removed repository is noted", || c.warning() == note).await;
    std::fs::remove_dir_all(&orphan).expect("remove directory");
    eventually("the note goes with the directory", || {
        c.warning().is_empty()
    })
    .await;
    assert_eq!(
        c.store.git_repos(ORPHANS).await.expect("repos"),
        recorded(true),
        "the removal is still remembered"
    );

    for device in [a, b, c] {
        device.git.shutdown().await;
        for folder in device.folders {
            folder.shutdown().await;
        }
        device.store.close().await;
    }
}

#[test]
fn t12_git_transport() {
    if let Ok(url) = std::env::var(HELPER_ENV) {
        act_as_helper(&url);
    }
    let dir = TempDir::new().expect("temp dir");
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .expect("paused runtime")
        .block_on(async {
            held_index_lock(dir.path()).await;
            slow_fetch(dir.path()).await;
            stalls().await;
        });
    retry_delays();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        remote_names(dir.path()).await;
        transport(dir.path()).await;
    });
}
