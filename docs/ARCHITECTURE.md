# Architecture Guide

Synche is a peer-to-peer folder sync tool. Devices find each other over LAN (mDNS), Tailscale, or static addresses, connect over QUIC (iroh) with mutual TLS pinned to device keys, and keep folders equal by exchanging content-addressed file indexes. The full behavioral spec is [`docs/design/0001-core-v1.md`](design/0001-core-v1.md); this page is the map.

```
app/src/
├── main.rs / cli.rs   binary entry: CLI, logging, supervisor start, open / reset-identity
├── supervisor/        wiring: one task graph owning everything below
├── config/            config.toml via toml_edit (comments preserved), 0.0.x upgrade
├── identity/          device key, API token, TrustStore (pairing, vouches, revocation)
├── net/               iroh endpoint, postcard codec, sessions, file transfer, registry
├── discovery/         address book, dialer, LAN mDNS, Tailscale LocalAPI client
├── folder/            one actor per folder: scan, apply, author, pull, commit, marker,
│                      ignore, watch, serve, resets, pull worker
├── store/             SQLite (sqlx): files, needs, progress, replica records, sent progress,
│                      git remote names, repos seen here
├── git/               repo detection and boundaries, git version probe, git data transport
├── model/             FileInfo, Version vectors, replica records, hostile-peer rules
├── util/              paths (conflict names, z-base-32 ids), BLAKE3 hashing, dirs, logging
├── http/              axum server: Host/Origin guard, token gate, JSON API, SSE, GUI
└── sim/               in-memory link + two/three-node harness (test only)
```

## Runtime wiring

`supervisor::run` builds the graph once:

1. Load `config.toml`, load or create the device key and API token, open the store.
2. Build the address book, TrustStore, session registry, folder registry, pull worker, and the git service when git is 2.48 or newer.
3. Bind the iroh endpoint on the sync port (UDP/QUIC); register the LAN lookup when LAN discovery is on.
4. Feed static peer addresses, reload last-seen addresses, start the Tailscale bus session and the dialer.
5. Bind the HTTP listener, start the folder actors, the accept loop (inbound connections → sessions), the dialed-link loop, the SSE observer, and the signal watcher.
6. Run until a signal or a fatal error; shut down in reverse order and mark the store clean.

Folder actors own their folder's disk and store rows. Sessions, the HTTP layer, and file serving only read from them. Remote batches enter an actor through its mailbox; local changes enter through coalesced watcher hints; the pull worker fetches missing content from peers. Conflicts materialize as `<stem>_CONFLICT_<ms>_<device-short>_<rand>.<ext>` copies — the system never overwrites a losing edit.

## Git repositories

Nothing under a `.git` directory, and no `.git` file, is ever file-synced; the name matches in any letter case, through the Unicode case-fold aliases of ASCII letters and through the code points HFS+ ignores, as does `.synche/` at the folder root. A directory with a `.git` directory is an ordinary repo: its working tree syncs. A linked worktree or a submodule inside a folder (a `.git` file pointing into `worktrees/` or `modules/`) is a boundary that this device does not sync. Rows that synced before are frozen while the boundary stands. When it disappears (`git worktree remove` or `move`, `git submodule deinit`), the path rejoins sync as an un-ignored path does: a file now missing is a delete that reaches peers, and a concurrent peer edit still wins through the conflict policy. Bare repositories are excluded with a folder warning. At startup Synche probes for git 2.48 or newer; without it nothing is written under `.git` and `/api/info` carries a warning.

