# AGENTS.md

Update this file on every relevant change; new tests follow the Tests policy and the budget.

## Commands

The single Cargo workspace member is `app` (binary name `synche`).

- `cargo run -p synche` — run a debug build.
- `cargo build --release` — release build; binary at `target/release/synche`.
- `cargo test -p synche` — run all tests.
- `cargo test -p synche <name>` — run a single test by name substring.
- `cargo fmt` / `cargo clippy` — required to be clean before PRs; prefer `just fmt` / `just lint`.
- `just test` — full test gate (`cargo test -p synche --locked`); `just deny` — cargo-deny (advisories/licenses/bans/sources).
- `just e2e` — builds release and runs `scripts/e2e.sh` against two instances of one release binary (static peers over loopback): file sync, deletion, conflict, and git repository journeys. The e2e journeys are a shell script outside the test budget.
- `just ci` — the full gate: `fmt-check`, `lint`, `gui-check`, `test-budget`, `test`, `deny`. Run it before opening a PR.
- `just dev` — restarts `cargo run -p synche` on changes (needs `just` + `watchexec`).
- `packaging/install.sh [BINARY] [--uninstall]` — per-user install on Linux and macOS: without `BINARY` it downloads the latest release archive and verifies its SHA256. systemd user unit on Linux (`~/.config/systemd/user/synche.service`; binary only when there is no user session), LaunchAgent `dev.synche` on macOS (`~/Library/LaunchAgents/`), binary to `~/.local/bin/synche`; POSIX sh, idempotent, no sudo, never system paths. `packaging/install.ps1 [BINARY] [-Uninstall]` is the Windows counterpart: `%LOCALAPPDATA%\Programs\Synche`, user `PATH`, `HKCU` `Run` entry through `conhost --headless`; it must run on Windows PowerShell 5.1 and through `iex`.
- `just setup-hooks` — installs the git pre-commit hook (run once after cloning).

Running the binary serves the web GUI at `http://127.0.0.1:42880`. Defaults: HTTP `42880`, sync (UDP/QUIC) `42882` — `http::DEFAULT_HTTP_PORT`, `net::endpoint::DEFAULT_SYNC_PORT`. Ports resolve **CLI flag > `config.toml` > default** (`--http-port`, `--sync-port`, `--http-bind`).

Subcommands: `synche open [--paste]` (browser sign-in; paste fallback prints a ticket to a TTY only), `synche reset-identity` (move `device.key` aside while stopped).

## Pre-commit checklist (mandatory)

Run the gate after **every** change — no exceptions:

```sh
just ci
```

`fmt-check`, `lint` (`cargo clippy -p synche --all-targets --locked -- -D warnings`), `gui-check` (`node --check` on every GUI script; needs Node.js), `test-budget`, `test`, `deny` — all green, zero warnings, zero failures. If anything fails, fix the root cause before marking the task done. Never silence a warning with `#[allow(...)]` without explicit approval from the user.

Windows must keep compiling too (design §1): on a Linux box run `cargo xwin clippy -p synche --target x86_64-pc-windows-msvc --all-targets --locked -- -D warnings` (`cc-rs` needs `llvm-ar` on `PATH`); CI runs the same clippy plus `cargo build`, `synche --version` and `scripts/e2e.sh` on `windows-latest`. macOS must too: CI runs clippy, the tests and `scripts/e2e.sh` on `macos-latest`. Platform code lives in `folder/sys/unix.rs` and `folder/sys/windows.rs` behind one shared surface in `folder/sys/mod.rs`; tests that cannot run without unix semantics carry `#[cfg(unix)]` on their rows or modules. Known Windows limitation: `dev` and `ino` are always 0 and `ctime` equals `mtime`, so the inode and ctime change defences are off there, and the exec bit comes from the stored row instead of the disk.

### Test budget

`.config/test-budget` caps `#[test]`/`#[tokio::test]` attributes per source area (`scripts/test-budget.sh`, wired into `just ci` and CI). It is a ratchet pinned to exact counts with no slack: to add a test, delete or merge one first. Only the maintainer raises the budget — agents never raise it. Current areas per design §18.5: model 2, util 1, folder 3, store 1, config 1, net 2, identity 1, discovery 1, sim 2, http 3, git 2 (total 19; `app/src/git` grows to 3 with later milestones; the T13 e2e journeys run as `scripts/e2e.sh`, outside the budget). Test tables live in the design doc (§18): each table is one function, one row per scenario.

## Architecture

