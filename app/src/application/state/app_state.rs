use crate::{
    domain::{
        AppPorts, BroadcastChannel, CanonicalPath, Config, ConfigDirectory, HttpOverrides, Peer,
        PortOverrides, RelativePath, ServerEvent, SyncDirectory,
    },
    utils::dirs::SyncheDirs,
};
use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, Ipv4Addr},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    fs, io,
    sync::{Mutex, RwLock, broadcast},
};
use tracing::warn;
use uuid::Uuid;

/// Soft cap on the pending-request registry to bound memory in the
/// face of a misbehaving peer or watcher storm. Honest workloads stay
/// well under this.
const MAX_PENDING_REQUESTS: usize = 4096;

/// How long an outstanding request remains valid. Beyond this, the
/// peer is treated as having dropped the request and a fresh
/// inbound Transfer for the same (peer, name) is considered
/// unsolicited.
const PENDING_REQUEST_TTL: Duration = Duration::from_secs(300);

pub const DEFAULT_HTTP_PORT: u16 = 42880;
pub const DEFAULT_PRESENCE_PORT: u16 = 42881;
pub const DEFAULT_TRANSPORT_PORT: u16 = 42882;
pub const DEFAULT_HTTP_BIND: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

type PendingTransferKey = (Uuid, RelativePath);

#[derive(Default)]
struct PendingTransferRegistry {
    requests: HashMap<PendingTransferKey, Instant>,
    claims: HashSet<PendingTransferKey>,
}

/// Resolves the effective ports with precedence CLI > config > default.
/// Each port is resolved independently, so a single overridden field does
/// not force the others off their defaults.
pub(crate) fn resolve_ports(cli: &PortOverrides, cfg: &PortOverrides) -> AppPorts {
    AppPorts {
        http: cli.http.or(cfg.http).unwrap_or(DEFAULT_HTTP_PORT),
        presence: cli
            .presence
            .or(cfg.presence)
            .unwrap_or(DEFAULT_PRESENCE_PORT),
        transport: cli
            .transport
            .or(cfg.transport)
            .unwrap_or(DEFAULT_TRANSPORT_PORT),
    }
}

/// Resolves the HTTP bind address with precedence CLI > config > default
/// (`127.0.0.1`). Loopback keeps the GUI private to the machine; a
/// non-loopback bind exposes an unauthenticated API on the network.
pub(crate) fn resolve_http_bind(cli: Option<IpAddr>, cfg: Option<IpAddr>) -> IpAddr {
    cli.or(cfg).unwrap_or(DEFAULT_HTTP_BIND)
}

/// Process-wide runtime hub shared as `Arc<AppState>` across every
/// subsystem.
///
/// Holds the device's identities (`local_id` persists across
/// restarts; `instance_id` is regenerated per process), the active
/// `home_path` and port assignments, the live peer and sync-dir maps,
/// and the SSE broadcast channel used to push events to the GUI.
///
/// All on-disk paths are resolved through the injected `SyncheDirs`
/// rather than global statics — see `CLAUDE.md` (Runtime / data
/// files) for why tests depend on per-test isolation here.
pub struct AppState {
    dirs: SyncheDirs,
    ports: AppPorts,
    http_bind: IpAddr,
    local_id: Uuid,
    instance_id: Uuid,
    hostname: String,
    home_path: CanonicalPath,
    local_ip: RwLock<IpAddr>,
    sse_broadcast: BroadcastChannel<ServerEvent>,
    pub(super) peers: RwLock<HashMap<Uuid, Peer>>,
    pub(super) sync_dirs: RwLock<HashMap<RelativePath, SyncDirectory>>,

    /// Outstanding Requests we have sent to peers, plus one-shot
    /// claims for Transfers that the TCP adapter has accepted for
    /// staging but the application has not consumed yet.
    pending_transfers: Mutex<PendingTransferRegistry>,

    /// Coarse gate for inbound path mutations. File transfers and file
    /// tombstones take a shared guard before their exact per-entry lock;
    /// directory tombstones take an exclusive guard while removing and
    /// tombstoning the subtree so child transfers cannot race behind
    /// the directory delete.
    path_mutations: RwLock<()>,