Objects and refs travel by `git fetch` over a git stream on the same `synche/1` connection ([design §15](design/0001-core-v1.md#15-git-model-phase-3)). Each device watches HEAD and refs and announces changes as `RepoState`. A peer whose `refs/remotes/<device name>/*` differ then runs `git fetch`, which reaches Synche through the `git-remote-synche` helper (the `synche` binary under another name) and a `0600` local socket; the other side answers with `git upload-pack`, which advertises and serves only `HEAD` and branches (no stash, remote-tracking refs, notes or tags). Serving is read-only and limited to repos the scan found in folders shared with the asking device. A repo that only the peer has is created with `git init` once its directory exists here, then fetched. A repo whose `.git` was removed on this device is not created again; the folder warns until you recreate it. A fetch may run as long as it makes progress (60 s without any ends it), failed fetches back off up to 15 minutes, and Synche's own git commands run no hooks or fsmonitor programs. Tags are not fetched, and worktrees are not synced. A held `index.lock` shows up as a folder warning, and Synche never deletes it. The transport runs on Linux and macOS.

After a fetch, once no file needs are pending under the repo root (or 2 s after the fetch, whichever comes first), Synche follows the peer's refs. Every decision is three-way against a per-peer base — the last branch tips and head both sides agreed on, persisted in the store's `git_agreed` table — so a peer announcing the same state twice is a no-op and a stale announcement cannot rewind an agreement. Every move is a compare-and-swap against the value just read, so a user commit or branch switch that lands in between makes the move fail and the next announcement re-decides. A branch the peer has advanced fast-forwards with `git update-ref` when the local tip is still at the base; a local commit ahead of the base becomes the new agreed tip once the peer catches up; when both sides moved and neither is an ancestor of the other, nothing moves: only tracking refs update, the folder view lists branch, device and ahead/behind counts over the API and a `RepoStateChanged` SSE event, and Synche never merges, rebases or resets over a local commit — the user resolves on one device and the result fast-forwards the others. A checked-out branch gets `git reset --mixed HEAD` after the move (the index is per device and staged state is lost, the files are not); a branch switch on the peer moves HEAD with a compare-and-swap `symref-update` that never runs `git checkout` — the working tree belongs to the file engine — and a user switch made during the read wins; a detached peer HEAD moves `HEAD` itself with `--no-deref`. A branch deleted on the peer goes away here; a branch deleted here stays deleted while the peer still announces it, and once the peer stops announcing it too the base row is dropped, so a branch that returns on the peer is ordinary replication. A head this device has actually sent to a peer and the peer has not confirmed cannot be followed again: the follow treats such an announcement as an echo of the local side and keeps the local head, with the sent heads persisted per peer in the store so reconnects and restarts cannot turn an old announcement into a false echo.

## Trust model

- A device is its ed25519 key; the `DeviceId` is the public key. Connections authenticate via TLS with the peer's certificate; there is no source id on the wire to forge.
- Devices pair explicitly (or accept an inbound pairing request from the GUI). A paired device can be vouched per folder, so a new device can join one folder without full-mesh pairing.
- Revocation removes trust everywhere: sessions close, shares drop, records stay (their history is still judged by the hostile-peer rules).
- A crash-looping process holds off authoring after start (exponential in unclean opens) and marks the store healthy after 10 clean minutes.

## Network paths

| Path | When | Notes |
|------|------|-------|
| LAN mDNS | same link | discovered automatically; lossy event stream, refreshed per dial cycle |
| Tailscale | same tailnet, same user | `Online` flags wake dials; auto-approve gates on whois |
| Static addresses | anywhere | configured per device in `config.toml` |
| Relay (`relays = "n0"` or custom) | NAT traversal fallback | inbound works; outbound dials wait for a known direct path or the peer dialing first |

The dialer probes when candidates are missing or a dial fails, classifies wrong-key answers, and backs off per device. The sync port defaults to 42882/UDP; HTTP to 42880/TCP on loopback.

## HTTP API and GUI

The API is documented in [`docs/API.md`](API.md). Security posture: loopback bind by default, Host allowlist (DNS-rebinding), Origin guard (CSRF), a token-bought single-use ticket that sets an `HttpOnly` session cookie for mutating endpoints, security headers on every response. The GUI is a single page (`gui/index.html`) over the JSON API and SSE events, embedded in the binary.

## Persistence

`<config dir>/config.toml` (settings, peers, revocations), `<data dir>/data.db` (SQLite, WAL + `synchronous=FULL`), `<data dir>/device.key` (0600), `<data dir>/api.token` (0600), `<data dir>/bin/git-remote-synche` (a link to the binary, used only by git commands Synche runs), logs under the state dir. All paths resolve through `SyncheDirs`; `--config-dir` relocates everything, which is what lets two instances run side-by-side on one host.
