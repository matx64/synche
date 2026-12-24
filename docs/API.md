# HTTP API Reference

Base URL: `http://127.0.0.1:42880` by default (`--http-port`, `[ports] http`, `--http-bind` change it; a non-loopback bind logs a warning — the API has no user accounts, the loopback bind and the token gate are the protection).

All bodies are JSON. Errors are `{"error": "<code>", "message": "<user-readable>"}` with a 4xx/5xx status.

## Authentication

Mutating endpoints (marked **token** below) answer `401` unless the request comes from the user Synche runs as, or carries a session cookie or the API token.

**Same user, same machine.** Synche asks the operating system which user owns the client side of the connection. When it is the user Synche runs as, the request is allowed with nothing else to do. The request must address the numeric address it connected to (`http://127.0.0.1:42880`, not `localhost`; opening `/` on `localhost` redirects) and must not come through a proxy that adds `Forwarded` or `X-Forwarded-For`. On Windows this is off when the GUI binds to `0.0.0.0` or `[::]`.

**Everyone else** (another device, another account on the machine) needs an `HttpOnly`, `SameSite=Strict` cookie named `synche_session_<http port>`. The cookie exists only after redeeming a ticket (below). Sessions live in memory only (at most 8, oldest evicted first; a restart signs every session out), and the port in the name keeps two instances on one machine from signing each other out:

1. `synche open` reads `<data dir>/api.token` (0600) and sends it as `X-Synche-Token` to `POST /api/ticket`.
2. The response carries a single-use ticket (valid 60 s, at most 4 live).
3. The browser POSTs the ticket to `/auth` (allowed from a `null`/absent origin — the local file — or a loopback origin; foreign origins get `403` even with a valid ticket).
4. `/auth` sets the cookie and redirects to `/` with `303`. `synche open --paste` prints a paste form URL and the ticket instead (TTY only).

A request with a valid `X-Synche-Token` header may skip the cookie (used by the CLI itself). Two mutating endpoints are deliberately not gated (design §16.1): `POST /api/folders` and `POST /api/folders/{id}/rescan` answer without the cookie or the token.

## Endpoints