    /// Per-entry serialization for inbound Transfer commits and peer
    /// tombstone application. `commit_staged_transfer` acquires the
    /// inner mutex across compare → rename → persist, and accepted peer
    /// tombstones use the same mutex before revalidating and removing
    /// disk state, so same-path inbound updates cannot interleave.
    inflight_transfers: Mutex<HashMap<RelativePath, Arc<Mutex<()>>>>,

    /// Paths the synchronizer is currently mutating on disk on behalf of
    /// a peer (a Transfer commit's move→persist window, or a peer
    /// tombstone's file removal). The file watcher skips events for
    /// these paths so a remote write does not masquerade as a local edit
    /// or delete and broadcast a spurious `Metadata`.
    /// A plain `HashSet` is sufficient because the per-entry inflight
    /// lock already serializes same-path remote writes.
    remote_writes: Mutex<HashSet<RelativePath>>,
}

impl AppState {
    /// Build an `AppState` from explicit directories and CLI overrides.
    ///
    /// `main` builds `SyncheDirs::from_os()` (or `rooted_at` for `--config-dir`)
    /// once and threads it through `Synchronizer::run_default_with_restart`; tests
    /// construct their own `SyncheDirs` rooted in a per-test `TempDir` for
    /// isolation. The effective ports and HTTP bind are resolved here against
    /// the loaded config with precedence CLI > config > default (see
    /// [`resolve_ports`] and [`resolve_http_bind`]).
    pub async fn new(
        dirs: SyncheDirs,
        cli_ports: PortOverrides,
        cli_http: HttpOverrides,
    ) -> Arc<Self> {
        let config = Config::init(&dirs).await.unwrap();
        let ports = resolve_ports(&cli_ports, &config.ports);
        let http_bind = resolve_http_bind(cli_http.bind, config.http.bind);

        let local_ip = local_ip_address::local_ip().unwrap();
        let (local_id, instance_id) = Self::init_ids(&dirs).await.unwrap();

        let hostname = hostname::get().unwrap().to_string_lossy().to_string();
        let hostname = hostname
            .strip_suffix(".local")
            .unwrap_or(&hostname)
            .to_string();

        let sync_dirs = RwLock::new(
            config
                .directory
                .iter()
                .map(|d| (d.name.clone(), d.to_sync()))
                .collect(),
        );

        Arc::new(Self {
            dirs,
            ports,
            http_bind,
            hostname,
            local_id,
            instance_id,
            peers: Default::default(),
            sse_broadcast: BroadcastChannel::new(100),
            home_path: config.home_path,
            local_ip: RwLock::new(local_ip),
            sync_dirs,
            pending_transfers: Mutex::new(PendingTransferRegistry::default()),
            path_mutations: RwLock::new(()),
            inflight_transfers: Mutex::new(HashMap::new()),
            remote_writes: Mutex::new(HashSet::new()),
        })
    }

    /// Register an outstanding Request that we just sent (or are
    /// about to send) to `peer_id` for `name`. Any subsequent inbound
    /// Transfer that doesn't match an entry registered here is
    /// considered unsolicited and dropped before touching `home_path`.
    pub async fn register_pending_request(&self, peer_id: Uuid, name: RelativePath) {
        let mut registry = self.pending_transfers.lock().await;
        // The hot path during a handshake fan-out is a pure insert.
        // The TTL sweep and eviction are deferred until the soft cap
        // is actually pressured.
        if registry.requests.len() >= MAX_PENDING_REQUESTS {
            sweep_stale_requests(&mut registry.requests);
            if registry.requests.len() >= MAX_PENDING_REQUESTS
                && let Some(oldest) = registry
                    .requests
                    .iter()
                    .min_by_key(|(_, ts)| **ts)
                    .map(|(k, _)| k.clone())
            {
                registry.requests.remove(&oldest);
                warn!(
                    pending = MAX_PENDING_REQUESTS,
                    "pending_requests at soft cap; evicting oldest"
                );
            }
        }
        registry.requests.insert((peer_id, name), Instant::now());
    }

    /// Atomically move a live pending request into a one-shot staging
    /// claim. The TCP adapter uses this before writing Transfer bytes
    /// to disk so unsolicited transfers are drained instead of staged.
    pub async fn claim_pending_request_for_staging(
        &self,
        peer_id: Uuid,
        name: &RelativePath,
    ) -> bool {
        let mut registry = self.pending_transfers.lock().await;
        let key = (peer_id, name.clone());

        if registry.claims.contains(&key) {
            return false;
        }

        match registry.requests.remove(&key) {
            Some(ts) if ts.elapsed() <= PENDING_REQUEST_TTL => {
                registry.claims.insert(key);
                true
            }
            _ => false,
        }
    }

