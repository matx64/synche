# HTTP API Reference

Synche exposes a small HTTP API for managing sync directories and streaming real-time events to the GUI.  The server runs on port **42880** by default (configurable in `AppState`) and binds **`127.0.0.1`** — the GUI and API are reachable from the local machine only.  A different bind address can be set with the `--http-bind <ip>` CLI flag or an `[http] bind = "<ip>"` block in `config.toml` (CLI takes precedence over config); binding a non-loopback address exposes an **unauthenticated** API to the network and is logged as a warning.

All requests use query parameters — there are no JSON request bodies.  Responses carry only an HTTP status code; error details are emitted to the server log.

Every response from the server (GUI, API, SSE, static assets) carries an `X-Synche-Version` header set to the running crate version (e.g. `X-Synche-Version: 0.0.4-alpha`).  This lets scripted health checks read the version without parsing a JSON body.

## Request guard

Every request passes through a guard middleware that answers `403 Forbidden` when:

- The `Host` header is not an allowed host. Allowed hosts are `localhost`, `127.0.0.1`, and `[::1]` at the server port, plus the configured bind address when it is a specific one. When the server binds an unspecified address (`0.0.0.0`/`::`), any IP-literal host (dotted IPv4 or bracketed IPv6) at the server port is accepted — including VPN, Tailscale, or DHCP addresses that appear after startup. IPv6 hosts are written in bracketed form (e.g. `[::1]:42880`). This blocks DNS-rebinding attacks: only literal IP hosts are accepted, so local hostnames (e.g. `machine.local` or MagicDNS names) stay rejected. A `Host` header without a port counts as port 80 and only matches a server actually running on port 80.
- The method is state-changing (anything other than `GET`/`HEAD`/`OPTIONS`) and the request has no `Origin` header (or `Referer`, when `Origin` is absent) whose scheme + host + port matches an allowed host at the server port. A portless origin means the scheme default port (80 for http, 443 for https), so it only matches a server actually running on that port. Browsers attach `Origin` to POST `fetch`es, so the GUI's own requests pass; scripted `curl` calls must add the header, e.g. `curl -X POST -H 'Origin: http://127.0.0.1:42880' ...`.

Every response also carries `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`, and `Content-Security-Policy: frame-ancestors 'none'`.

> **Source:** [`app/src/infra/http/api.rs`](../app/src/infra/http/api.rs) · [`app/src/domain/sse.rs`](../app/src/domain/sse.rs)

---

## Endpoints

### `GET /api/events` — Server-Sent Events stream

