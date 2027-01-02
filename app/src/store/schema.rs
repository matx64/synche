pub const SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS meta (
  key   TEXT PRIMARY KEY,
  value BLOB NOT NULL
);

CREATE TABLE IF NOT EXISTS replicas (
  replica  INTEGER PRIMARY KEY,
  device   BLOB NOT NULL,
  nonce    BLOB NOT NULL,
  sig      BLOB NOT NULL,
  rseq     INTEGER NOT NULL UNIQUE,
  last_ref INTEGER
);

CREATE TABLE IF NOT EXISTS key_flags (
  device BLOB PRIMARY KEY,
  flags  INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS over_cap_replicas (
  replica INTEGER PRIMARY KEY,
  device  BLOB NOT NULL
);

CREATE TABLE IF NOT EXISTS missing_resync (
  peer          BLOB NOT NULL,
  replica       INTEGER NOT NULL,
  attempts      INTEGER NOT NULL,
  next_allowed  INTEGER NOT NULL,
  lacks         INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (peer, replica)
);

CREATE TABLE IF NOT EXISTS resync_pending (
  device BLOB PRIMARY KEY
);

CREATE INDEX IF NOT EXISTS replicas_device ON replicas (device);

CREATE TABLE IF NOT EXISTS replicas_have (
  device     BLOB PRIMARY KEY,
  records_id INTEGER NOT NULL,
  rseq       INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS records_sent (
  device     BLOB PRIMARY KEY,
  records_id INTEGER NOT NULL,
  rseq       INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS folders (
  folder_id   BLOB PRIMARY KEY,
  name        TEXT NOT NULL,
  adoption_id BLOB NOT NULL,
  index_id    INTEGER NOT NULL,
  max_seq     INTEGER NOT NULL,
  generation  INTEGER NOT NULL,
  root_dev    INTEGER NOT NULL,
  restore_pending     INTEGER NOT NULL DEFAULT 0,
  rejections_overflow INTEGER NOT NULL DEFAULT 0,
  state       TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS folder_roots (
  folder_id BLOB PRIMARY KEY REFERENCES folders(folder_id) ON DELETE CASCADE,
  path      TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS h2_rejections (
  folder_id BLOB NOT NULL REFERENCES folders(folder_id) ON DELETE CASCADE,
  replica   INTEGER NOT NULL,
  device    BLOB,
  PRIMARY KEY (folder_id, replica)
);

CREATE TABLE IF NOT EXISTS vouches (
  folder_id BLOB NOT NULL REFERENCES folders(folder_id) ON DELETE CASCADE,
  device    BLOB NOT NULL,
  revoked   INTEGER NOT NULL,
  PRIMARY KEY (folder_id, device)
);

CREATE TABLE IF NOT EXISTS files (
  folder_id      BLOB NOT NULL REFERENCES folders(folder_id) ON DELETE CASCADE,
  path           TEXT NOT NULL,
  kind           INTEGER NOT NULL,
  size           INTEGER NOT NULL,
  mtime_ns       INTEGER NOT NULL,
  executable     INTEGER NOT NULL,
  hash           BLOB,
  symlink_target TEXT,
  deleted        INTEGER NOT NULL,
  version        BLOB NOT NULL,
  modified_by    BLOB NOT NULL,
  seq            INTEGER NOT NULL,
  local_sig      BLOB,
  ignored        INTEGER NOT NULL DEFAULT 0,
  tombstoned_at  INTEGER,
  PRIMARY KEY (folder_id, path)
);

CREATE INDEX IF NOT EXISTS files_seq  ON files (folder_id, seq) WHERE ignored = 0;

CREATE INDEX IF NOT EXISTS files_hash ON files (folder_id, hash) WHERE deleted = 0 AND ignored = 0;

CREATE INDEX IF NOT EXISTS files_gc   ON files (tombstoned_at) WHERE deleted = 1;

CREATE TABLE IF NOT EXISTS progress (
  folder_id BLOB NOT NULL,
  device    BLOB NOT NULL,
  index_id  INTEGER NOT NULL,
  seq       INTEGER NOT NULL,
  PRIMARY KEY (folder_id, device)
);

CREATE TABLE IF NOT EXISTS index_sent (
  folder_id BLOB NOT NULL,
  device    BLOB NOT NULL,
  index_id  INTEGER NOT NULL,
  seq       INTEGER NOT NULL,
  PRIMARY KEY (folder_id, device)
);

CREATE TABLE IF NOT EXISTS needs (
  folder_id     BLOB NOT NULL,
  path          TEXT NOT NULL,
  state         TEXT NOT NULL,
  target        BLOB NOT NULL,
  copy_of       TEXT,
  attempts      INTEGER NOT NULL,
  next_retry_at INTEGER NOT NULL,
  last_error    TEXT,
  PRIMARY KEY (folder_id, path)
);

CREATE TABLE IF NOT EXISTS item_errors (
  folder_id BLOB NOT NULL,
  path      TEXT NOT NULL,
  error     TEXT NOT NULL,
  since     INTEGER NOT NULL,
  PRIMARY KEY (folder_id, path)
);

CREATE TABLE IF NOT EXISTS device_seen (
  device        BLOB PRIMARY KEY,
  last_seen     INTEGER,
  last_addr     TEXT,
  tailscale_id  TEXT
);

CREATE TABLE IF NOT EXISTS shares (
  folder_id BLOB NOT NULL,
  device    BLOB NOT NULL,
  PRIMARY KEY (folder_id, device)
);

CREATE TABLE IF NOT EXISTS repos (
  folder_id  BLOB NOT NULL,
  path       TEXT NOT NULL,
  state      TEXT NOT NULL,
  divergence BLOB,
  PRIMARY KEY (folder_id, path)
);

CREATE TABLE IF NOT EXISTS git_stamps (
  folder_id BLOB NOT NULL,
  repo      TEXT NOT NULL,
  counter   INTEGER NOT NULL,
  device    BLOB NOT NULL,
  head_kind TEXT NOT NULL,
  head_name TEXT NOT NULL,
  PRIMARY KEY (folder_id, repo)
);

CREATE TABLE IF NOT EXISTS git_deleted (
  folder_id BLOB NOT NULL,
  repo      TEXT NOT NULL,
  branch    TEXT NOT NULL,
  PRIMARY KEY (folder_id, repo, branch)
);

CREATE TABLE IF NOT EXISTS git_worktrees (
  folder_id BLOB NOT NULL,
  repo      TEXT NOT NULL,
  path      TEXT NOT NULL,
  counter   INTEGER NOT NULL,
  removed   INTEGER NOT NULL,
  PRIMARY KEY (folder_id, repo, path)
);

CREATE TABLE IF NOT EXISTS worktree_links (
  folder_id  BLOB PRIMARY KEY,
  parent     BLOB NOT NULL,
  repo       TEXT NOT NULL,
  path       TEXT NOT NULL,
  state      TEXT NOT NULL,
  changed_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS git_ignores (
  folder_id BLOB NOT NULL,
  path      TEXT NOT NULL,
  rules     TEXT NOT NULL,
  worktree  TEXT NOT NULL,
  counter   INTEGER NOT NULL,
  seq       INTEGER NOT NULL,
  stored_at INTEGER NOT NULL,
  PRIMARY KEY (folder_id, path)
);

CREATE TABLE IF NOT EXISTS git_remotes (
  device      BLOB PRIMARY KEY,
  remote_name TEXT NOT NULL UNIQUE COLLATE NOCASE
);
";