    /// Atomically check-and-remove a pending request. Returns `true` if
    /// a non-expired entry was present or the TCP layer already
    /// preclaimed the request before staging (i.e. the inbound Transfer
    /// is legitimate); `false` otherwise (drop the staged bytes).
    pub async fn take_pending_request(&self, peer_id: Uuid, name: &RelativePath) -> bool {
        let mut registry = self.pending_transfers.lock().await;
        let key = (peer_id, name.clone());
        if registry.claims.remove(&key) {
            return true;
        }
        matches!(registry.requests.remove(&key), Some(ts) if ts.elapsed() <= PENDING_REQUEST_TTL)
    }

    /// Release a TCP pre-stage claim when staging or hash validation
    /// fails before a `TransportEvent` reaches the application layer.
    pub async fn release_pending_transfer_claim(&self, peer_id: Uuid, name: &RelativePath) {
        let mut registry = self.pending_transfers.lock().await;
        registry.claims.remove(&(peer_id, name.clone()));
    }

    /// Drop outstanding transfer requests and staging claims under a
    /// directory that has just been accepted as deleted. This keeps old
    /// in-flight requests from needlessly staging bytes that the
    /// application will reject under the ancestor tombstone check.
    pub async fn cancel_pending_transfers_under_dir(&self, dir: &RelativePath) {
        let mut registry = self.pending_transfers.lock().await;
        registry
            .requests
            .retain(|(_, name), _| !name.starts_with_dir(dir));
        registry
            .claims
            .retain(|(_, name)| !name.starts_with_dir(dir));
    }