| Method | Path | Token | Purpose |
|---|---|---|---|
| POST | `/api/ticket` | header | exchange the token for a single-use ticket |
| POST | `/api/ticket/status` | cookie or token | `{ticket}` → `{live}` |
| GET | `/auth` | | paste form for the `synche open --paste` fallback |
| POST | `/auth` | ticket | redeem the ticket, set the cookie, redirect to `/` |
| GET | `/api/info` | | version, device id (full + short), device name, `addr` (the local address this device uses for outgoing traffic, `null` when it has none), ports, `signed_in` (whether this request may use the **token** endpoints), `sign_in_command` (what to run on this device for a ticket, `null` when signed in), `git: {supported, version}` (`supported` means git 2.48 or newer; `version` is `null` when git was not found), warnings |
| GET | `/api/events` | | SSE stream (below) |
| GET | `/api/devices` | | trusted devices with connection state/path/errors, `awaiting_accept` (`true` while the other device has not accepted the pairing; `connected` is then `false`), `addr` (current or last known IP) and `last_seen` (epoch ms, both `null` when unknown), pending pairing requests, nearby untrusted devices |
| POST | `/api/devices` | yes | pair a device `{id, name?}` |
| POST | `/api/devices/{id}/accept` | yes | accept a pending pairing request |
| POST | `/api/devices/{id}/reject` | yes | reject a pending pairing request |
| DELETE | `/api/devices/{id}` | yes | revoke a device |
| GET | `/api/folders` | | folders (state, counts, shares, warnings) and pending folder offers. `pending` counts the files still to receive; `activity` holds this session's transfers, `{active, recent}`, each a list of `{direction, path, device, name, at}` (`direction` is `received` or `sent`; a received file moves to `recent` once it is on disk; `recent` keeps the last 50 per direction). With no other warning, `warning` carries git problems, for example `waiting for git lock in <repo>` or `git repository removed here, not recreated: <repo>` (`.` is the folder root). Each folder carries `repos[]`, one entry per git repository in the folder (`path` is `"."` for the folder root): `head` (branch name, `detached <short oid>`, or the unborn branch name), `dirty` (`true` when `git status` reports changes; `null` until the first read), `peers` (`[{device, name, ahead, behind}]` for devices the folder is shared with — ahead/behind of the checked-out branch against their tracking refs), `diverged` (`[{branch, device, name, ahead, behind}]`), and, when the repository has worktrees, `worktrees` (`[{path, state, head, note}]`; `state` is `synced`, `pending`, `local` or `outside`; `head` and `note` are omitted when absent; `note` is for example `not announced by peers`) |
| POST | `/api/folders` | | create a folder `{name}` → `201 {id}` |
| DELETE | `/api/folders/{id}` | yes | stop syncing; rows purged, no disk change |
| POST | `/api/folders/{id}/share` | yes | share with a paired device `{device}` |
| POST | `/api/folders/{id}/unshare` | yes | `{device}` |
| POST | `/api/folders/{id}/accept` | yes | accept an offered folder `{name, merge_existing?}`; `409 confirm_merge` when the target exists and `merge_existing` is not `true` |
| POST | `/api/folders/{id}/rescan` | | full rescan |
| POST | `/api/folders/{id}/adopt` | yes | re-adopt a paused folder |
| POST | `/api/folders/{id}/vouches/clear` | yes | clear the folder's vouches; answers `{removed}`; sharers rebuild on next handshake |
| PUT | `/api/folders/{id}/worktrees/local` | yes | mark a worktree local-only on this device, body `{path, local}`; answers `{folder, local}` |
| GET | `/api/folders/{id}/errors` | | per-item errors and failed needs |
| GET | `/api/conflicts` | | conflict copies `{folder_id, folder, copy_path, origin_path}` |
| POST | `/api/conflicts/resolve` | yes | `{folder_id, copy_path, action: "keep-mine" \| "keep-theirs"}` |
| GET | `/api/settings` | | home path (`home_text` shortens it with `~`), relays, LAN discovery, Tailscale auto-approve |
| PUT | `/api/settings` | yes | update any subset (`home_path`, `relays` — `"off"`, `"n0"` or a relay URL, `lan_discovery`, `tailscale_auto_approve`); answers `{restart_required}` (`true` when relays or LAN discovery changed); `home_path` reloads folders in place and must name an existing directory (`400` otherwise) |

Device ids are the full 52-character z-base-32 form; folder ids are lowercase hex (`{:x}`).

## SSE events (`GET /api/events`)

Named events; each `data` payload is JSON. The GUI refetches the affected list instead of diffing.

| Event | Payload |
|---|---|
| `DeviceConnected` / `DeviceDisconnected` | `{device, path?}` — path kind: `lan`, `tailscale`, `static`, `last-success` |
| `DeviceError` | `{device, error}` |
| `DeviceDiscovered` | `{device, name}` — an untrusted device appeared nearby; once per device until Synche restarts |
| `DevicesChanged` | `{}` — the answer of `GET /api/devices` changed |
| `PairingRequested` / `PairingResolved` | `{device, name, short}` / `{device}` |
| `FolderOffered` | `{folder, name, from}` |
| `FolderStateChanged` | `{folder, state, items, needs, errors, reason?, warning?}` |
| `FolderActivity` | `{folder, pulls, paths, pending}` — files being received, up to 5 of their paths, files still to receive; also sent when `activity` in `GET /api/folders` changes; at most one per second per folder |
| `ItemFailed` | `{folder, path, error}` |
| `ConflictDetected` / `ConflictResolved` | `{folder, copy_path, origin_path}` |
| `RepoStateChanged` | `{folder, repo, head, dirty, peers: [{device, name, ahead, behind}], diverged: [{branch, device, name, ahead, behind}], worktrees: [{path, head, state, note}]}` — repo is `"."` for the folder root; sent when a repository's divergences, worktrees or status view change |
| `SettingsChanged` | `{keys}` |

## Security headers and guard

Every response carries `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`, `Content-Security-Policy: frame-ancestors 'none'`, and `X-Synche-Version`. Every request must present a `Host` on the allowlist (loopback literals at the bound port, plus the configured bind); foreign Hosts get `403`. Non-GET/HEAD/OPTIONS requests additionally need a same-host `Origin`/`Referer` — unless a valid `X-Synche-Token` is present, or the request is `POST /api/ticket` / `POST /auth`, which authenticate by other means.
