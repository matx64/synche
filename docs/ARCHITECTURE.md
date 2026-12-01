# Architecture Guide

This document describes the sync engine internals: the hexagonal layer structure, conflict resolution via version vectors, the TCP wire format, the `home_path` restart contract, and mDNS peer discovery.

---

## Hexagonal Architecture Layout

Synche follows a **ports-and-adapters** (hexagonal) layout.  The three layers have a strict one-way dependency: `domain` ← `application` ← `infra`.  No layer may reach across or skip a boundary.

```
app/src/
├── domain/          ← pure types, no I/O, no async
├── application/     ← services + port traits
└── infra/           ← concrete adapters
```

### `domain/`

Pure Rust types with no I/O and no async.  The full domain surface is re-exported from [`app/src/domain/mod.rs`](../app/src/domain/mod.rs):

- `Config`, `SyncDirectory`, `AppPorts`
- `Peer`
- `EntryInfo`, `EntryKind`, `VersionVector`, `VersionCmp`
- `CanonicalPath`, `RelativePath`
- `ServerEvent`
- `TransportData`, `TransportEvent`, `TransportMetadata`, `HandshakeData`
- Channel helpers: `BroadcastChannel`, `MutexChannel`

### `application/`

Services and the **port traits** they depend on.  Each subsystem defines its trait in an `interface.rs`:

| Trait | Location |
|-------|----------|
| `FileWatcherInterface` | [`application/watcher/interface.rs`](../app/src/application/watcher/interface.rs) |
| `TransportInterface` | [`application/network/transport/interface.rs`](../app/src/application/network/transport/interface.rs) |
| `PresenceInterface` | [`application/network/presence/interface.rs`](../app/src/application/network/presence/interface.rs) |
| `PersistenceInterface` | [`application/persistence/interface.rs`](../app/src/application/persistence/interface.rs) |

The services that consume those ports are `FileWatcher`, `TransportService`, `PresenceService`, `EntryManager`, and `PeerManager`.  The top-level orchestrator is `Synchronizer` ([`application/sync.rs`](../app/src/application/sync.rs)).

### `infra/`

Concrete adapters wired up in `Synchronizer::new_default()`:

| Adapter | Port satisfied | Source |
|---------|---------------|--------|
| `NotifyFileWatcher` | `FileWatcherInterface` | [`infra/watcher/notify.rs`](../app/src/infra/watcher/notify.rs) |
| `MdnsAdapter` | `PresenceInterface` | [`infra/network/mdns.rs`](../app/src/infra/network/mdns.rs) |
| `TcpAdapter` | `TransportInterface` | [`infra/network/tcp/`](../app/src/infra/network/tcp/) |
| `SqliteDb` | `PersistenceInterface` | [`infra/persistence/sqlite.rs`](../app/src/infra/persistence/sqlite.rs) |
| HTTP server | (GUI + API) | [`infra/http/`](../app/src/infra/http/) |

### Runtime wiring

`AppState` ([`application/state/app_state.rs`](../app/src/application/state/app_state.rs)) is an `Arc<AppState>` shared across all tasks.  It carries device IDs, the peer map, the sync-dir map, port numbers, `home_path`, the local IP, and the SSE broadcast channel.

`Synchronizer::run` joins four concurrent tasks via `tokio::select!`: transport service, presence service, file watcher, and HTTP server.

---

## Version Vectors and Conflict Resolution

> **Source:** [`app/src/domain/entry/version.rs`](../app/src/domain/entry/version.rs) · [`app/src/application/entry_manager.rs`](../app/src/application/entry_manager.rs)

### VersionVector

```rust
pub type VersionVector = HashMap<Uuid, u64>;
```

A `VersionVector` maps each device's persistent `local_id` (UUID) to a monotonically increasing counter.  The counter is bumped every time a device makes a local change to an entry.

### VersionCmp

Comparing two `EntryInfo` values yields one of four outcomes:

| Variant | Meaning |
|---------|---------|
| `Equal` | Same kind and same hash — nothing to do |
| `KeepSelf` | Local version strictly dominates remote; discard the remote entry |
| `KeepOther` | Remote version strictly dominates local; adopt the remote entry |
| `Conflict` | Concurrent edits on both sides — neither dominates; preserve both |

