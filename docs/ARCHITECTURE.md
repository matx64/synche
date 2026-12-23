# Architecture Guide

Synche is peer-to-peer sync for your folders and git repos. Devices find each other over LAN (mDNS), Tailscale, or static addresses, connect over QUIC (iroh) with mutual TLS pinned to device keys, and keep folders equal by exchanging content-addressed file indexes. The full behavioral spec is [`docs/design/0001-core-v1.md`](design/0001-core-v1.md); this page is the map.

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
│                      git remote names, repos seen here, HEAD stamps, deleted branch names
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

Folder actors own their folder's disk and store rows. Sessions, the HTTP layer, and file serving only read from them. Remote batches enter an actor through its mailbox; local changes enter through coalesced watcher hints; the pull worker fetches missing content from peers. Conflicts materialize as `<stem>_CONFLICT_<ms>_<device-short>_<hash8>.<ext>` copies (`hash8` is the first eight hex characters of the losing content's hash) — the system never overwrites a losing edit.

## Git repositories

Nothing under a `.git` directory, and no `.git` file, is ever file-synced; the name matches in any letter case, through the Unicode case-fold aliases of ASCII letters and through the code points HFS+ ignores, as does `.synche/` at the folder root. A directory with a `.git` directory is an ordinary repo: its working tree syncs. A linked worktree whose `.git` file resolves into that repo's own `.git/worktrees/<name>` under the same folder root is not a boundary: its working tree syncs through the file engine and the worktree is announced to peers, which create it with `git worktree add --relative-paths --no-checkout`; file rows under an announced path are held back until the worktree exists there (30 s), after which the files arrive first if they have to and the link is repaired from a temporary worktree. When a peer stops announcing a worktree, nothing happens in git here: the peer's file tombstones empty the directory through the file engine, ignored files stay, the worktree stays registered, and the repo view flags it "not announced by peers". A submodule inside a folder (a `.git` file pointing into `modules/`) and a worktree whose git directory lies outside the folder are boundaries this device does not sync; a separate git directory with no `worktrees/` or `modules/` component is an ordinary repository whose working tree syncs. Rows that synced before are frozen while the boundary stands. When it disappears (`git worktree remove` or `move`, `git submodule deinit`), the path rejoins sync as an un-ignored path does: a file now missing is a delete that reaches peers, and a concurrent peer edit still wins through the conflict policy. A worktree can be marked local-only per device (config `[[folder.local_worktree]]` or the API): its files never leave, it is not announced, and unmarking publishes it again. Bare repositories are excluded with a folder warning. At startup Synche probes for git 2.48 or newer; without it nothing is written under `.git`, the folder syncs files only and warns. A `.worktreeinclude` file (gitignore syntax) at a repository root lists gitignored paths that should still sync — `.env`, say: the file of the nearest enclosing repository applies, `.syncheignore`, config patterns and permanent exclusions still win, and adding one shrinks the ignore set, so it resets the folder's sync progress like any ignore-set shrink.