Streams [`ServerEvent`](#server-sent-events) objects to the client as newline-delimited JSON using the SSE protocol.  The GUI subscribes to this endpoint on load and uses it to update its peer list and sync-directory list in real time.

| | |
|---|---|
| **Method** | `GET` |
| **Query params** | none |
| **Content-Type** | `text/event-stream` |
| **Status** | `200 OK` (stream never ends until the server restarts or the broadcast channel closes) |

**Behaviour:**

- Each event is serialized with `serde_json` and delivered as `data: <json>\n\n`.
- The broadcast channel has a capacity of **100 events**.  If a client falls behind, it is warned in the log and continues receiving subsequent messages (intermediate events are skipped).
- When the broadcast channel closes (e.g. after a clean shutdown), the stream ends.
- A `ServerRestart` event is sent before any in-process restart so the client knows to reconnect.

---

### `GET /api/info` — Runtime identity

Returns a small JSON document describing the running instance.  Useful for monitoring scripts, CLI tooling, and version-aware clients.

| | |
|---|---|
| **Method** | `GET` |
| **Query params** | none |
| **Content-Type** | `application/json` |
| **Status** | `200 OK` |

**Response body:**

```json
{
  "version": "0.0.4-alpha",
  "device_id": "550e8400-e29b-41d4-a716-446655440000",
  "instance_id": "7b3f9c1a-2d4e-4f5a-b6c7-d8e9f0a1b2c3",
  "hostname": "mymachine"
}
```

| Field | Type | Description |
|-------|------|-------------|
| `version` | string | Crate version compiled into the binary (`CARGO_PKG_VERSION`) |
| `device_id` | UUID string | Persistent device identifier (`local_id`) |
| `instance_id` | UUID string | Regenerated on every process start |
| `hostname` | string | Local machine hostname (`.local` suffix stripped) |

---

### `POST /api/add-sync-dir` — Add a sync directory

Appends a directory to the sync configuration.

| | |
|---|---|
| **Method** | `POST` |
| **Query params** | `name` — directory name relative to `home_path` (leading/trailing whitespace is trimmed) |
| **Request body** | none |

| Status | Meaning |
|--------|---------|
| `201 Created` | Directory was added successfully |
| `409 Conflict` | Directory is already present in the configuration |
| `500 Internal Server Error` | Unexpected I/O error writing `config.toml` |

**Example:**

```
POST /api/add-sync-dir?name=Photos
```

---

### `POST /api/remove-sync-dir` — Remove a sync directory

Removes a directory from the sync configuration.  The operation is idempotent — removing a directory that does not exist in the config returns `200 OK`.

| | |
|---|---|
| **Method** | `POST` |
| **Query params** | `name` — directory name relative to `home_path` (leading/trailing whitespace is trimmed) |
| **Request body** | none |

| Status | Meaning |
|--------|---------|
| `200 OK` | Directory removed (or was not present) |
| `500 Internal Server Error` | Unexpected I/O error writing `config.toml` |

**Example:**

```
POST /api/remove-sync-dir?name=Archive
```

---

### `POST /api/set-home-path` — Change the home directory

Updates the root directory used as the base for all sync paths.  If the directory does not yet exist it (and any missing parents) is created.  Changing this value triggers an in-process restart of the synchronizer — see the [restart sentinel contract](ARCHITECTURE.md#home_path-change--restart-sentinel-contract) for details.

| | |
|---|---|
| **Method** | `POST` |
| **Query params** | `path` — absolute filesystem path |
| **Request body** | none |

| Status | Meaning |
|--------|---------|
| `200 OK` | Home path updated and written to `config.toml` |
| `400 Bad Request` | `path` exists but is a file rather than a directory |
| `500 Internal Server Error` | Other I/O error (e.g. permission denied) |

**Example:**

```
POST /api/set-home-path?path=/home/user/synced-data
```

---

### `GET /api/conflicts` — List conflict copies

Returns the current conflict copies (files named `<stem>_CONFLICT_<ms>_<device>_<rand>.<ext>`) grouped by sync directory, for the GUI's Conflicts section.

| | |
|---|---|
| **Method** | `GET` |
| **Query params** | none |
| **Response** | `application/json` |

```json
{
  "conflicts": [
    {
      "dir": "Photos",
      "items": [
        {
          "conflict_path": "Photos/img_CONFLICT_1717000000000_550e8400-e29b-41d4-a716-446655440000_a1b2c3d4.jpg",
          "original_path": "Photos/img.jpg",
          "abs_path": "/home/user/synced-data/Photos/img_CONFLICT_1717000000000_550e8400-e29b-41d4-a716-446655440000_a1b2c3d4.jpg"
        }
      ]
    }
  ]
}
```

| Status | Meaning |
|--------|---------|
| `200 OK` | Conflict list returned (the array is empty when there are none) |
| `500 Internal Server Error` | Unexpected error reading entry metadata |

---

### `POST /api/resolve-conflict` — Resolve a conflict copy

Resolves a single conflict copy and propagates the result to peers. `keep-mine` deletes the conflict copy and keeps the file at the original path; `keep-theirs` overwrites the original with the conflict copy's contents and then deletes the copy. Both paths go through `EntryManager` so version vectors stay correct.

| | |
|---|---|
| **Method** | `POST` |
| **Query params** | `path` — relative path of the conflict copy; `action` — `keep-mine` or `keep-theirs` |
| **Request body** | none |

| Status | Meaning |
|--------|---------|
| `200 OK` | Conflict resolved and the new metadata broadcast to peers |
| `400 Bad Request` | Unknown `action`, or `path` is not a conflict copy / not under a configured sync dir |
| `404 Not Found` | The conflict copy is already resolved (no live entry) |
| `500 Internal Server Error` | Unexpected I/O error applying the resolution |

**Example:**

```
POST /api/resolve-conflict?path=Photos/img_CONFLICT_1717000000000_550e8400-e29b-41d4-a716-446655440000_a1b2c3d4.jpg&action=keep-theirs
```

---

## GUI routes

These routes are served by the same HTTP server but are not part of the JSON API.

### `GET /` — Web GUI

Renders the Synche single-page UI as an HTML page.  The template receives the current application state as template variables:

| Variable | Type | Description |
|----------|------|-------------|
| `dirs` | list of strings | Currently configured sync directory names |
| `hostname` | string | Local machine hostname |
| `local_id` | UUID string | Persistent device identifier |
| `peers` | list of peer objects | Currently connected peers |
| `local_ip` | IP address string | Local network IP address |
| `home_path` | string | Absolute path of the current home directory |
| `version` | string | Crate version compiled into the binary (`CARGO_PKG_VERSION`) |

| Status | Meaning |
|--------|---------|
| `200 OK` | Page rendered successfully |
| `500 Internal Server Error` | Template rendering failed |

### `GET /static/*` — Static assets

Serves the CSS, JavaScript, fonts, and brand assets embedded in the binary (from `gui/static/` at build time).  Returns `404 Not Found` if the requested file does not exist.  The binary is self-contained and can run from any working directory; responses use `Cache-Control: no-cache` and carry an `ETag` derived from the asset hash, so requests with a matching `If-None-Match` get `304 Not Modified`.

The GUI surfaces non-success `/api/*` responses with a reusable inline/toast error path.  The message includes the HTTP status and a short reason; network failures use a generic "Could not reach Synche." message.

---

## Server-Sent Events

All events are JSON-serialized variants of the `ServerEvent` enum ([`app/src/domain/sse.rs`](../app/src/domain/sse.rs)).

### `PeerConnected`

A new peer was discovered on the network, or an existing peer reconnected.

```json
{
  "PeerConnected": {
    "id": "550e8400-e29b-41d4-a716-446655440000",
    "addr": "192.168.1.42",
    "hostname": "laptop",
    "instance_id": "7b3f9c1a-2d4e-4f5a-b6c7-d8e9f0a1b2c3",
    "last_seen": 1748390400,
    "sync_dirs": ["Documents", "Photos"]
  }
}
```

| Field | Type | Description |
|-------|------|-------------|
| `id` | UUID string | Persistent device identifier (`local_id`) |
| `addr` | IP address string | IPv4 address of the peer |
| `hostname` | string | Peer hostname (`.local` suffix stripped) |
| `instance_id` | UUID string | Regenerated on every process start; a change signals a peer restart |
| `last_seen` | integer | UNIX timestamp (seconds) of the peer's most recent presence announcement |
| `sync_dirs` | array of strings | Names of the sync directories this peer is sharing (relative to its home path) |

### `PeerDisconnected`

A peer timed out or was explicitly evicted.

```json
{
  "PeerDisconnected": "550e8400-e29b-41d4-a716-446655440000"
}
```

The inner value is the UUID (`local_id`) of the disconnected peer.

### `SyncDirectoryAdded`

A sync directory was added to the local configuration.

```json
{
  "SyncDirectoryAdded": "Photos"
}
```

The inner value is the directory name relative to `home_path`.

### `SyncDirectoryRemoved`

A sync directory was removed from the local configuration.

```json
{
  "SyncDirectoryRemoved": "Archive"
}
```

The inner value is the directory name relative to `home_path`.

### `EntrySyncStarted`

This device has begun receiving an entry from a peer.  Emitted on every file the receiver enqueues a `Request` for (both during the handshake catch-up and when later metadata announces a newer version).

```json
{
  "EntrySyncStarted": {
    "dir": "Photos",
    "relative_path": "Photos/2024/trip.jpg",
    "peer": "550e8400-e29b-41d4-a716-446655440000"
  }
}
```

| Field | Type | Description |
|-------|------|-------------|
| `dir` | `RelativePath` | Top-level sync directory the entry belongs to |
| `relative_path` | `RelativePath` | Full path of the entry inside `home_path` |
| `peer` | UUID string | Peer (`local_id`) the entry is being received from |

### `EntrySyncCompleted`

The entry finished transferring and the receiver wrote the file and persisted its metadata.

```json
{
  "EntrySyncCompleted": {
    "dir": "Photos",
    "relative_path": "Photos/2024/trip.jpg",
    "peer": "550e8400-e29b-41d4-a716-446655440000"
  }
}
```

Field semantics match `EntrySyncStarted`.

### `EntrySyncFailed`

A transfer was aborted mid-flight (hash mismatch, oversized payload, I/O error, or staging-finalise failure).  The peer is not evicted — the receive loop continues.

```json
{
  "EntrySyncFailed": {
    "dir": "Photos",
    "relative_path": "Photos/2024/trip.jpg",
    "peer": "550e8400-e29b-41d4-a716-446655440000",
    "reason": "Hash mismatch: data corruption detected"
  }
}
```

| Field | Type | Description |
|-------|------|-------------|
| `dir` | `RelativePath` | Top-level sync directory the entry belongs to |
| `relative_path` | `RelativePath` | Full path of the entry inside `home_path` |
| `peer` | UUID string | Peer (`local_id`) the failed transfer originated from |
| `reason` | string | Human-readable failure reason |

### `ConflictDetected`

A conflict copy appeared — either created locally when concurrent edits were reconciled, or received from a peer.  The GUI refreshes its Conflicts section (`GET /api/conflicts`) on this event.

```json
{
  "ConflictDetected": {
    "dir": "Photos",
    "conflict_path": "Photos/img_CONFLICT_1717000000000_550e8400-e29b-41d4-a716-446655440000_a1b2c3d4.jpg",
    "original_path": "Photos/img.jpg"
  }
}
```

| Field | Type | Description |
|-------|------|-------------|
| `dir` | `RelativePath` | Top-level sync directory the conflict belongs to |
| `conflict_path` | `RelativePath` | Path of the `_CONFLICT_` copy |
| `original_path` | `RelativePath` | Path of the original entry the copy diverged from |

### `ConflictResolved`

A conflict copy was removed — via `POST /api/resolve-conflict`, a manual delete, or a peer's tombstone.  The GUI drops it from the Conflicts section.

```json
{
  "ConflictResolved": {
    "dir": "Photos",
    "conflict_path": "Photos/img_CONFLICT_1717000000000_550e8400-e29b-41d4-a716-446655440000_a1b2c3d4.jpg"
  }
}
```

| Field | Type | Description |
|-------|------|-------------|
| `dir` | `RelativePath` | Top-level sync directory the conflict belonged to |
| `conflict_path` | `RelativePath` | Path of the removed `_CONFLICT_` copy |

### `ServerRestart`

The server is about to perform an in-process restart (e.g. after a `home_path` change).  Clients should reconnect to `/api/events` after receiving this event.

```json
{
  "ServerRestart": null
}
```

---

## Data types

### `RelativePath`

A string path relative to `home_path`.  Always uses forward slashes `/` as separators regardless of the host OS.  Validated to exclude absolute paths, `..` traversal components, empty strings, and backslash-separated paths received from peers.

### `config.toml` format

The persistent configuration written by the API endpoints:

```toml
home_path = "/path/to/sync/home"

[[directory]]
name = "Photos"

[[directory]]
name = "Documents"
```

---

## Route summary

| Route | Method | Query params | Status codes |
|-------|--------|--------------|-------------|
| `/api/events` | GET | — | 200 (SSE stream) |
| `/api/info` | GET | — | 200 |
| `/api/add-sync-dir` | POST | `name` | 201, 409, 500 |
| `/api/remove-sync-dir` | POST | `name` | 200, 500 |
| `/api/set-home-path` | POST | `path` | 200, 400, 500 |
| `/api/conflicts` | GET | — | 200, 500 |
| `/api/resolve-conflict` | POST | `path`, `action` | 200, 400, 404, 500 |
| `/` | GET | — | 200, 500 |
| `/static/*` | GET | — | 200, 404 |