The comparison iterates over the union of all device keys in both vectors.  If local counters are strictly greater on every key → `KeepSelf`; strictly lower → `KeepOther`; mixed → `Conflict`.

### Conflict materialization

`Conflict` is not an error — it means both sides have valid but diverging histories.  The `EntryManager` resolves conflicts deterministically:

1. **Removed vs. live:** The live (non-removed) side always wins.  If both are removed the result is `Equal`.
2. **Both live — tiebreak:** The device with the **lower UUID** keeps its version.  The other device copies its local file to a conflict file and then accepts the winner's bytes.

**Conflict file naming:**

```
<stem>_CONFLICT_<unix_epoch_millis>_<device_uuid>_<random>.<ext>
```

Example: `report_CONFLICT_1716864000123_a1b2c3d4-e5f6-47g8-h9i0-j1k2l3m4n5o6_9f3c1ab7.md`

The copy is written with `create_new` (never truncating an existing file) and retried with a fresh random suffix on the rare name collision.  Millisecond resolution plus the random component means two conflicts for the same file within the same second from the same peer no longer collide, so the conflict-recovery path itself cannot lose data.  The device UUID keeps the copy unambiguously associated with the device that created it.

### Conflict-resolved-as-KeepSelf never merges the peer's axis

When `compare_and_resolve_conflict` sees a `Conflict` and `handle_conflict` returns `KeepSelf` (the local-id tiebreak made us the winner), the peer's axis is **not** merged into the local vector.  Merging would absorb a counter under an axis whose content we never integrated, causing our vector to dominate the peer's on the next exchange — and the peer would then silently overwrite its own edit with no conflict file anywhere.  Leaving our vector untouched lets the peer re-detect the conflict from its side and preserve its edit via the existing `KeepOther` conflict-file path.

### Durable tombstones

