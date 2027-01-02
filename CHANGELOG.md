# Changelog

All notable changes to Synche are documented here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [0.1.0] - Unreleased

Core v1 reworks the daemon end to end. The notes below cover the merged rework PRs (#76 through #97).

### Added
- File sync engine: per-replica version vectors, conflict copies, tombstones, and folder actors that scan, author, and apply changes (#76, #79, #80, #82).
- Identity and pairing: ed25519 device keys, vouches, revocation, and Tailscale auto-approve (#77).
- Discovery: LAN (mDNS), Tailscale, and static peer addresses, with dialing and probe sweeps (#78).
- Supervisor: folder fleet, sessions, health checks, clean shutdown, and the HTTP API v1 with token and ticket auth plus named SSE events (#81).
- Git repository sync: repo detection and boundaries, read-only serving over upload-pack, fetches into `refs/remotes/`, a ref and HEAD follow policy, linked worktrees, and `.worktreeinclude` (#83, #84, #85, #90, #91, #93).
- Per-repository git status in the API: head, dirty state, and per-device ahead/behind (#92).
- Web GUI views for folders, devices, repositories, conflicts, and settings (#92, #94, #95).
- Live transfers and recent activity per folder, device addresses and last-seen times, in the GUI and the API.
- Release pipeline: builds for five targets with SHA256 checksums, release notes taken from this file, and end-to-end journeys run by `scripts/e2e.sh` in CI and before a release (#96).
- Per-user service packaging: `packaging/install.sh` installs the binary to `~/.local/bin/synche` and registers a systemd user unit on Linux or a LaunchAgent on macOS — no sudo, no system paths; `--uninstall` keeps config, data, and synced folders (#97).
- One-command install, update and uninstall: `install.sh` (Linux, macOS) and `install.ps1` (Windows) download the latest release, verify its checksum, start Synche in the background and open the GUI.
- `synche update` installs the latest release and `synche uninstall` removes Synche, on every platform. The install scripts take `SYNCHE_VERSION` to install a given release, show download progress on Linux and macOS, and print the command that puts Synche on your `PATH`.
- The web GUI works without signing in for the user Synche runs as. Only another device or another account on the computer needs a ticket.
- Full-screen setup on the first visit: home folder, pairing, first folder. Settings can run it again.
- Notifications in the web GUI for nearby devices, pairing requests, devices going online or offline, offered folders, conflicts and failed files.
- Git sync on Windows: commits, branches and linked worktrees follow to and from a Windows device with git 2.48 or newer.
- The Repositories section names a connected device that cannot sync git, and a repository without a commit says so. A fetch that keeps failing shows as a folder warning.
- Folders sync where they are: give **Add** a path, or run `synche share` in the folder. The other device chooses where its copy goes. Before, every folder had to be inside the home folder.
- Worktrees sync wherever they are, also outside the synced folder and in directories that `.gitignore` excludes. Other devices put them in `worktrees/<repository>/<name>` in their home folder.
- A tray icon on Linux, macOS and Windows shows the sync status, pairing requests, offered folders and conflicts, opens the web GUI and quits Synche. `tray = false` in `config.toml` hides it.

### Changed
- Devices on an earlier build cannot connect to this one. Update all your devices together.
- Adding a folder needs sign-in from another device or account.
- Removing a linked worktree on one device removes it on the others. A device that still has files there that do not sync, or unfinished git work, keeps its copy and says why.
- Synche stops in under a second. It could take 15 s or more while a folder was syncing or a device had just disconnected.
- Folders with many files sync much faster. Downloads were limited to 8 files per second whatever the network speed.
- Uncommitted changes in a repository show about a second after an edit instead of up to 30 s, and an idle repository runs about a tenth of the git processes it did.
- Repositories Synche creates set `core.autocrlf=input`, so files a Windows device checked out with CRLF do not show as modified.
- Activity also lists the files this device sends, and shows a file as received only once it is on disk.
- The Devices page updates by itself, and a paired device that has not accepted yet says so.
- Release archives have no version in their name, and the macOS ones are `.tar.gz`. Linux binaries now run on glibc 2.31 or newer.
- The web GUI has a new layout: a sidebar with the sync status and this device, a list pane, and a detail pane. Repositories moved into the folder they belong to.
- The whole daemon now lives in one crate, `app`, with the `synche` binary (#76).
- Configuration is written with `toml_edit`, preserves comments, and upgrades the 0.0.x format in place (#81).
- The test suite is cut to contract tables with a per-area test budget; the end-to-end journeys are a shell script outside that budget.

### Removed
- Every 0.0.x module (`domain`, `application`) is deleted; the old config format is migrated, not read (#81, #82).

### Fixed
- Folders with tens of thousands of files sync. Receiving 50,000 files takes minutes; before, it slowed down with every file and did not finish.
- Deleting or moving a folder with an accent or another non-ASCII character in its name takes the files in it along at once. Before, they stayed listed until the next full scan.
- On Windows, a change to a file inside a subfolder syncs within seconds. Before, only files at the top of the folder were noticed and the rest waited for the hourly scan.
- A Windows device refuses names Windows would resolve to another place (a drive letter, a stream, a trailing dot, `git~1`, a device name) and lists the file as failed instead of writing it.
- LAN discovery announces on every network interface. On a computer where a VPN or virtual adapter is the default for multicast, the announcements never reached the LAN and neither device listed the other under Nearby.
- LAN discovery on Windows no longer stops until the next restart after one oversized packet on the network.
- A session no longer runs one database query per version axis before it announces a folder; folders with a long edit history start syncing faster.
- Git branch updates no longer stall on a device without a git `user.email` and with slow DNS. Reflog entries for moves Synche makes now name `Synche`.
- The web GUI loads again: a quoting error in one script stopped every GUI script from running. `just ci` now checks GUI script syntax.
- A silently refused or uncommitted sync batch no longer wedges a folder's exchange: a guard refusal of the current epoch restarts the exchange so the sender re-syncs from the receiver's real progress, a guard failure or a failed index commit publishes a transient paused state until the guard recovers, and a sender that exits on its own announce check is replaced immediately while failed sends are retried on a backoff.
- The `synche` binary compiles again for `x86_64-pc-windows-msvc`: the folder system layer split into a shared surface (`folder/sys/mod.rs`) with `unix.rs` and `windows.rs` halves; on Windows, symlinks become failed needs, the exec bit keeps the last synced value, and directory fsync is a no-op; CI now runs clippy, a build, and `synche --version` on `windows-latest`.
- The `synche` binary compiles again on macOS; CI now runs clippy, the tests and the end-to-end journeys on `macos-latest`.
- A device whose hostname is longer than 64 bytes can connect: its name is cut to what peers accept, where every session used to be refused.
- Linked git worktrees sync when the sync folder is reached through a symlink.
- On macOS, a displaced directory moves to `.synche/displaced` instead of staying in the staging area.
- The macOS installer no longer stops on the space in `~/Library/Application Support`.
- A paired device is dialed as soon as it is trusted, not only once a folder is shared with it, so pairing by device ID reaches the other side and raises its pairing request.
- Tailscale discovery works on Windows through the `tailscaled` named pipe.
- An action that needs a sign-in no longer fails with `HTTP 401`: the GUI asks you to sign in and opens your browser signed in, or takes a one-time ticket when the device has no browser. A **Sign in** button shows while you are signed out.