Core v1 design: `docs/design/0001-core-v1.md` is the source of truth for behavior; this file records invariants agents must not break. One crate, `app/`, with a lib target (`synche`) and the binary.

```
app/src/
  main.rs, cli.rs      binary: arg parsing, logging, supervisor start, open/reset-identity
  supervisor/          the wiring (mod: startup/shutdown order), fleet (folder actors), links
                       (accept/dial), observer (SSE), tasks (revocation, health, signals), git
                       (starts the git service)
  config/              toml_edit load/save (comments preserved), 0.0.x upgrade
  identity/            device key (ed25519, 0600), API token, TrustStore, pairing, vouches,
                       TailscaleWhois port
  net/                 iroh endpoint (ALPN synche/1), postcard codec, sessions (session/steady:
                       the post-handshake loop, session/repo_states: RepoState publisher),
                       transfer (file and git streams), git_port, SessionSet registry, exchange
  discovery/           address book, dialer, LAN (events from net::lan), Tailscale LocalAPI
  folder/              one actor per folder: scan/walk/apply/apply_remote/author/pull/commit/
                       marker/ignore/watch/serve/resets/activity + pull_worker; sys/ holds the shared
                       stat surface with unix.rs and windows.rs platform halves
  store/               sqlx SQLite, schema v1: records (verified replica records), peers, folders,
                       folder_tx (transactions), folder_ops (rows, sent-progress, tombstones),
                       git_remotes, git_repos (repos seen here), git_stamps (HEAD version stamp),
                       git_deleted (branch names deleted on this device),
                       git_worktrees (present and removed marks per worktree path),
                       git_ignores (rules of a worktree .gitignore a peer deleted)
  git/                 repo detection and boundaries, never-synced predicate, git version probe
  git/service/         mod (service, GitPeer), announce (repo list, RepoState,
                       removed repos), fingerprint (what an idle sweep compares), follow (fetch scheduling, backoff), refs (post-fetch
                       ref/HEAD follow policy), serve (upload-pack), worktrees (peer worktree
                       create, recovery), marks (worktree removal),
                       fetch (init and fetch), helper (git-remote-synche), socket, pipe (stall
                       limit), sys/ (helper install and daemon channel, unix.rs and windows.rs), command (locks, timeouts, environment), state (RepoState, refs
                       digest, worktree list), remotes (names), watch (HEAD and refs)
  model/               FileInfo, Version, ReplicaRecord, compare/merge, hostile-peer rules
  util/                paths (RelativePath, conflict names, z-base-32 ids), hash (BLAKE3),
                       dirs (SyncheDirs), logging, sync (std lock accessors)
  http/                axum server (guard, token gate), owner (is the client the daemon's own
                       user), api handlers, SSE, assets, GUI
  sim/                 in-memory link + harness + T9 table (cfg(test))
```

Dependency rule: `model`/`util` know nothing about the rest; `git` (detect, probe) knows `util`; `store`/`config` know `model`/`util`; `net`/`discovery`/`folder`/`identity` know store + model; `git::service`, `http` and `supervisor` sit on top, and `net` reaches the git service only through `net::git_port`. Ports: `net::link::Link` (IrohLink real, SimLink tests), `net::git_port::GitPeer` (GitService real, StubGit tests), `identity::TailscaleWhois` (LocalWhois real, NoWhois stub), `folder::Puller` (PullWorker real), `folder::WallClock`.

### Startup and shutdown (supervisor)

- Order: config load → git probe → device key + API token → store open → address book → TrustStore → SessionSet/registry/pull worker → git service (only when the probe passed; a start failure logs and leaves git off) → iroh endpoint (`NetEndpoint::bind_with`, LAN name only when `lan_discovery`) → static addresses → `load_seen` → Tailscale session → dialer task → HTTP listener → folder fleet → accept loop → dialed-link loop → SSE observer → signal watcher.
- The `Hello` instance id is drawn once per process (`SupDeps::instance`); accepted and dialed sessions both send it. Two ids make an honest device look duplicated when both sides dial at once.
- Authoring holdoff comes from `store.authoring_hold_off()` (unclean-open count); `health_task` releases it when the holdoff ends and marks the store healthy 10 minutes past that point.
- Shutdown takes about a second at most, even while a folder is busy (longer only behind a held git lock): `CloseSignal` fires `Close::Shutdown`, the dialer aborts, then three things run side by side: sessions drain (3 s cap) and the endpoint closes (0.5 s cap, because iroh waits seconds for a dead connection), the git service stops (5 s cap), and the folder actors stop. The puller drains (1 s cap), then `store.shutdown_clean()` + `store.close()`. `main` gives leftover blocking threads 0.2 s, so whatever writes user files must be awaited by its actor.
- `FolderHandle::shutdown` sets the stop flag in `FolderCtx` before it sends the message, so queued messages are not worked off first. The actor loop, a scan, and the row loop of `apply_batch` check it. A batch cut short commits its applied rows without progress, so the peer sends it again. Any new loop over many rows in the actor must check `FolderCtx::stopping`.
- `WatchHandle::sync` watches every directory a scan found again, known or not: a directory deleted and made again has the same path but no watch, and adding a watch twice is harmless.
- Home-path change (PUT /api/settings) goes through `SupCommand::ReloadHome`: fleet shuts down and respawns actors under the new root; sessions stay up.
- Folder actors crash-restart with 1 s doubling to 60 s backoff (`Fleet::reap_and_restart`); `Fleet::sync` reconciles the store's folder rows against live handles; `DELETE /api/folders/{id}` purges rows (no tombstones, no disk change).