    pub async fn acquire_path_mutation_shared(&self) -> tokio::sync::RwLockReadGuard<'_, ()> {
        self.path_mutations.read().await
    }

    pub async fn acquire_path_mutation_exclusive(&self) -> tokio::sync::RwLockWriteGuard<'_, ()> {
        self.path_mutations.write().await
    }

    /// Acquire (or create) the per-entry mutex guard used to serialize
    /// inbound Transfer commits and accepted peer tombstones. Caller
    /// holds the returned `Arc<Mutex<()>>` across compare plus the disk
    /// and metadata changes; another inbound update for the same entry
    /// waits on the same lock and observes the first update's effect.
    pub async fn acquire_inflight_lock(&self, name: &RelativePath) -> Arc<Mutex<()>> {
        let mut map = self.inflight_transfers.lock().await;
        if let Some(existing) = map.get(name) {
            return existing.clone();
        }
        let lock = Arc::new(Mutex::new(()));
        map.insert(name.clone(), lock.clone());
        lock
    }

    /// Drop the per-entry mutex from the map once no other task is
    /// holding it. Run after committing/dropping a Transfer or applying
    /// a peer tombstone to keep the map from accumulating one entry per
    /// ever-seen path.
    pub async fn release_inflight_lock(&self, name: &RelativePath) {
        let mut map = self.inflight_transfers.lock().await;
        if let Some(lock) = map.get(name)
            && Arc::strong_count(lock) <= 1
        {
            map.remove(name);
        }
    }

    /// Mark `name` as being written on disk by the synchronizer on
    /// behalf of a peer. The watcher skips events for marked paths.
    /// Pair every `mark` with a `clear`, including on
    /// error paths — `clear` is async so it cannot run from a `Drop`.
    pub async fn mark_remote_write(&self, name: &RelativePath) {
        self.remote_writes.lock().await.insert(name.clone());
    }

    /// Clear the remote-write mark for `name` once the synchronizer has
    /// finished mutating it on disk (after the metadata persist for a
    /// Transfer commit, or after the file removal for a tombstone).
    pub async fn clear_remote_write(&self, name: &RelativePath) {
        self.remote_writes.lock().await.remove(name);
    }

    /// Returns `true` while the synchronizer is mid-write on `name`, or
    /// while `name` is an ancestor/descendant of a marked path. The
    /// watcher uses this to suppress self-triggered events before the
    /// metadata persist makes the on-disk hash match the stored row, and
    /// to suppress parent-directory create events and child remove events
    /// produced by the same remote write.
    pub async fn is_remote_write_in_progress(&self, name: &RelativePath) -> bool {
        self.remote_writes
            .lock()
            .await
            .iter()
            .any(|marked| name.starts_with_dir(marked) || marked.starts_with_dir(name))
    }

    pub fn dirs(&self) -> &SyncheDirs {
        &self.dirs
    }

    pub fn ports(&self) -> &AppPorts {
        &self.ports
    }

    pub fn http_bind(&self) -> IpAddr {
        self.http_bind
    }

    pub fn local_id(&self) -> Uuid {
        self.local_id
    }

    pub fn instance_id(&self) -> Uuid {
        self.instance_id
    }

    pub fn hostname(&self) -> &String {
        &self.hostname
    }

    pub fn home_path(&self) -> &CanonicalPath {
        &self.home_path
    }

    pub async fn local_ip(&self) -> IpAddr {
        *self.local_ip.read().await
    }

    pub fn sse_sender(&self) -> broadcast::Sender<ServerEvent> {
        self.sse_broadcast.sender()
    }

    pub fn sse_subscribe(&self) -> broadcast::Receiver<ServerEvent> {
        self.sse_broadcast.subscribe()
    }

    /// Broadcast a `ConflictDetected` SSE for a conflict copy, deriving the
    /// sync dir and original entry path from the copy's name. No-op if the
    /// path is not a recognized conflict copy.
    pub fn broadcast_conflict_detected(&self, conflict_path: &RelativePath) {
        let Some(original_path) = conflict_path.conflict_origin() else {
            return;
        };
        let _ = self.sse_sender().send(ServerEvent::ConflictDetected {
            dir: conflict_path.sync_dir(),
            conflict_path: conflict_path.clone(),
            original_path,
        });
    }

    /// Broadcast a `ConflictResolved` SSE for a conflict copy that was
    /// removed. No-op if the path is not a recognized conflict copy.
    pub fn broadcast_conflict_resolved(&self, conflict_path: &RelativePath) {
        if !conflict_path.is_conflict_file() {
            return;
        }
        let _ = self.sse_sender().send(ServerEvent::ConflictResolved {
            dir: conflict_path.sync_dir(),
            conflict_path: conflict_path.clone(),
        });
    }

    async fn init_ids(dirs: &SyncheDirs) -> io::Result<(Uuid, Uuid)> {
        let file = dirs.device_id_file();

        let local_id = if !file.exists() {
            let id = Uuid::new_v4();
            fs::write(&file, id.to_string()).await?;
            id
        } else {
            let id = fs::read_to_string(&file).await?;
            Uuid::parse_str(&id).map_err(io::Error::other)?
        };

        Ok((local_id, Uuid::new_v4()))
    }

    /// Adds `name` to `config.toml` and the in-memory `sync_dirs`
    /// map. Returns `Ok(false)` if the directory was already present
    /// (idempotent, no rewrite).
    pub async fn add_dir_to_config(&self, name: &RelativePath) -> io::Result<bool> {
        let mut directory: Vec<ConfigDirectory> = {
            let dirs = self.sync_dirs.read().await;

            if dirs.contains_key(name) {
                return Ok(false);
            }

            dirs.values().map(|d| d.to_config()).collect()
        };

        directory.push(ConfigDirectory {
            name: name.to_owned(),
        });

        let (ports, http) = self.current_config_overrides().await;

        self.write_config(&Config {
            directory,
            home_path: self.home_path.clone(),
            ports,
            http,
        })
        .await
        .map(|_| true)
    }

    /// Removes `name` from `config.toml`. No-op if the directory was
    /// not configured.
    pub async fn remove_dir_from_config(&self, name: &RelativePath) -> io::Result<()> {
        let directory: Vec<ConfigDirectory> = {
            let dirs = self.sync_dirs.read().await;

            if !dirs.contains_key(name) {
                return Ok(());
            }

            dirs.iter()
                .filter(|(path, _)| *path != name)
                .map(|(_, d)| d.to_config())
                .collect()
        };

        let (ports, http) = self.current_config_overrides().await;

        self.write_config(&Config {
            directory,
            home_path: self.home_path.clone(),
            ports,
            http,
        })
        .await
    }

    /// Validates `new_path` and rewrites `config.toml` with it. The
    /// running synchronizer observes the change through its config
    /// watcher and triggers the `HOME_PATH_CHANGED:` restart loop in
    /// `Synchronizer::run_default_with_restart`.
    pub async fn set_home_path_in_config(&self, new_path: String) -> io::Result<()> {
        let new_home_path = self.validate_home_path(&new_path).await?;

        let directory: Vec<ConfigDirectory> = {
            self.sync_dirs
                .read()
                .await
                .values()
                .map(|d| d.to_config())
                .collect()
        };

        let (ports, http) = self.current_config_overrides().await;

        self.write_config(&Config {
            directory,
            home_path: new_home_path,
            ports,
            http,
        })
        .await
    }

    /// Canonicalizes `path_str`, creating the directory (and parents)
    /// if it does not exist. Errors if the path exists but is not a
    /// directory.
    pub async fn validate_home_path(&self, path_str: &str) -> io::Result<CanonicalPath> {
        let path_buf = PathBuf::from(path_str);

        if !path_buf.exists() {
            fs::create_dir_all(&path_buf).await?;
        } else if !path_buf.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Path exists but is not a directory",
            ));
        }

        CanonicalPath::new(&path_buf)
    }

    /// Reads the `[ports]` and `[http]` blocks currently on disk. `AppState`
    /// keeps only the resolved `AppPorts` and bind address, not the original
    /// config blocks, so config rewrites (dir add/remove, home_path change)
    /// must re-read them to avoid clobbering user-set blocks. Falls back to
    /// empty if the file is missing or unparseable.
    async fn current_config_overrides(&self) -> (PortOverrides, HttpOverrides) {
        match fs::read_to_string(self.dirs.config_file()).await {
            Ok(contents) => toml::from_str::<Config>(&contents)
                .map(|cfg| (cfg.ports, cfg.http))
                .unwrap_or_default(),
            Err(_) => Default::default(),
        }
    }

    async fn write_config(&self, config: &Config) -> io::Result<()> {
        let contents = toml::to_string_pretty(config).map_err(io::Error::other)?;
        fs::write(self.dirs.config_file(), contents).await
    }

    /// Returns `true` if `name` is an exact match for a configured
    /// sync directory.
    pub async fn contains_sync_dir(&self, name: &RelativePath) -> bool {
        self.sync_dirs.read().await.contains_key(name)
    }

    /// Returns `true` if `path` falls under any configured sync
    /// directory — the boundary check that decides whether a watcher
    /// event is relevant.
    ///
    /// Uses component-aware matching via `RelativePath::starts_with_dir`,
    /// so a configured dir `foo` does **not** match a sibling path
    /// `foobar/file.txt`.
    pub async fn is_under_sync_dir(&self, path: &RelativePath) -> bool {
        let dirs = self.sync_dirs.read().await;
        dirs.keys().any(|d| path.starts_with_dir(d))
    }
}