A local delete persists in the DB as a tombstone (the row's `deleted` flag is set, its `hash` cleared, and the local counter bumped) via `EntryManager::delete_and_update_entry`.  Accepted peer tombstones persist through `EntryManager::insert_peer_tombstone`, including when no local row exists yet, so a remote delete can become durable without fabricating a local delete counter.  Accepted peer tombstones share the same per-entry inflight lock as `commit_staged_transfer`: the receiver re-runs `handle_metadata` while holding that lock, then persists the tombstone and removes the disk path only if the fresh comparison still returns `KeepOther`.  This prevents an older Transfer paused after rename but before metadata persistence from overwriting a newer tombstone after the tombstone has removed the file.  Tombstones survive restart — `build_db` keeps any row whose `is_removed()` is true even when no file exists on disk — and propagate to peers via the handshake entry list, so a crash between delete and broadcast, or a late-joining peer, no longer lets a live copy resurrect from a peer that still has it.  A **live** row whose file is missing at startup is hard-deleted, so peers re-send the file on the next sync; a row whose path still exists on disk but was skipped by the scan (ignore rules, `.DS_Store`) is hard-deleted as well. Files deleted while Synche is stopped are re-synced from peers on the next start; durable offline deletes need folder identity and are planned for the protocol rewrite.  Local version counters are capped at `MAX_TRUSTED_COUNTER`; when a bump would cross the cap (a long-lived axis or restored history can approach it), every bump site treats it as exhaustion: the entry is skipped with a warning naming the path instead of tearing down the watcher or failing startup.  If a user recreates a tombstoned path locally, watcher/startup reconciliation clears `deleted`, updates the live `kind`/`hash`, and bumps the local counter so the resurrection is advertised as live metadata.

Tombstones are garbage-collected on a fixed retention window so the entry map — and every handshake payload — does not grow without bound over the life of an install.  The retention timestamp lives **only** in the persistence layer as a nullable `tombstoned_at` (Unix millis) column on the SQLite `entries` table; it is not added to `EntryInfo` or the wire format, so no construction site, serialization, or peer-compatibility path changes.  `SqliteDb::insert_or_replace_entry` is an `INSERT ... ON CONFLICT DO UPDATE` UPSERT (not `INSERT OR REPLACE`, which would delete the prior row and reset the stamp): a fresh tombstone is stamped `now`, a re-persisted tombstone preserves its original stamp via `COALESCE`, and a row going live clears it to `NULL`.  `migrate_tombstoned_at_column` adds the column idempotently and backfills existing tombstones with `now` so older deletes become GC-eligible from upgrade time rather than dropping immediately.  `EntryManager::gc_tombstones(retention)` computes `cutoff = now − retention` and runs `DELETE FROM entries WHERE deleted = 1 AND tombstoned_at IS NOT NULL AND tombstoned_at < cutoff`, driven by `Synchronizer::run_tombstone_gc` as a fifth `tokio::select!` arm (30-day retention, 6-hour sweep, first tick at startup; GC errors are logged and swallowed).  The tradeoff is the fixed window: a peer offline longer than the retention period could resurrect a deleted file, the same hazard durable tombstones guard against.  Ack-based GC (drop only once every known peer has seen the tombstone) remains a follow-up — there is no per-entry peer-ack tracking today.

### Deletion flag

Deleted entries are not removed from the metadata store.  Instead they are marked as tombstones via an explicit `deleted: bool` field on `EntryInfo` (`EntryInfo::mark_removed` sets the flag and clears `hash`).  The row is kept so the version vector keeps propagating the deletion to peers that missed it.  Keeping runtime delete state in its own field, rather than overloading the `hash` content namespace with a sentinel, means a deletion can never collide with or be mistaken for a content hash.  The `deleted` column is persisted in SQLite; older databases encoded tombstones with a 32-zero `hash` sentinel, and a migration in `SqliteDb::new` (`migrate_deleted_column`) adds the column, promotes those legacy sentinel rows to `deleted = 1`, and clears their `hash`.  Promotion and hash clearing run even when the column already exists, so startup can complete a partially-applied migration after a crash.  `EntryInfo` deserialization treats a missing `deleted` field as `false` (`#[serde(default)]`) so older payloads decode as live entries, and outbound `EntryInfo` serialization emits the legacy sentinel hash for tombstones alongside `deleted = true` so mixed-version peers still receive deletes.  That serialization rule must not mutate the runtime/persisted `hash`, which remains `None` for tombstones.

### Merging peer version vectors

When a peer report arrives, the peer's **whole version vector** is the comparison input and is merged pointwise-max into the local vector (`max(local[axis], peer[axis])` per axis), so transitive knowledge about third devices converges instead of making the next ping-pong edit look like a conflict or a stale loss. Any counter at or above the poison band `MAX_TRUSTED_COUNTER - OWN_AXIS_HEADROOM` (`u64::MAX / 2` minus `2^32`, on any axis) is treated as poisoned: the entry is rejected (warn-and-drop) before comparison or persistence — a forged third-party claim in the band would otherwise freeze that axis, since honest edits from its real owner would be rejected as dominated everywhere. On a raw `Conflict` resolved as `KeepSelf` nothing is merged — absorbing axes whose content was never integrated would let our vector dominate the peer and silently overwrite its edit on the next exchange.  Until both peers run these rules, mixed-version pairs still produce spurious conflict copies on the older side, with no data loss.

The same rule applies on the first-sight Transfer / directory-create / tombstone path: `TransportReceiver::handle_transfer`, `create_received_dir`, and accepted peer tombstones go through `EntryManager::insert_peer_entry` / `insert_peer_tombstone`, which reject poisoned counters and merge pointwise-max before persisting. The band covers every axis, so a device that lost its counter state cannot be talked to the cap where honest peers would start rejecting its genuine edits, and a forged claim cannot freeze a third-party axis. Because local rows can lose their own axis history (unshared-then-reshared directories, tombstone GC, a restored `data.db`), a peer claiming a **higher counter on our own axis** with differing content is a reset claim the raw compare must not decide; the outcome splits by what the claim would destroy. Live vs live: the local side yields — `compare_and_resolve_conflict` returns `KeepOther` without merging or persisting (so a Request is enqueued), and `commit_staged_transfer` forces `Conflict` → `KeepOther` with the copy materialized — the local content becomes the single conflict copy, the peer's bytes take the path, and the pointwise-max merge persists a vector dominating both sides. Live vs tombstone: the live entry wins — our axis is raised to claim + 1 under the per-entry inflight lock, persisted, and `KeepSelf` returned, and our live Metadata is broadcast so the peer revives the file; a claim whose successor would land in the poison band is rejected instead. The raise and the revival broadcast happen only inside `apply_peer_tombstone` (both the handshake and metadata paths): `get_entries_to_request` routes a reset tombstone there without comparing or writing, and a poisoned or near-cap tombstone produces no broadcast; `reconcile_live_metadata` holds the same lock for its merge and broadcasts on `KeepSelf` only when the stored row dominates the peer's claimed vector (its gate covers sanitizer rejects and the conflict-tiebreak KeepSelf). Kind mismatch splits by which side owns the directory: a peer directory arriving over our file — we yield, and the displaced file is moved aside as a single conflict copy before `create_received_dir`'s `create_dir_all`; a peer file over a local directory is dropped and logged; the path stays divergent until one side changes it (proper kind-change handling is planned for the protocol rewrite), and `commit_staged_transfer` drops any transfer whose target is an existing directory. Per-entry receive errors — metadata handling, handshake entry decisions in `get_entries_to_request`, `get_handshake_data` (skips that handshake), and the local lookup in `handle_request` — are logged with the entry and skipped, never fatal. `TcpReceiver` also rejects or drain-and-drops poisoned `Transfer` frames before staging bytes, because the TCP adapter materializes file payloads before metadata persistence.  Before creating a staging file, TCP must also preclaim a matching pending request with `AppState::claim_pending_request_for_staging`; if staging or hash validation fails, it releases that claim because no application event will consume it.  Plain `insert_entry` is reserved for trusted local writes.

Local counter increments (`entry_modified`, `delete_and_update_entry`, `build_db`) use `checked_add` against `MAX_TRUSTED_COUNTER - OWN_AXIS_HEADROOM` and fail with the distinct `CounterExhausted` error instead of wrapping silently; every bump site skips only the affected entry (warn naming the path), `resolve_conflict` pre-checks with `ensure_bumpable` and the HTTP handler maps it to 409, and `tombstone_dir_descendants` hard-deletes exhausted rows instead of broadcasting them.  The cap sits at the poison band boundary, so an honest device never publishes a counter honest peers would reject.  If this device keeps editing after a database restore and its counter overtakes a peer's claim before they talk, the peer can accept the newer edit over its pre-restore content without a copy; a per-device monotonic counter (planned) removes this class.

---

## TCP Wire Format

> **Source:** [`app/src/infra/network/tcp/`](../app/src/infra/network/tcp/)

Every peer-to-peer message uses the same framing.  The sender opens a fresh TCP connection for each message.

### Frame layout

```
Bytes  0–15   Source device UUID (16 raw bytes, big-endian UUID representation)
Byte   16     Kind tag (1 byte, see table below)
Bytes  17–20  Payload length L (u32 big-endian)
Bytes  21–    JSON payload (L bytes)

--- Transfer frames only ---
Bytes  21+L – 21+L+7   File size S (u64 big-endian)
Bytes  21+L+8 –        Raw file data (exactly S bytes, streamed in 1 MiB chunks)
```

### Kind tags

| Value | Variant | Payload type |
|-------|---------|--------------|
| `1` | `HandshakeSyn` | `HandshakeData` (JSON) |
| `2` | `HandshakeAck` | `HandshakeData` (JSON) |
| `3` | `Metadata` | `EntryInfo` (JSON) |
| `4` | `Request` | `EntryInfo` (JSON) |
| `5` | `Transfer` | `EntryInfo` (JSON) + raw file bytes |

The discriminants are part of the wire format — changing them would break compatibility with older peers.

### Handshake flow

When a peer is first discovered via mDNS, the local device opens a TCP connection and sends a `HandshakeSyn`.  The peer replies with a `HandshakeAck` on a new outbound connection.  Both messages carry a `HandshakeData` payload:

```json
{
  "hostname": "laptop",
  "instance_id": "<per-process UUID>",
  "sync_dirs": [{ "name": "Photos" }],
  "entries": {
    "Photos/vacation.jpg": { "name": "Photos/vacation.jpg", "kind": "File", "hash": "abc123...", "version": { "<uuid>": 3 } }
  }
}
```

After the handshake, each side compares the received entry map against its own and requests any entries where the peer's version dominates.

### Metadata and Request messages

Both use the short frame (no file bytes):

- **Metadata** — unidirectional announcement of an `EntryInfo` change, broadcast to all peers after any local file event.
- **Request** — asks the target peer to send a `Transfer` for the named entry.

### Chunked file transfer

`Transfer` frames stream file bytes in **1 MiB chunks** (constant `TRANSFER_CHUNK_SIZE = 1024 * 1024`) with a streaming SHA-256 computed over the bytes actually sent.  The maximum supported transfer size is **16 GiB** (`MAX_TRANSFER_SIZE = 16 * 1024 * 1024 * 1024`).

If the source file shrinks during streaming the remaining bytes are zero-padded so the wire size matches the advertised `S`.  The hash will diverge and the receiver rejects the transfer by hash mismatch.

### Inbound Transfer staging lifecycle

The TCP adapter writes verified `Transfer` bytes to a per-transfer staging directory in the OS temp dir (`/tmp/synche-<uuid>/...`) but does **not** rename them into `home_path`.  After path/sync-dir/counter validation, it first consumes the matching pending request into a one-shot staging claim.  If no live request exists, TCP drains the advertised payload and returns a `Transfer` event with no staging bytes for the application to reject.  For solicited transfers, it hands a `StagedTransfer` RAII guard up to the application layer through `TransportEvent::staging`.  `TransportReceiver::handle_transfer` then runs the four pre-commit checks:

1. The `.git/` and configured-sync-dir guards (already enforced pre-stage at the TCP layer; re-checked here as defense in depth).
2. The Transfer must match an outstanding `Request` we registered via `AppState::register_pending_request`.  For TCP, `AppState::take_pending_request` consumes the pre-stage claim; for in-memory transports, it may consume the live pending request directly.  Unsolicited transfers are dropped before any DB write.
3. The local entry's `EntryInfo::compare` against the sanitized peer view must be `Equal`, `KeepOther`, or `Conflict→KeepOther`.  A `KeepSelf` outcome (the local row dominates or wins the conflict tiebreak) drops the staged bytes.
4. A per-entry mutex from `AppState::acquire_inflight_lock` serializes the compare → rename → persist commit so two concurrent transfers of the same path cannot interleave.  Accepted peer tombstones for that path use the same mutex before revalidating and applying the delete.

Only after all four checks pass does `EntryManager::commit_staged_transfer` atomically rename staging → home and then persist sanitized peer metadata.  Metadata is deliberately written after the final target file is replaced, avoiding a DB-new/disk-old crash state; if metadata persistence fails after the move, startup/watch reconciliation can recover from disk-new/DB-old.  On failure paths before the move, the `StagedTransfer` guard drops and synchronously `remove_dir_all`s the staging directory.  Commit errors are converted into `EntrySyncFailed` events and do not terminate the transport receiver.  This eliminates the pre-fix race where a stale Transfer could overwrite a newer local edit before the application layer ever saw it.

### Inbound payload size caps

Each variable-length JSON frame has a hard upper bound that is enforced **before** allocating the receive buffer, so a peer that advertises a multi-gigabyte length cannot force an oversized allocation:

| Constant | Value | Applies to |
|----------|-------|-----------|
| `MAX_HANDSHAKE_JSON_SIZE` | 8 MiB | `HandshakeSyn` / `HandshakeAck` JSON |
| `MAX_ENTRY_JSON_SIZE` | 64 KiB | `EntryInfo` JSON in `Metadata` / `Request` / `Transfer` |
| `MAX_TRANSFER_SIZE` | 16 GiB | The raw file bytes following a `Transfer` header |

Oversized frames are rejected with a `TransportError`; the adapter logs and skips them, the synchronizer keeps running.

### Inbound entry scoping

Every inbound entry boundary applies two co-located filters before any DB mutation or disk write:

1. The path component check `is_git_path` (`.git/` is always excluded).
2. The configured-sync-dir check `AppState::contains_sync_dir(entry.get_sync_dir())`.

This applies in `TransportReceiver::handle_metadata`, `handle_request`, and `handle_transfer`, mirroring the check already in `get_entries_to_request` and `build_db`.  For `Transfer` frames, `TcpReceiver` applies the configured-sync-dir check before staging or finalizing bytes, because application-layer handling happens after the adapter decodes the frame.  A peer cannot push or pull entries that resolve to a sync directory the local user has not opted in to.

`RelativePath::starts_with_dir` is used everywhere a "is path under directory X" check is needed, including `AppState::is_under_sync_dir`, so a configured directory `foo` never matches a sibling path like `foobar/file.txt`.

### Peer identity (deferred)

The `source_id` field on the wire frame is currently **trusted as advertised** — there is no cryptographic identity behind it. Until identity lands, version-vector axes from peers are trusted up to the poison band.  Mutual TLS with per-device certificates (or a Noise IK handshake) is a separate follow-up; until that lands, treat Synche as safe to run on a trusted LAN only.

### Error handling

Errors that occur **after** a connection is accepted (corrupt payload, truncated stream, malformed JSON) are logged and skipped — they do not stop the synchronizer; per-entry receive errors — metadata handling, handshake entry decisions in `get_entries_to_request`, `get_handshake_data` (skips that handshake), and the local lookup in `handle_request` — are likewise logged with the entry and skipped.  Listener bind and accept failures remain fatal.

---

## `home_path` Change → Restart Sentinel Contract

> **Source:** [`app/src/application/sync.rs`](../app/src/application/sync.rs)

Changing `home_path` via [`POST /api/set-home-path`](API.md#post-apiset-home-path) writes the new value to `config.toml` and then signals the synchronizer to rebuild by propagating a sentinel `io::Error`:

```
HOME_PATH_CHANGED:<old_path>:<new_path>
```

### Live activity events

The transport receiver broadcasts per-entry SSE events as files move across the network:

- `EntrySyncStarted` is emitted from `TransportReceiver` at both points where this device enqueues a `Request` (handshake catch-up and the `KeepOther` branch of `handle_metadata`).
- `EntrySyncCompleted` is emitted after `handle_transfer` commits staged bytes and metadata.
- `EntrySyncFailed` is emitted from `TcpReceiver::read_transfer` once the entry header has been parsed for corrupt solicited transfers; the original `TransportError` is still propagated up so the receive loop logs and skips it as a bad peer message.
- `EntrySyncFailed` is also emitted from `TransportReceiver::handle_transfer` when a transfer is unsolicited, lacks staged bytes, loses the local compare, or fails during the commit step.

The GUI renders these into a per-directory activity strip with a rolling history of recent completed/failed entries.  See [API.md](API.md#server-sent-events) for the wire schemas.

### Restart flow

1. The API handler calls `AppState::set_home_path_in_config()`, which writes the config and returns the sentinel error.
2. The sentinel bubbles up through `Synchronizer::_run()` and is caught by `Synchronizer::run()`.
3. Before returning the error, `run()` broadcasts a `ServerRestart` SSE event (allowing the GUI to reconnect) and then shuts down the current synchronizer instance.
4. `run_default_with_restart()` receives the sentinel, logs the path change, and re-enters the loop to build a new `Synchronizer` with the updated configuration.
5. The OS process is **not** restarted — only the in-process synchronizer is rebuilt.

### Parsing

The sentinel is parsed with `split_once(':')` so that colons in the new path (e.g. Windows drive letters like `C:\Users\...`) are preserved correctly.

### Contract

Any code that touches the shutdown or restart path **must not** swallow, modify, or re-wrap this sentinel error.  Only `run_default_with_restart` may consume it.

---

## mDNS Peer Discovery

> **Source:** [`app/src/infra/network/mdns.rs`](../app/src/infra/network/mdns.rs)

Synche uses multicast DNS (mDNS) for zero-configuration peer discovery on the local network.

### Service type

```
_synche._udp.local.
```

### Service advertisement

Each device registers itself as:

```
<local_id>._synche._udp.local.
```

where `<local_id>` is the persistent device UUID.  The registration includes:

- **Host:** `<hostname>.local.`
- **Address:** local IPv4 address (IPv6 is disabled)
- **Port:** presence port (default **42881**)
- **TXT property `instance_id`:** a per-process UUID generated fresh on each startup

### Peer discovery loop

The `MdnsAdapter` browses for `_synche._udp.local.` records and converts `ServiceEvent`s into `PresenceEvent`s:

| `ServiceEvent` | `PresenceEvent` |
|----------------|-----------------|
| `ServiceResolved` | `Ping { id, addr, instance_id }` |
| `ServiceRemoved` | `Leave { id }` |

Loopback addresses and the device's own `local_id` are filtered out.

### Restart detection

Because `instance_id` changes on every process start, a peer that re-advertises with a different `instance_id` is treated as a fresh connection.  This ensures that a peer's handshake is repeated after it restarts even if its `local_id` (and therefore its mDNS service name) stays the same.