### Git repositories (design §15)

- `git::is_never_synced` (a `.git` path component) is the only lexical `.git` rule. `git::resolves_to` is the only reserved-name comparison, for `.git` (`git::is_dot_git`) and `.synche`: ASCII case-insensitive, folding U+017F to `s` and U+212A to `k`, and blind to the code points HFS+ ignores, on every platform. Never compare a peer or disk name to `".git"` or `".synche"` directly. `folder::is_permanently_excluded` adds `.synche/` at the folder root. A peer row it matches is a violation.
- `git::within_boundary` / `git::boundary_kind_under`: a directory below the folder root whose `.git` file points at a submodule, or at a linked-worktree admin that does not resolve into a `<...>/worktrees/<name>` directory under the same folder root, is excluded as a whole, itself included; a separate git directory with no `worktrees/` or `modules/` component is an ordinary repository whose working tree syncs. A linked worktree whose `gitdir` resolves into a repository's own `.git/worktrees/<name>` under the same folder root is tracked and is NOT a boundary: its files sync through the file engine and it is announced in `RepoState.worktrees` (`git::service::state::worktree_list` parses `git worktree list --porcelain`; the tracked test is `git::tracked_worktree`). It is a device-local rule: `IgnoreRules::decide` applies it (rows are flagged, remote rows become `ignored` needs, never tombstones or violations, while the boundary stands; once it is gone the path rejoins sync like an un-ignored one), and `commit::check_ancestors` refuses to write or serve through it via `boundary_kind_under`. The folder root is never a boundary.
- Worktrees (design §15.7): the follow applies announced worktrees after refs (`git::service::worktrees`): validate the path first (no `.git` component, not permanently excluded, strictly inside the announcing repo, `commit::check_ancestors` passes; a refused path gets a `GitNote::Worktree` note and never reaches git), create with `git worktree add --relative-paths --no-checkout`, recover a files-first occupation through a temp add plus `worktree repair`, then `reset --mixed HEAD`; the recovery refuses to overwrite a `.git` it did not create and cleans up its temp worktree on failure. When the ladder moves a branch a tracked linked worktree has checked out, the follow also refreshes that worktree's index (`refs::refresh_worktrees`: `reset --mixed` in the worktree, same conditions and pending-needs gate as the main tree, under the repo mutex). A worktree's HEAD position is never followed, only its branch tip. Rows under an announced-but-missing worktree path are held (`folder::needs::STATE_HELD`, deadline `FolderOptions::worktree_hold_ms`, 30 s) by `folder::apply::hold_for_worktree` — the deadline arms from the row's `next_retry_at` on every load, an existing held need always stores the incoming newer target and keeps its deadline, and an expired hold lets the row apply — and released by `folder::pull::release_worktree_holds`, which runs on the pull tick and after every batch. Removal syncs through marks (`git::service::marks`, table `git_worktrees`, `RepoState.marks`: a counter per path, higher wins, present wins a tie). `settle_worktrees` runs under the repo mutex on every sweep and at the start of the apply: it records a removal only when `.git` is gone and the index holds the directory's tombstone and no live file under it (`Store::directory_rows`; a restored folder has no such tombstone), turns a removal back into present when a live file from another device returns there while a peer still announces the worktree, and it removes a worktree a peer removed only when the directory holds nothing but `.git` and empty directories and git has no unfinished work there. It never deletes a file: anything left keeps the worktree, with a `GitNote::Worktree` note. When a peer deletes a `.gitignore` inside a worktree, its rules are stored first (`git_ignores`, `Store::keep_ignore_rules`) and the scan keeps skipping the files without a live row that they match, until the file exists again or the removal is recorded; the rest of a kept worktree syncs as usual, and a peer's rows are never matched against them. `marks::wanted` is the one decision whether an announced worktree is created here. A local-only path is never marked or removed. A worktree marked local-only (`[[folder.local_worktree]]` config, `FolderCtx::local_worktrees`) is excluded from announcements, from the walk, and from serving rows (`apply` turns peer rows under it into ignored needs); unmarking releases what piled up and the conflict policy decides.
- `git::probe` runs once at startup (git >= 2.48, 5 s timeout, any failure is `Missing` with a reason); the result reaches folder actors through `SupDeps::git` / `FolderOptions::git` (default: missing) and `/api/info`. Nothing is written under `.git` unless it is `Ready`, including the §9.4 `info/exclude` line, which the actor also (re)writes when a scan first records the folder-root repository (a repo created after folder start gets the line on the next scan; the flag resets when the root repo disappears).
- Scans record the repo roots, worktrees and submodules they meet in `FolderCtx::repos()`. The watcher turns a `.git` entry appearing or disappearing into a hint for its parent directory. A scan that leaves repos on the context while the git capability is not `Ready` sets the `GitNote::Capability` warning (repo key ""), which surfaces as the folder's git-missing warning.

