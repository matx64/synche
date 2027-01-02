# Internals

Durable decisions, cross-component constraints and traps that the code cannot explain by itself. The code is the source of truth: when this page and the code disagree, fix this page. Field lists, control flow and file catalogs belong in the code.

Read the section of an area before you change it.

- [Map](#map)
- [Process](#process)
- [Versions and conflicts](#versions-and-conflicts)
- [Index exchange](#index-exchange)
- [Restores and folder identity](#restores-and-folder-identity)
- [Disk safety](#disk-safety)
- [Ignore rules](#ignore-rules)
- [Trust and discovery](#trust-and-discovery)
- [Wire protocol](#wire-protocol)
- [Git repositories](#git-repositories)
- [HTTP and GUI](#http-and-gui)
- [Platforms and packaging](#platforms-and-packaging)
- [Known limits](#known-limits)

## Map

One crate, [`app/`](../app/src), with a library (`synche`) and the binary.

| Module | Owns |
|---|---|
| `model`, `util` | Versions, merge, paths, hashing. Know nothing about the rest |
| `store`, `config` | SQLite and `config.toml` |
| `git` (detect, probe) | Finding repositories, boundaries, the git version |
| `identity`, `net`, `discovery`, `folder` | Trust, sessions, dialing, one actor per folder |
| `git::service`, `http`, `supervisor` | Git sync, the web GUI and API, and the wiring of everything |

Dependencies point up this table, except that `store` uses `identity::Vouch`. `net` reaches the git service through `net::git_port` alone. The other ports are `net::link::Link`, `identity::TailscaleWhois`, `folder::Puller` and `folder::WallClock`; tests replace them, and the real database and disk stay real.

## Process

- **One writer per folder.** The folder actor is the only code that changes a folder's files and rows while it runs; worktree directories and `.git` belong to the git service. Sessions, HTTP and file serving read. The actor never waits for a session, so a slow peer cannot stall a folder.
- **Shutdown takes about a second**, even while a folder is busy. `FolderHandle::shutdown` sets a stop flag before it sends the message, so queued work is skipped. Any new loop over many rows in the actor checks `FolderCtx::stopping`. A batch cut short commits its rows without progress, and the peer sends it again. `main` gives leftover blocking threads 0.2 s, so whatever writes user files is awaited by its actor.
- **Crash loops cost version axes.** After more than 3 unclean starts, local changes wait before they are recorded (1 minute, doubling to 1 hour) while remote changes keep applying.
- **The instance id is drawn once per process.** Accepted and dialed sessions both send it. Two ids make an honest device look like a copied one.
- **The tray icon runs in the daemon**, on the main thread, because AppKit allows no other; everything else runs beside it. Without a desktop, a D-Bus session or a panel, Synche runs without the icon, so a tray failure must stay a warning. The daemon thread ends the process and waits for the icon only briefly: a desktop that hangs must not keep a stopped Synche alive.
- **The overall status is computed in `supervisor::overall` only.** The tray and the GUI sidebar both show it.
- **Where a folder lives** is decided only in `supervisor::place`. A folder in the home folder is stored by name and moves with it; any other one is stored by its full path. Folders never overlap each other, the home folder or Synche's own directories. The path always comes from this device's user: a peer sends a name, never a path.
- **Changing the home folder** restarts the folder actors under the new root; sessions stay up.
- **Removing a folder** from Synche deletes its rows only: no tombstones, no change on disk.

## Versions and conflicts

- **A version vector has one axis per store open, not per device.** Each open that authors signs a new `ReplicaRecord`. No `(replica, counter)` pair is ever issued twice, so a restored, lost or copied database needs no detection for versions to stay correct. A clock floor and epoch records were tried on paper and rejected: they depended on the clock and still had holes.
- **Axes are never removed.** Dropping one can turn a newer version into a false "equal" and lose data. A vector holds at most 16,384 axes (`model::MAX_AXES`); the folder warns at 8,192. The cap is a per-row rejection, never a decode limit: a decode failure ends the session, and the same row would end it again after every redial.
- **Equal content is equal**, whatever the vectors say. Then the vectors merge and nothing is written to disk.
- **Conflict winner** (`model::winner`): a live entry beats a deletion, a directory beats a file, then the newest modification time, with fixed tie-breaks, so every device picks the same one.
- **A losing edit is always kept** as `<stem>_CONFLICT_<ms>_<device>_<hash8>.<ext>`. A device never stores a version at or above a conflict loser before the copy with its content is a row here. Any new path that merges vectors must keep this; breaking it is how 0.0.x lost edits.
- **Deletions are rows** kept for 30 days. A device offline for longer can bring a deleted file back.
- **Hostile rows are dropped, never fatal to the folder** (`FileInfo::check_peer`). Every axis must trace to a signed record of a key this device accepts. Records are verified once, where they enter (`store::VerifiedRecord::verify`), never per row.
- **Records of a revoked device stay accepted.** Vectors only grow, so refusing its records would freeze every file it ever edited. Revoking stops its sessions; content it already gave to others still arrives.

## Index exchange

- A device keeps its own index plus a table of needs, not a copy of every peer's index.
- **Progress** on a peer's index is written in the transaction that applies the batch, and only when the batch carries the folder's current **epoch**. Every pause, resume, reset, re-share and actor start draws a new epoch. Without this a batch in flight across a reset would move progress past dropped rows.
- When progress passes a row, that row was applied, stored as a need, or rejected as invalid. Never skip a valid row silently.
- A reset (progress deleted, epoch bumped) asks every peer for a full index. It happens when an ignore rule goes away, when a key named in the rejection log becomes trusted, and after a restore.
- A device remembers the highest sequence it **sent** to each peer. A peer that claims more proves that this store is older than what it sent, so the index gets a new id and is sent in full.
- Files are requested and served **by content hash**, not by path: after a conflict nobody advertises the losing content at its old path.
- Content already on this device, live or parked in `.synche/tmp/parked`, is copied locally before the network is asked. That is what makes most renames cheap.

## Restores and folder identity

- A folder's identity is the marker `.synche/folder.toml` (folder id, adoption id, generation) matched against the store. `folder::marker::decide` is the only place that decides what a mismatch means.
- Missing marker or missing root: the folder **pauses** and deletes nothing. An unmounted drive must never look like a mass deletion. The folder resumes by itself only when the same marker is back at the root and is older than the pause, as after a mount or a rename. A newer one means a copy that may still be running: resuming would take old or cut-off files for edits. Every resume that the user did not pause scans in restore mode.
- A generation counter lives in the marker and in the store and moves at most once a minute after changes. Store older than the marker: the store was restored, so the scan runs in restore mode and records no deletions. Marker older than the store: the folder was restored, so it is adopted again and every file counts as new.
- After a restore, deletions made since the backup come back. That is the intended trade: contents survive, deletions do not.
- Two folders with the same name on two devices are two folders. Accepting an offer into a directory with files needs a confirmation, then merges.

## Disk safety

- Every write is staged in `<folder>/.synche/tmp`, verified and synced to disk, then renamed. Staging inside the folder is what keeps the rename atomic.
- An existing file is swapped, not overwritten (`renameat2` exchange on Linux, `renamex_np` on macOS), and the file that came out is checked. If it is not the one the index knows, a user wrote it a moment ago, and it becomes a conflict copy. Windows and filesystems without a swap keep a window of microseconds.
- Before any change for a peer, the target is compared with its row. An edit the index has not seen is recorded first and then takes part in the normal comparison.
- Content that cannot be placed goes to `.synche/displaced/`, stays until the user removes it, and is never deleted by Synche.
- Nothing is written through a symlink, a repository boundary or a bare repository (`commit::check_ancestors`). Symlinks sync as links on Unix and are errors on Windows.
- Names are NFC on the wire. A local name that is not is reported and skipped, never renamed. A name that Windows would resolve to something else, or that differs only by case on a case-insensitive disk, is a failed need that retries, not a protocol violation.
- The scanner does not enter other mounted filesystems and reports them.
- `WatchHandle::sync` watches again every directory a scan finds, known or not: a directory deleted and made again has the same path but no watch. The hourly rescan covers events the system drops, and runs every minute when the watch limit is reached.

## Ignore rules

- Order: permanent exclusions, `.syncheignore`, then `.gitignore` with `.git/info/exclude`. `.worktreeinclude` at a repository root brings back paths that only git's rules ignore, such as `.env`. The global git excludes file is not read, because it differs per device.
- A path that becomes ignored keeps its row, frozen. Peers' changes for ignored paths are stored as `ignored` needs. When the rule goes away both sides compare as usual, so nothing turns into a false conflict or gets lost.
- A conflict copy is ignored exactly when its origin is.

## Trust and discovery

- A device is its ed25519 key. TLS proves it, so no message carries a sender id.
- Sharing a folder also sends **vouches**: the keys whose records the folder's members accept. A vouch never opens a session. This lets A, B and C sync through B without A and C pairing.
- Auto-approval over Tailscale (`identity::auto_approve_ok`) needs a direct tailnet connection, the same user, and no tags on either node. Tagged nodes share one placeholder user, and a node shared into the tailnet says nothing about its owner. Any doubt falls back to a pairing request.
- LAN discovery (`net::lan`) announces on **every** local IPv4 interface. Windows can pick a tunnel or a virtual switch as the default one, and then nobody hears the announcement. The library stops for good on a socket error, so it is restarted.
- iroh remembers an address per device id for about a minute with no way to remove it, and one wrong address makes dials fail. So a tailnet node not yet matched to a device is tried with a throwaway endpoint, and after a wrong-key answer every address is probed and only the good ones are dialed again.
- The dialer owns all outbound dials. `DialerHandle::inbound` is called only after a session is admitted.
- With `relays = "n0"`, inbound relay connections work, but dialing by device id alone carries no relay address: one side still needs a LAN, Tailscale or static address of the other.
- Tailscale names, logins and pictures are dropped in the parser and never reach memory or logs beyond it.

## Wire protocol

- One QUIC connection per pair, ALPN `synche/1`: a control stream, plus one stream per file or git transfer. [`net::messages`](../app/src/net/messages.rs) and [`net::codec`](../app/src/net/codec.rs) define it.
- Messages are postcard, which has no field tags: **changing an existing struct breaks older peers**. Once 0.1.0 is out, add a new message tag behind a new `Hello.capabilities` bit; an incompatible change gets a new ALPN.
- Records are sent before the rows that use them, on the same stream.
- Protocol violations close the session after three in a minute. A row rejected for trust is not a violation, or trust that is still arriving would cause a redial loop.

## Git repositories

Files in a repository sync like any other file, uncommitted edits included. Nothing under `.git` is ever synced as a file: Synche moves objects and branches with git itself and then follows the peer.

**Names and boundaries**

- `git::is_never_synced` is the only rule for `.git` paths, and `git::resolves_to` the only comparison for the reserved names `.git` and `.synche`. It folds case and the Unicode look-alikes that some filesystems accept, on every platform. Never compare a name with `".git"` directly: a peer could then write a hook that git runs.
- Submodules, worktrees whose repository is in no synced folder, and bare repositories are boundaries: excluded as a whole, on this device only. Their rows freeze and rejoin when the boundary goes away.
- Without git 2.48 the folder syncs files only, and nothing is written under `.git`.

**Transport**

- Serving is `git upload-pack` only, for repositories the scan found in a folder shared with that peer. A path from a peer never reaches git otherwise. It runs protocol **v0** with only `HEAD` and branches visible: v2 would serve any object a peer names. Never set `GIT_PROTOCOL` for it.
- A fetch writes objects and `refs/remotes/<device>/*`, nothing else, checks every object and adds no `[remote]`. Keep `--no-tags` and `fetch.fsckObjects`. The name is stored once and never changes; when the user already has a remote with that name, Synche does not fetch and warns.
- A repository this device once had is never created again after the user deletes its `.git`; the folder shows a note instead.
- All git commands of one repository run behind one lock, through `git::service::command`: a cleared environment, no hooks or fsmonitor programs, no prompts, and a fixed committer, because git otherwise looks the user up over DNS and can block for seconds. Reads go through `WorkTree::read`, which takes no optional locks, so a background `git status` cannot make the user's own command fail.
- On Windows the hooks path is a name NTFS cannot hold, never `/dev/null`: any user can create `C:\dev\null`.
- `git-remote-synche` is the synche binary under another name, so `main` checks `argv[0]` before anything else.
- **Never delete a git lock file.** Retry, then warn. Commands that write refs or the index have no timeout, because killing one leaves a lock behind. A fetch ends only after 60 s without progress.

**Following a peer** (`git::service::refs`)

- Synche never runs `checkout`, `switch` or `restore`, never writes the working tree, and never merges, rebases or resets over a local commit. When both sides moved, nothing moves and the GUI shows the divergence.
- Every move is a compare-and-swap against the value just read, so a commit or a switch by the user during the pass wins.
- Which `HEAD` wins is decided by a stored stamp `(counter, device)`. `announce::observe_head` is the only function that stamps, before each announcement and each follow. Following a peer adopts its stamp unchanged; bumping on a follow makes two devices chase each other.
- The index is refreshed with `reset --mixed` only when Synche itself moved something in that pass. Staged changes are lost then; files are not.
- A branch checked out in a worktree that does not sync, or whose directory is missing, is held back, because moving it would make that worktree look modified. `symref-update` does not refuse such a branch as `git switch` does; the check in `refs::apply` is the only guard.
- Deleting a branch never travels. A branch deleted here while Synche runs is remembered so that a peer does not bring it back; one deleted while it is stopped returns.
- The follow waits until the files under the repository have arrived, or 2 s, and then uses the peer state read under the repository lock, never the one it started with.

**Worktrees**

- Peers create an announced worktree inside the folder with `git worktree add --relative-paths --no-checkout`; the files come through the file engine. Rows under a worktree that does not exist yet are held for up to 30 s, so git finds an empty directory.
- Removal travels as a counter per path (`git::service::marks`). It is recorded only when `.git` is gone **and** the index holds the directory's deletion, so a restored folder removes nothing. The other device removes the worktree only when nothing but `.git` and empty directories is left and no git operation is unfinished. It never deletes a file.
- When a peer deletes a worktree's `.gitignore`, its rules stay in force for a while. Otherwise build output in the same worktree would sync back to every device before the removal lands.
- A local-only worktree is neither announced, scanned nor served.

**Worktrees outside the folder** (`git::service::linked`, `supervisor::worktrees`)

- Each one is its own folder, pinned to its path and linked to the repository's folder; so is one inside the folder that only git's rules ignore. When it synced inside the folder before, its folder id is derived from its path and branch, because two devices can start ignoring it at the same time and must arrive at the same folder. Files go through the normal engine, and its shares always mirror the parent's.
- **A peer never chooses a path.** It sends a folder id and a name; `place::worktree_spot` picks the directory in this device's home folder.
- The branch of a linked worktree follows only when the peer has the same worktree on the same branch. Anything else would make its files look modified.
- A missing directory is not a removal: the folder pauses. It counts as removed only when `git worktree list` no longer has it, the path is gone or empty, and its nearest existing parent is on the drive the folder was on.
- A removed one moves to an empty directory under the data directory, and the next scan there records the deletions. Edits made elsewhere at the same time therefore survive as in any folder. The other device deletes its worktree only after the files are gone, under the same checks as above.

**Noticing changes**

- The file watcher misses events under git's write pattern, so a sweep every 5 s and a full read every minute are the floor. Do not remove them.
- The sweep starts no process for an idle repository: it compares `git::service::fingerprint`. Whatever an announcement or the GUI status newly depends on must join the fingerprint. A change that lives only in the store calls `GitService::force`.
- `git status` runs after an edit, then waits ten times as long as it took. HTTP handlers never run git.
- On Windows there is one watch on the folder root. A handle inside a repository would stop the user from renaming directories.

## HTTP and GUI

- The routes are in [`http/api.rs`](../app/src/http/api.rs), the live events in [`http/sse.rs`](../app/src/http/sse.rs). Changes need sign-in, except rescanning a folder; reading does not, except `/api/directories`, which lists the disk. It is a POST so that the origin guard covers it: a GET would let any web page make Synche open a path.
- **No sign-in for the owner.** A request counts as the owner's when the OS says that the client socket belongs to the user Synche runs as (`http::owner`), on the exact numeric address, with no forwarding headers. Any doubt answers no, and Windows with an unspecified bind always does. `localhost` is redirected to `127.0.0.1`, because a name can be pointed elsewhere.
- Anyone else signs in with a ticket from `synche open --paste`: single use, 60 s, exchanged for an `HttpOnly`, `SameSite=Strict` cookie. No endpoint gives a ticket to a request without the API token.
- Guard order: `Host` allowlist (DNS rebinding), `Origin` on changes (cross-site requests), then sign-in. The first two live in `http::server::served_router`. Sign-in applies to the `gated` router in `http::api::routes`: a new route that changes something goes there.
- The GUI is static HTML and plain scripts embedded in the binary, with no build step. Events say what changed and the page fetches it again, so there is no state to merge.
- `gui/static/tokens.css` holds the colors, type, spacing and radii. Green means in sync or an action that starts it, violet a conflict, crimson an error, a pause or a destructive action.

## Platforms and packaging

- Platform code for files and the git helper sits behind one surface each, in `folder/sys` and `git/service/sys`.
- Windows has no inode or change time here: `dev` and `ino` are 0 and `ctime` equals `mtime`. The exec bit comes from the stored row.
- Compare paths with git output through `util::paths::real_path`, and turn disk paths into a `RelativePath` with `RelativePath::from_disk`; both handle Windows prefixes and separators.
- Tailscale is read from the local daemon: a socket on Linux, a named pipe on Windows. On macOS only the open-source `tailscaled` has that socket, and only root can read it.
- The installers never use administrator rights or system paths, and never remove configuration, data or synced folders. `install.ps1` must run on Windows PowerShell 5.1 and through `iex`.
- `install.sh` and `install.ps1` are release assets, fetched from `releases/latest/download/`. Archive names carry no version and must match in both scripts and `release.yml`.
- `synche update` runs the newest release's script, `synche uninstall` the one built into the binary, so uninstalling works offline.
- Quitting from the tray exits with 0, and the service files restart Synche only on failure. A fatal error must therefore exit with another code.
- On Linux the tray opens the browser through `systemd-run`. A child of the service would lack the desktop's environment, run inside the unit's sandbox and die when Synche restarts.
- On macOS the tray makes the process an app, which App Nap would slow down; the activity in `tray.rs` prevents that.
- The systemd unit must not restrict where Synche can write beyond `ProtectSystem=full`, and must not hide `/tmp`: a folder can live anywhere, and the git helper's socket is in `%t`.
- Linux releases are built on Debian 11 to run with glibc 2.31.

## Known limits

- A file is transferred whole; an interrupted transfer resumes.
- Restoring a backup made within a minute of the last change looks like a normal edit. Restoring file by file into a running folder (`rsync --delete`) does too. Stop Synche first.
- Copying Synche's data directory to a second device gives two devices one identity. Devices paired with them show an error until the copy runs `synche reset-identity`.
- Bare repositories, submodules and tags do not sync, and neither does the staging area.
- A branch switch inside an existing worktree does not follow, and a detached worktree on a commit that no branch has cannot be created on other devices.
- Worktrees outside the folder keep syncing while the repository's folder is paused.
- A plain directory created at a worktree's path within about a second of its removal becomes the worktree again.
- A git command still running 5 s into shutdown is killed and can leave a lock file.