Objects and refs travel by `git fetch` over a git stream on the same `synche/1` connection ([design §15](design/0001-core-v1.md#15-git-model-phase-3)). Each device watches HEAD and refs and announces changes as `RepoState`. A peer whose tracking refs do not match the announcement runs `git fetch`, which reaches Synche through the `git-remote-synche` helper (the `synche` binary under another name) and a `0600` local socket; the other side answers with `git upload-pack` in protocol v0 (the `GIT_PROTOCOL` variable is never set for it), which advertises and serves only `HEAD` and branches (no stash, remote-tracking refs, notes or tags). Serving is read-only and limited to repos the scan found in folders shared with the asking device. A repo that only the peer has is created with `git init` once its directory exists here, then fetched. A repo whose `.git` was removed on this device is not created again; the folder warns until you recreate it. A fetch may run as long as it makes progress (60 s without any ends it), failed fetches back off up to 15 minutes, and Synche's own git commands run no hooks or fsmonitor programs. Tags are not fetched. A held `index.lock` shows up as a folder warning, and Synche never deletes it. The transport runs on Linux and macOS.

After a fetch, once no file needs are pending under the repo root (or 2 s after the fetch, whichever comes first), Synche follows the peer's refs. The HEAD decision is driven by a version stamp per repository — `(counter, device)` plus the stamped head position (a branch name, a detached oid or an unborn name, never a tip oid), persisted in the store's `git_stamps` table and carried on every announcement. One function, `observe_head`, owns stamping: it runs under the repo mutex at the announce read and at the start of every follow pass, both call sites feed it the same read they publish from, it bumps to `max(stored, highest heard) + 1` when the position moved — an unborn position stamps like any other unless the repository is fresh, and the counter stops one below `i64::MAX` so a bumped stamp always decodes; a stamp the store refuses skips the announcement and the follow's head section — and the announce read publishes a self-consistent `(head, stamp)` pair from one read, so a frame never pairs a stale head with a fresh stamp. A device adopts the announced stamp when it follows a peer head; an announcement that is not newer than the stored stamp is skipped, and because the pass stamps the current HEAD before the gate runs — absorbing the highest heard counter — a stale announcement can never outrank the local row, so a switch made around an announcement wins. Every move is a compare-and-swap against the value just read, so a user commit or branch switch that lands in between makes the move fail and the pass re-reads and re-decides. A branch the peer has advanced fast-forwards with `git update-ref`, and a synced linked worktree that has it checked out gets its own `git reset --mixed HEAD --`; a branch checked out in a worktree Synche does not sync (outside the folder, local-only, behind a boundary) is held back like `git fetch` would, with only its tracking ref updated and a folder note shown; a local commit the peer has not reached becomes the newest stamped state and wins; when both sides moved and neither is an ancestor of the other, nothing moves: only tracking refs update, the folder view lists branch, device and ahead/behind counts over the API and a `RepoStateChanged` SSE event, and Synche never merges, rebases or resets over a local commit — the user resolves on one device and the result fast-forwards the others. A checked-out branch gets `git reset --mixed HEAD` after the move, and only when Synche itself moved the head, adopted the peer's stamp or moved the checked-out branch this pass and the HEAD read after those moves resolves to a different commit than the pass started from (the index is per device and staged state is lost, the files are not); a branch switch on the peer moves HEAD with a compare-and-swap `symref-update` that never runs `git checkout` — the working tree belongs to the file engine — and a user switch made during the read wins; a detached peer HEAD moves `HEAD` itself with `--no-deref`, and a detached commit no local branch tip reaches is refused as divergence. Branch deletion never propagates: a branch deleted on the peer stays here. A branch name deleted on this device is recorded in the store's `git_deleted` table and the follow does not re-create it (a fresh unborn repository bootstraps from the peer's tips and ignores the record); deletions that happen while Synche is stopped are not recorded and the branch is recreated, accepted as recoverable; the record drops once the branch exists here again or no peer announces it any more, and a branch that returns on the peer is ordinary replication.

The folder view keeps this state visible: `GET /api/folders` carries a `repos[]` entry per repository — the head text, whether `git status` reports changes, per-device ahead/behind counts for the checked-out branch, diverged branches, and the worktrees with their state — and a `RepoStateChanged` SSE event fires whenever any of it changes.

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

The API is documented in [`docs/API.md`](API.md). Security posture: loopback bind by default, Host allowlist (DNS-rebinding), Origin guard (CSRF), a token-bought single-use ticket that sets an `HttpOnly` session cookie for mutating endpoints, security headers on every response. The GUI is a single page (`gui/index.html`) over the JSON API and SSE events, embedded in the binary. The shell is static HTML (head, sidebar, view containers and dialogs); every list renders client-side from the JSON API into hash-routed views (`#folders`, `#devices`, `#conflicts`, `#activity`, `#settings`; `#folders/<id>` and `#devices/<id>` open a detail pane, and a folder's repositories live in its detail), and SSE named events refetch the affected lists.

## Persistence

`<config dir>/config.toml` (settings, peers, revocations), `<data dir>/data.db` (SQLite, WAL + `synchronous=FULL`), `<data dir>/device.key` (0600), `<data dir>/api.token` (0600), `<data dir>/bin/git-remote-synche` (a link to the binary, used only by git commands Synche runs), logs under the state dir. All paths resolve through `SyncheDirs`; `--config-dir` relocates everything, which is what lets two instances run side-by-side on one host.