### Git data transport (design §15.4)

- The service runs only when the probe passed. Without it nothing is written under `.git`, `Hello` does not advertise `git`, and a git stream or `RepoState` is a violation.
- Serving is read-only: `git upload-pack` only, never `receive-pack`, in protocol v0 with `allow*SHA1InWant` off and only `HEAD` and `refs/heads/*` advertised (protocol v2 would serve any object a peer names; never set `GIT_PROTOCOL` for it), and only for a repo root in `FolderCtx::repos()` that is still an ordinary repo reached through real directories. A peer-supplied path never reaches git otherwise. The folder share check for git streams lives in `net::transfer` alone.
- A fetch writes only `refs/remotes/<remote_name>/*` (plus objects) and checks objects (`fetch.fsckObjects`). It never moves HEAD or a local branch and never adds a `[remote]` entry; a configured git remote with the same name means no fetch and a folder warning. A repo only the peer has is created with `git init --template=`, and only in a directory that already exists and is spelled exactly as announced (`fetch::spelled_as_on_disk`); `init` runs inside it, then sets `core.autocrlf=input` so CRLF files from a Windows checkout do not read as modified.
- A repo this device has had (store `repos` table) is never created again: a missing `.git` means a folder note (shown while the directory exists or a peer announces the path) until the user recreates it. `fetch::prepare` and the `announce` reconcile are the two places that decide this.
- `git-remote-synche` is the synche binary dispatched on argv[0], linked into `<data dir>/bin`; that directory joins `PATH` only for git commands Synche runs. The helper reaches the daemon over a `0600` unix socket (`$XDG_RUNTIME_DIR/synche/`, else `<data dir>/run/`). On Windows the helper is a copy (`git-remote-synche.exe`) and the channel is a loopback TCP port behind a per-process random key (`git::service::sys`).
- All git commands for one repo run behind one async mutex. Never delete a git lock file: retry after 250 ms, 500 ms, 1 s, then warn `waiting for git lock`. Commands go through `git::service::command` (cleared `GIT_*` environment, a fixed `Synche <synche@localhost>` committer so reflog writes never make git look up an identity over DNS, no prompts, `git::NO_REPO_PROGRAMS` so no hook or fsmonitor program runs; on Windows its hooks path is a name NTFS cannot hold, because any user can create `C:\dev\null`). Reads and `init` carry the 60 s timeout; a fetch only the 60 s no-progress limit in `git::service::pipe`, never a wall-clock limit; git writes (`reset`, `update-ref`, `worktree add`, ...) have no timeout because killing one midway can leave an `index.lock`, which is never deleted — they are bounded by the repo mutex instead.
- Failed fetches back off (`git::service::follow::Backoff`); local `.git` events only announce state and never retry a fetch. At most 4 fetches transfer at once (the slot is taken in `GitService::relay`, after the per-peer permit); failure counts live per (device, repo) in `GitService::grudges` and survive reconnects.
- The post-fetch follow (`git::service::refs`) never runs `git checkout`/`switch`/`restore` and never writes the working tree. The HEAD decision is a version stamp per (folder, repo) persisted in `git_stamps` (`store::git_stamp`/`set_git_stamp`, one row: `(counter, device)` plus the stamped head position — branch name, detached oid or unborn name, never a tip oid; design §15.6). `announce::observe_head` is the one stamp function: it runs under the repo mutex at the announce read and at the start of every apply pass, both call sites feed it the same read they publish from, it stores `max(stored, highest heard) + 1` (capped at `i64::MAX - 1`, so a bumped stamp always decodes) with the own device id when the position moved — an unborn position stamps like any other unless the repo is fresh, which stamps zero — a stamp the store refuses makes the announce read skip publishing and the apply pass skip its head section, and the announce read publishes a self-consistent `(head, stamp)` pair from one `read_state`, with a debug assertion (held by a test row) that no non-fresh frame carries the zero stamp. A device adopts the announced stamp unchanged when it follows a peer head — never bump on a follow; the decode rejects counters at `i64::MAX` or above. The apply skips the head section when the announced stamp is not greater than the stored one (loaded fresh at the start of every pass, after the pass's own `observe_head`, which absorbs the highest heard counter so a stale frame can never outrank the local row). Every branch move is a CAS `update-ref refs/heads/<b> <tip> <old>`, a branch switch moves HEAD with `symref-update HEAD refs/heads/<b> ref <old target>` over `update-ref --stdin -z` (option `no-deref` first; the verifier makes a user switch during the read win), a detached peer HEAD moves with `update-ref --no-deref HEAD <oid> <old>` only when the oid is reachable from a local branch tip (the tips as they stand after the pass's ladder, so a branch the ladder created counts), and the only index refresh is `reset --mixed` (it runs only when Synche itself moved the head, adopted the peer's stamp or moved the checked-out branch this pass, and the HEAD read after the moves resolves to a commit different from the one the pass started from). The ladder skips a branch checked out in a worktree whose files Synche does not sync — outside the folder, marked local-only, or behind a boundary or ignore rule (one `worktree list` read per pass decides both this skip and the worktree index refresh; a failed worktree refresh is logged and its path is kept in a per-repo pending set on the git service, retried on the next apply pass for that repo, and dropped once the reset succeeds, the worktree is gone, or the skip claims the path again) — keeping only the `refs/remotes/<peer>/<b>` update and surfacing `branch <b> checked out in an unsynced worktree: <path>` as a `GitNote::Checkout` folder note only when the peer announces a tip for the branch that differs from the local tip (the branch was actually held back) — a later pass clears the note when the branch is movable again; such a branch also never satisfies `at_tip`, so the head section stays off and `symref-update` (which, unlike git's porcelain, does not refuse a branch checked out elsewhere) never re-points the main tree at it. It runs under the repo mutex when no file needs are pending under the repo root, or 2 s after the fetch, whichever first; a failed move is not an error (re-read and re-decide, at most three passes per announcement). The follow applies the peer state that is current when it runs (`follow::job_state`), never a stale snapshot. Branch deletion is guarded by one `git_deleted` table (`store::git_deleted`/`record_git_deleted`/`forget_git_deleted`): the names this device deleted locally; `refs::apply` does not re-create those names while the repo is not fresh (a fresh unborn repository bootstraps from the peer's tips and ignores the record); the announce pass forgets a row when the branch exists here again or no peer announces it any more (`refs::announced_branches` over the Synche remotes from `git_remotes`, never a foreign remote), and `forget_git_repo` purges all three tables when a repository disappears here. Revocation deletes no rows.
- Divergence never moves anything local and never merges, rebases or resets over a local commit; the rows live in `FolderCtx::git_divergences` (in memory, per repo and device) and reach the GUI through `supervisor::observer` (diffed per tick, `SseEvent::RepoStateChanged`) and `GET /api/folders` (`repos[].diverged`); the head-diverged note is `head diverged in <repo>: <device short>` and any non-diverged decision clears it. Announce removes the rows when the repo disappears.
- Branch deletion never propagates and Synche never deletes a local branch. A branch deleted here is recorded in `git_deleted` and not re-created while a Synche remote still announces it (a fresh unborn repository ignores the record); the record drops once the branch exists here again or no Synche remote tracks it. Deletions made while Synche is stopped are not recorded.
- Announcements refresh through the notify watch plus a 5 s sweep and a 60 s reconcile in `git::service::announce`; the notify event stream under git's write patterns is lossy by observation, so the sweep is the correctness floor and must not be removed without re-proving the watch. The sweep runs no git process for an idle repo: it compares `git::service::fingerprint` (stats of HEAD, refs, packed-refs, reftable, config, `info/exclude`, index and worktree admins, plus the folder state the announce read uses) with the one taken before the last read. A change that lives only in the store, like an adopted head stamp, calls `GitService::force`. Anything new `read_state` or the worktree views depend on must join the fingerprint; the 60 s reconcile always reads in full. On Windows the watch is one recursive handle on the folder root, never one inside a repository: an open handle below a directory stops the user from renaming it.
- The announce read also refreshes `FolderCtx::git_status` per repo (`announce::repo_status`): head text from `state::head_text`, dirty from `git status --porcelain=v1 --untracked-files=normal -z` (`WorkTree::read` already sets `GIT_OPTIONAL_LOCKS=0`), and per-peer ahead/behind of the checked-out branch against `refs/remotes/<remote>/<branch>` via `rev-list --left-right --count`, only for devices the folder is shared with (rows from `store.git_remote_devices`), skipped when the remote branch is missing, `0/0` when tips match. The dirty read is event-driven: `folder::actor::drain_hints` maps the watcher hints it is about to scan to the deepest repo (`FolderCtx::mark_edited`, skipping ignored paths, so build output does not run git unless it overflows the hint buffer) and wakes the git service through `FolderRegistry::edits`; a changed index does the same. The per-repo cost is bounded: after a dirty read the next one waits `STATUS_REST` (10) times what it took and the sweep picks up what was held back, a moved HEAD or branch tip reads at once, `git::service::STATUS_INTERVAL` (30 s) is the fallback for what the watcher does not see, each peer's `rev-list` reruns only when the checked-out tip or that peer's remote tip changed since the cached counts, and `refresh` skips spawning while a read for that key is still in flight (`GitService::reads`). The status is cleared with the divergences and worktrees when a repo disappears, diffed by `supervisor::observer` into `SseEvent::RepoStateChanged` (a status change wakes the observer, it does not wait for the tick), and rendered by `GET /api/folders` `repos[]`. Never run git from the HTTP layer.
- Tests pass a hermetic git environment through `GitDeps::env`.
- `<remote_name>` comes from `git::service::remotes` and is stored in `git_remotes`; once chosen it never changes.

### Packaging

`packaging/` holds the per-user service story: `systemd/synche.service` (user unit; `%h` and `%t` must stay writable — the git helper socket lives in `$XDG_RUNTIME_DIR/synche/` and the sync folders inside `$HOME`), `launchd/dev.synche.plist` (template with `__SYNCHE_BIN__`/`__SYNCHE_LOG_DIR__` placeholders substituted by install.sh, because launchd does not expand `~`), and `install.sh` (POSIX sh, `set -eu`, idempotent, no sudo; `--uninstall` removes only the service and the binary, never config, data or synced folders). `install.sh` and `install.ps1` are also release assets, fetched by the one-line install from `releases/latest/download/`, so archive names carry no version and must match the names in both scripts. Linux release binaries are built in `rust:1-bullseye` to keep the glibc floor at 2.31. `release.yml` runs both scripts against the built archives (install, update, uninstall) on every OS before it creates a release; `workflow_dispatch` runs all of it without releasing. `SYNCHE_DOWNLOAD_URL` points the scripts at another source.

### Sharing

Folder shares live in the store (`shares` table) and in each folder ctx (`set_shared`); the fleet seeds ctx shares at spawn. Revocation unshares every folder for that key (`revoked_task`) and ejects its sessions.

### HTTP (section 16)

- Binds loopback by default; a non-loopback bind logs a no-auth warning.
- Guard order on every request: Host allowlist → (non-GET/HEAD/OPTIONS) Origin check → token gate on mutating endpoints. `POST /api/ticket` and `POST /auth` are exempt from the Origin check (they carry their own auth); a valid `X-Synche-Token` header skips the Origin check everywhere.
- The token gate passes a request that carries the cookie or a valid `X-Synche-Token`, or that comes from the user the daemon runs as (`http::owner`): client and server address on the same machine, `Host` and any `Origin`/`Referer` equal to the exact numeric address the connection arrived on, no `Forwarded`/`X-Forwarded-For`, and the OS says the client socket belongs to this user (`/proc/net/tcp{,6}` on Linux, `lsof` on macOS, the TCP table plus the process token on Windows; always refused on Windows with an unspecified bind). Any doubt answers no and leaves the ticket path. `localhost` `/` redirects to the numeric loopback address because `Host: localhost` never passes the check.
- The cookie comes only from redeeming a ticket: `synche open` POSTs the token to `/api/ticket` (single-use, 60 s, ≤4 live), the browser POSTs the ticket to `/auth` (null or allowed Origin only), which sets an `HttpOnly SameSite=Strict` cookie and 303s to `/`. Only another device, another OS user or a proxy needs it. No endpoint gives a ticket to a request without the token.
- Responses always carry `X-Content-Type-Options`, `X-Frame-Options: DENY`, `Content-Security-Policy: frame-ancestors 'none'`, `X-Synche-Version` (single source: `env!("CARGO_PKG_VERSION")`).
- The guard is single-sourced in `http::server::served_router`; tests exercise it through the composed router with `tower::ServiceExt::oneshot` (T10 tables). Changing allowlist rules means extending those tables.

### Frontend

`gui/index.html` (static shell) + `gui/static/*` (rust-embed, ETag/304). The shell is static HTML; every list renders client-side from the JSON API. One page with hash routing (`#folders[/<id>]`, `#devices[/self|/<id>]`, `#conflicts`, `#activity`, `#settings`, `#setup/<step>`): a 216 px sidebar, a list pane and a detail pane, collapsing to a top bar and one pane at a time below 860 px (works at 390 px, no horizontal page scroll). SSE uses **named** events (`SseEvent` in `http/sse.rs`); the JS listens per event name and refetches `/api/devices`, `/api/folders`, `/api/conflicts`, `/api/settings` rather than diffing (`RepoStateChanged` included). `DevicesChanged` fires whenever the output of `http::api::devices_view` changes, so the devices page never polls for state; a 30 s refresh only ages "last seen" times. A dropped stream reconnects in place and refetches; the page reloads only when the Synche version changed. `gui/static/setup.js` is the full-screen first-run setup (welcome, home folder, devices, first folder, done), opened once per browser when there are no devices and no folders (localStorage `synche-setup`) and again from Settings. `gui/static/notify.js` turns events into toasts, silent during setup; only error toasts are red and `role="alert"`. All GUI `/api/*` calls go through `api_feedback.js` (`requestApi`): non-success statuses surface status + short reason, network failures show `Could not reach Synche.`, modal forms stay open until success. A 401 opens the sign-in dialog instead of a toast (the `SIGN_IN_NEEDED` event), unless the caller passes its own 401 message; `/api/info` `signed_in` drives the sidebar **Sign in** button and the ticket form on the first setup step. The `.empty-state` rows' visibility is maintained after every list update. Live and recent transfers come from `folder::activity::ActivityLog` (in memory, per folder ctx; the pull worker and `folder::serve` feed the live rows, a received file is recorded after its commit and a sent one after its last byte); the observer sends `FolderActivity` at most once per second per folder. Repositories render in the folder detail, from `/api/folders` `repos[]` (path, head, dirty mark, per-peer ahead/behind, diverged rows, worktrees with their state); the worktree local-only toggle calls `PUT /api/folders/{id}/worktrees/local` through `requestApi`. The theme choice (system / light / dark) lives in localStorage and sets `data-theme` on `<html>`; `gui/static/style.css` uses only `tokens.css` variables, never raw hex. The sidebar mark (24 px) uses the small brand variants (`synche-mark-small-jade.svg` light, `synche-mark-small-jade-bright.svg` dark), switched by CSS from both `prefers-color-scheme` and `data-theme`. Icons are one inline SVG set (24 viewBox, stroke-width 2, round caps) shared by the nav, buttons and status marks; no glyph or emoji icons. Focus uses the per-theme `--focus-ring` token from `tokens.css` through the single `:focus-visible` rule.

### Key single sources (do not fork)

- Std lock poisoning: `util::sync` (`locked` / `reading` / `writing`) recovers the guard; critical sections stay plain in-memory mutation. No `lock().expect`, `lock().unwrap`, or silent skip on poison.
- `unwrap` / `expect` on runtime paths: only for cases that cannot fail, as `expect("<why>")`; input, I/O and peer data return errors. A failing OS random source is an error too: fatal at startup (`KeyError::Entropy`), a 500 over HTTP.
- Conflict copy names: `util::paths::conflict_file_name` / `is_conflict_file` / `conflict_origin`.
- Content hash + signature retry: `util::hash`.
- Disk paths (watch events, directories just created) become a `RelativePath` through `RelativePath::from_disk`, which joins components with `/`; never `try_from` on a path string, which refuses every Windows `\`.
- Names Windows resolves to something else: `RelativePath::unsafe_on_windows`, enforced only on Windows by `commit::check_name` (in `check_ancestors` and at the start of `folder::apply`), as a failed need and never a violation.
- Canonical paths compared with git output: `util::paths::real_path` (drops the Windows `\\?\` prefix), never bare `std::fs::canonicalize`.
- `.git` rules, `gitdir:` parsing, bare-repo detection and the git version: `git`. The worktree porcelain parser: `git::service::state::worktree_list`.
- Running git and its lock retries: `git::service::command`. Remote names: `git::service::remotes`.
- Version compare/merge and the hostile-peer rules: `model`.
- Replica record signatures: checked once, where a record enters (`store::VerifiedRecord::verify`). Stored records re-enter `model::Records` through `Store::stored_record` and `admit_attested`; only a `store` type implements `model::Attested`. `folder::apply` keeps one `Records` per batch and never verifies per row.
- Version axis cap: `model::MAX_AXES` / `WARN_AXES`. `Version::author` and `pointwise_max` return `VersionFull` rather than build a wider vector; folder authoring checks `Version::has_room_for` before it draws a counter, and a conflict copy it cannot author gets a scan hint; a received over-cap row is a per-row H4 rejection in `folder::apply`, never a codec field cap.
- Marker decisions: `folder::marker::decide` / `check_offer_target` / `adopt_after_confirmation`.
- Trust admission and auto-approve gates: `identity::TrustStore`.
- Guard/token/ticket logic: `http::server` + `http::auth`. Recognising the daemon's own user: `http::owner`.

### Networking notes

- `relays = "off"` (default) builds the endpoint without relays. `relays = "n0"` accepts inbound relay connections, but outbound dials by `DeviceId` alone carry no relay URL, so a dial waits on LAN/Tailscale/static paths or on the peer dialing first.
- LAN discovery is `net::lan::LanDiscovery` (`swarm-discovery` in iroh's mDNS format), started by `NetEndpoint::bind_with` and drained by `discovery::lan::run`. It must announce on every local IPv4 interface, never only the default one: Windows may pick a tunnel or a virtual switch as the default. An unchanged announcement is not repeated; one dropped on a full channel is retried on the next announcement.
- The dialer (`discovery::dialer`) owns all outbound dials and probe sweeps; `DialerHandle::inbound` must be called only after session admission. A session ending with the `control stream failed` problem is a probe that closed itself — log at debug, not warn.
- Two Synche instances on one machine: separate `--config-dir` roots (distinct data dirs and identities) and distinct `[ports] sync` + HTTP ports.

### Never do

- `#[allow(...)]` anywhere without maintainer approval.
- Code comments (the codebase is comment-free by policy).
- Unlink or overwrite user content outside `folder::commit`'s staging/`renameat2` discipline.
- Add a test outside the §18 tables, or raise the budget.
- Add a dependency beyond the 0.0.x set without a deny.toml check.

## Tests

The suite stays small. A test is a liability: it costs run time and maintenance, and it fires on redesigns. The default here is no new test.

- Before adding a test, name the production change that would make it fail, and confirm that change is a bug and not a decision. If you cannot, do not write it.
- Test only contracts (the §18 tables): wire codec and session behavior, hostile-peer rules, disk safety, marker/restore decisions, trust admission, HTTP guard/auth, discovery parsers. Everything else gets no test.
- One table-driven test per contract: add a row, not a function. Tests are fast and isolated; no real sleeps over a second, no shared mutable state.
- When writing, changing, or deleting tests, follow the budget rules above.
- Before finishing, run a mutation check (design §18.4): for each realistic break at least one row must fail.

## Git

- Start from a clean checkout; never fold unrelated local changes into a commit.
- Logical commits with explicit paths (never `git add -A`); messages start with `Core v1 milestone 2f: ` style prefixes.
- PR bodies reference issues on the first line when the task references them (`Closes #X`).
- Never add Claude as co-author or "Generated with Claude Code" in PRs or commit messages.

## Logging

Subscriber wired in `main.rs` via `util::logging::init`. Returns a `LogGuards` that **must outlive `main`**. Daily-rotated files under the state dir (`synche.log.<date>`, last 14 kept); stdout ANSI when a TTY. Default level `synche=debug,swarm_discovery=error,warn` in debug builds, `synche=info,swarm_discovery=error,warn` in release (the mDNS library warns on every send without working IPv6); override with `RUST_LOG`. No emojis in log messages; context comes from spans, not message bodies.