fn sweep_stale_requests(map: &mut HashMap<PendingTransferKey, Instant>) {
    map.retain(|_, ts| ts.elapsed() <= PENDING_REQUEST_TTL);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::test_support::test_env;
    use tempfile::TempDir;

    #[tokio::test]
    async fn test_state_getters() {
        let env = test_env().await;
        let state = &env.state;

        let _ports = state.ports();
        let _local_id = state.local_id();
        let _instance_id = state.instance_id();
        let _hostname = state.hostname();
        let _home_path = state.home_path();
        let _local_ip = state.local_ip().await;

        let instance1 = state.instance_id();
        let env2 = test_env().await;
        let instance2 = env2.state.instance_id();

        assert_ne!(
            instance1, instance2,
            "Instance IDs should be unique per AppState instance"
        );
    }

    #[tokio::test]
    async fn test_local_id_persistence() {
        // Reuse the same SyncheDirs so the on-disk device_id file is shared
        // between two AppState constructions — mirrors a process restart.
        let env = test_env().await;
        let local_id1 = env.state.local_id();

        let state2 = AppState::new(
            env.dirs.clone(),
            PortOverrides::ephemeral(),
            HttpOverrides::default(),
        )
        .await;
        let local_id2 = state2.local_id();

        assert_eq!(
            local_id1, local_id2,
            "Local ID should persist across AppState instances"
        );
    }

    #[test]
    fn resolve_ports_falls_back_to_defaults_when_empty() {
        let ports = resolve_ports(&PortOverrides::default(), &PortOverrides::default());
        assert_eq!(ports.http, DEFAULT_HTTP_PORT);
        assert_eq!(ports.presence, DEFAULT_PRESENCE_PORT);
        assert_eq!(ports.transport, DEFAULT_TRANSPORT_PORT);
    }

    #[test]
    fn resolve_ports_config_overrides_default() {
        let cfg = PortOverrides {
            http: Some(1111),
            presence: Some(2222),
            transport: Some(3333),
        };
        let ports = resolve_ports(&PortOverrides::default(), &cfg);
        assert_eq!(ports.http, 1111);
        assert_eq!(ports.presence, 2222);
        assert_eq!(ports.transport, 3333);
    }

    #[test]
    fn resolve_ports_cli_overrides_config_and_default() {
        let cli = PortOverrides {
            http: Some(9999),
            presence: None,
            transport: None,
        };
        let cfg = PortOverrides {
            http: Some(1111),
            presence: Some(2222),
            transport: None,
        };
        let ports = resolve_ports(&cli, &cfg);
        // CLI wins for http.
        assert_eq!(ports.http, 9999);
        // Config wins for presence (CLI unset).
        assert_eq!(ports.presence, 2222);
        // Default wins for transport (both unset).
        assert_eq!(ports.transport, DEFAULT_TRANSPORT_PORT);
    }

    #[tokio::test]
    async fn test_validate_home_path_creates_missing_dir() {
        let temp = TempDir::new().unwrap();
        let new_dir = temp.path().join("new_directory");
        let env = test_env().await;

        assert!(!new_dir.exists(), "Directory should not exist initially");

        let result = env
            .state
            .validate_home_path(new_dir.to_str().unwrap())
            .await;
        assert!(result.is_ok(), "Should create missing directory");

        assert!(new_dir.exists(), "Directory should have been created");
        assert!(new_dir.is_dir(), "Created path should be a directory");
    }

    #[tokio::test]
    async fn test_validate_home_path_creates_nested_dirs() {
        let temp = TempDir::new().unwrap();
        let nested_dir = temp.path().join("level1").join("level2").join("level3");
        let env = test_env().await;

        assert!(!nested_dir.exists());

        let result = env
            .state
            .validate_home_path(nested_dir.to_str().unwrap())
            .await;
        assert!(result.is_ok(), "Should create nested directories");

        assert!(nested_dir.exists());
        assert!(nested_dir.is_dir());
    }

    #[tokio::test]
    async fn test_validate_home_path_rejects_file() {
        let temp = TempDir::new().unwrap();
        let file_path = temp.path().join("file.txt");
        tokio::fs::write(&file_path, "test content").await.unwrap();
        let env = test_env().await;

        assert!(file_path.exists());
        assert!(file_path.is_file());

        let result = env
            .state
            .validate_home_path(file_path.to_str().unwrap())
            .await;
        assert!(result.is_err(), "Should reject file path");

        let err = result.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("not a directory"));
    }

    #[tokio::test]
    async fn test_validate_home_path_accepts_unique_directory() {
        // Previously this test wrote to `./test_relative` in the workspace
        // CWD, which is process-global and races between concurrent tests.
        // Test the same code path (`fs::create_dir_all` + `canonicalize`)
        // with a guaranteed-unique absolute path instead.
        let temp = TempDir::new().unwrap();
        let unique = temp.path().join(format!("test_path_{}", Uuid::new_v4()));
        let env = test_env().await;

        let result = env.state.validate_home_path(unique.to_str().unwrap()).await;
        assert!(result.is_ok(), "Should handle freshly-created paths");
        assert!(unique.exists());
    }

    #[tokio::test]
    async fn test_validate_home_path_with_spaces() {
        let temp = TempDir::new().unwrap();
        let dir_with_spaces = temp.path().join("my sync folder");
        let env = test_env().await;

        let result = env
            .state
            .validate_home_path(dir_with_spaces.to_str().unwrap())
            .await;
        assert!(result.is_ok(), "Should handle paths with spaces");

        assert!(dir_with_spaces.exists());
    }

    #[tokio::test]
    async fn test_validate_home_path_valid_existing_dir() {
        let temp = TempDir::new().unwrap();
        let env = test_env().await;

        let result = env
            .state
            .validate_home_path(temp.path().to_str().unwrap())
            .await;
        assert!(result.is_ok(), "Should accept existing directory");

        let canonical = result.unwrap();
        assert!(canonical.exists());
        assert!(canonical.is_dir());
    }

    #[tokio::test]
    async fn test_contains_sync_dir_existing() {
        let env = test_env().await;

        let dirs: Vec<RelativePath> = env.state.sync_dirs.read().await.keys().cloned().collect();

        if let Some(dir) = dirs.first() {
            assert!(
                env.state.contains_sync_dir(dir).await,
                "Should find existing sync directory"
            );
        }
    }

    #[tokio::test]
    async fn test_is_under_sync_dir_direct_child() {
        let env = test_env().await;

        let dirs: Vec<RelativePath> = env.state.sync_dirs.read().await.keys().cloned().collect();

        if let Some(dir) = dirs.first() {
            let child_path = RelativePath::from(format!(
                "{}/subdir/file.txt",
                <RelativePath as AsRef<str>>::as_ref(dir)
            ));
            assert!(
                env.state.is_under_sync_dir(&child_path).await,
                "File under sync dir should be detected"
            );
        }
    }

    #[tokio::test]
    async fn test_is_under_sync_dir_exact_match() {
        let env = test_env().await;

        let dirs: Vec<RelativePath> = env.state.sync_dirs.read().await.keys().cloned().collect();

        if let Some(dir) = dirs.first() {
            assert!(
                env.state.is_under_sync_dir(dir).await,
                "Sync dir itself should match is_under_sync_dir"
            );
        }
    }

    /// Verifies the component-aware boundary check. A configured sync dir
    /// `foo` must NOT match a sibling path like `foobar/file.txt`.
    #[tokio::test]
    async fn is_under_sync_dir_does_not_match_string_prefix_siblings() {
        let env = crate::utils::test_support::test_env_with_dirs(&["foo"]).await;

        assert!(
            env.state.is_under_sync_dir(&"foo/file.txt".into()).await,
            "child path under foo/ should match"
        );
        assert!(
            !env.state.is_under_sync_dir(&"foobar/file.txt".into()).await,
            "string-prefix sibling foobar/ must NOT match foo"
        );
    }

    #[tokio::test]
    async fn test_add_dir_to_config_duplicate_prevention() {
        let env = test_env().await;

        let dirs: Vec<RelativePath> = env.state.sync_dirs.read().await.keys().cloned().collect();

        if let Some(existing_dir) = dirs.first() {
            let result = env.state.add_dir_to_config(existing_dir).await;

            assert!(result.is_ok(), "Should not error on duplicate");
            assert!(
                !result.unwrap(),
                "Should return false for duplicate directory"
            );
        }
    }

    #[tokio::test]
    async fn test_remove_dir_from_config_non_existent() {
        let env = test_env().await;
        let non_existent = RelativePath::from(format!("non_existent_dir_{}", Uuid::new_v4()));

        let result = env.state.remove_dir_from_config(&non_existent).await;
        assert!(
            result.is_ok(),
            "Removing non-existent directory should be OK (idempotent)"
        );
    }

    #[tokio::test]
    async fn test_sse_broadcast_channels() {
        let env = test_env().await;
        let state = &env.state;

        let sender = state.sse_sender();
        let mut receiver1 = state.sse_subscribe();
        let mut receiver2 = state.sse_subscribe();

        let test_event = ServerEvent::ServerRestart;
        sender.send(test_event.clone()).ok();

        let recv1 =
            tokio::time::timeout(std::time::Duration::from_millis(100), receiver1.recv()).await;
        let recv2 =
            tokio::time::timeout(std::time::Duration::from_millis(100), receiver2.recv()).await;

        assert!(recv1.is_ok(), "First receiver should get event");
        assert!(recv2.is_ok(), "Second receiver should get event");
    }

    #[tokio::test]
    async fn remote_write_mark_round_trip() {
        let env = test_env().await;
        let name: RelativePath = "sync/payload.bin".into();

        assert!(!env.state.is_remote_write_in_progress(&name).await);
        env.state.mark_remote_write(&name).await;
        assert!(
            env.state.is_remote_write_in_progress(&name).await,
            "mark must be observable"
        );
        env.state.clear_remote_write(&name).await;
        assert!(
            !env.state.is_remote_write_in_progress(&name).await,
            "clear must remove the mark"
        );
    }

    #[tokio::test]
    async fn pending_request_claim_is_consumed_once() {
        let env = test_env().await;
        let peer = Uuid::new_v4();
        let name: RelativePath = "sync/payload.bin".into();

        env.state.register_pending_request(peer, name.clone()).await;

        assert!(
            env.state
                .claim_pending_request_for_staging(peer, &name)
                .await,
            "live pending request should become a staging claim"
        );
        assert!(
            env.state.take_pending_request(peer, &name).await,
            "application should consume the staging claim"
        );
        assert!(
            !env.state.take_pending_request(peer, &name).await,
            "staging claim must be one-shot"
        );
    }

    #[tokio::test]
    async fn duplicate_pending_request_claims_fail() {
        let env = test_env().await;
        let peer = Uuid::new_v4();
        let name: RelativePath = "sync/payload.bin".into();

        env.state.register_pending_request(peer, name.clone()).await;
        assert!(
            env.state
                .claim_pending_request_for_staging(peer, &name)
                .await
        );
        assert!(
            !env.state
                .claim_pending_request_for_staging(peer, &name)
                .await,
            "a second transfer cannot reuse the same request"
        );
    }

    #[tokio::test]
    async fn expired_pending_request_cannot_be_claimed() {
        let env = test_env().await;
        let state = &env.state;
        let peer = Uuid::new_v4();
        let name: RelativePath = "sync/stale.bin".into();

        {
            let mut registry = state.pending_transfers.lock().await;
            registry.requests.insert(
                (peer, name.clone()),
                Instant::now() - PENDING_REQUEST_TTL - Duration::from_secs(1),
            );
        }

        assert!(
            !state.claim_pending_request_for_staging(peer, &name).await,
            "expired request must not become a staging claim"
        );
        assert!(
            !state.take_pending_request(peer, &name).await,
            "expired request must not be consumed later"
        );
    }

    /// `register_pending_request` should pay the O(n) sweep + eviction
    /// only when the soft cap is actually pressured. Below the cap a
    /// stale entry survives — `take_pending_request` is responsible
    /// for rejecting it on consume via the TTL check. Once we push
    /// the map to the cap, the sweep runs and the stale entry is
    /// removed.
    #[tokio::test]
    async fn register_pending_request_sweeps_only_on_cap() {
        let env = test_env().await;
        let state = &env.state;
        let stale_peer = Uuid::new_v4();
        let stale_name: RelativePath = "sync/stale.bin".into();

        // Seed a manually-stale entry by reaching past the public API.
        {
            let mut registry = state.pending_transfers.lock().await;
            registry.requests.insert(
                (stale_peer, stale_name.clone()),
                Instant::now() - PENDING_REQUEST_TTL - Duration::from_secs(1),
            );
        }

        // Below-cap registrations must not sweep, so the stale entry
        // survives.
        for i in 0..16 {
            state
                .register_pending_request(
                    Uuid::new_v4(),
                    RelativePath::from(format!("sync/file-{i}.bin")),
                )
                .await;
        }
        {
            let registry = state.pending_transfers.lock().await;
            assert!(
                registry
                    .requests
                    .contains_key(&(stale_peer, stale_name.clone())),
                "stale entry must survive below-cap registrations"
            );
        }

        // Push to the soft cap. The next registration trips the sweep
        // and the stale entry is reaped before any oldest-eviction
        // would have to choose a victim.
        {
            let mut registry = state.pending_transfers.lock().await;
            while registry.requests.len() < MAX_PENDING_REQUESTS {
                let peer = Uuid::new_v4();
                let name: RelativePath = format!("sync/pad-{}.bin", registry.requests.len()).into();
                registry.requests.insert((peer, name), Instant::now());
            }
        }
        state
            .register_pending_request(Uuid::new_v4(), "sync/trigger.bin".into())
            .await;
        {
            let registry = state.pending_transfers.lock().await;
            assert!(
                !registry.requests.contains_key(&(stale_peer, stale_name)),
                "stale entry must be swept once cap is pressured"
            );
        }
    }
}
