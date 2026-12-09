# Practical Example: Syncing a Project Between Two Devices

This example synchronizes a directory named `my-project` between two devices on the same local network — a laptop and a desktop — first as files, then as a git repository. A [Tailscale](#syncing-over-tailscale) section covers devices that never share a network.

## What You'll Need

- **Two devices** with Synche installed ([download a release](https://github.com/matx64/synche/releases/latest) or [build from source](BUILD.md)).
- Both devices connected to the **same local network** (for example, the same Wi-Fi).

---

### Step 1: Run Synche on both devices

Start Synche on the laptop and on the desktop — from a terminal, or as the per-user service installed by `packaging/install.sh` (see [INSTALL.md](INSTALL.md)). Then sign in to the web GUI on each device:

```sh
synche open
```

`synche open` opens `http://127.0.0.1:42880` in your browser and signs you in. The **Devices** view shows this device's id at the top — that is the id the other device pairs with.

### Step 2: Pair the devices

Devices do not trust each other until they pair. On the laptop's **Devices** view, the desktop appears under **Nearby, not paired** — click **Pair**. The desktop then lists the laptop under **Pairing requests** — click **Accept**. Either side can start the pairing; you can also pair by pasting the other device's id into **Pair by device id**.

### Step 3: Create and share the folder

1.  On the **laptop**, open the **Folders** view and click **Add folder**. Name it `my-project`. Synche creates the directory under the home path (`~/Synche/my-project`) and starts watching it.

    > **Note: Folders and `config.toml`**
    >
    > Folders are not declared in `config.toml`; create and share them in the GUI or through the API (`POST /api/folders` — see [API.md](API.md)). The name must not already exist under the home path: Synche refuses to add a folder over an existing directory. A leftover 0.0.x `[[directory]]` entry is dropped with a warning and the folder is not synced.

2.  On the laptop, in the same **Folders** view, find `my-project`, expand its row, and share it with the desktop — pick the desktop's name in the **Share** control.
3.  On the **desktop**, the folder arrives as an offer: the **Folders** view lists it under **Offers**. Click **Review offer**, keep the suggested name, and click **Accept offer**. If a directory named `my-project` already exists on the desktop, the dialog asks you to confirm merging into it.

### Step 4: Test the synchronization

With the two devices paired and the folder shared, they discover each other and keep the folder equal.

1.  On the **laptop**, create a file inside the folder.
    -   Example: `~/Synche/my-project/notes.txt`

2.  Within moments the file appears on the desktop at the same path.

Any change, edit, or deletion inside `my-project` now follows the same way. When both sides edit the same file while they cannot reach each other, the losing edit is kept as a conflict copy (`notes_CONFLICT_…`) that you resolve in the **Conflicts** view — nothing is silently overwritten.

---

## Syncing over Tailscale

Devices that never share a network can sync through a [Tailscale](https://tailscale.com) tailnet. Both devices join the same tailnet, signed in as the same Tailscale user, and Synche does the rest: it talks to the local Tailscale daemon, learns the tailnet addresses of its peers, and dials them over the sync port.

Pairing works differently here:

- The **Nearby, not paired** list only shows LAN peers, so over Tailscale you pair by id: on one device, open the **Devices** view, click **Pair by device id**, and paste the other device's id. The other device accepts the pairing request as usual.
- **Auto-approve** removes that step for your own devices. Turn it on in **Settings** ("Auto-approve Tailscale devices of the same user") or add to `config.toml` (read again at the next start):

  ```toml
  [tailscale]
  auto_approve_same_user = true
  ```

  When enabled, a connection that arrives on a tailnet address from a device of the same Tailscale user — with no Tailscale tags on either node — is paired automatically instead of asking. Devices introduced this way are still ordinary paired devices: revoke them like any other, and they still need the folder shared with them before anything syncs.

Nothing else changes: create and share the folder as in [Step 3](#step-3-create-and-share-the-folder), and files follow the tailnet instead of the LAN.

---

## Syncing a Git Repository

If the synced folder contains a git repository, Synche syncs the repository itself — objects, branches, worktrees — alongside the working-tree files. The files still travel through the ordinary file engine (uncommitted edits included); nothing under `.git` is ever copied as a file. Both devices need **git 2.48 or newer**; Synche probes for it at startup and warns when it is missing. The git transport runs on Linux and macOS.

Continuing the example, clone a project into the shared folder on the laptop:

```sh
cd ~/Synche/my-project
git clone https://github.com/example/project.git project
```

The repository now lives at `~/Synche/my-project/project`. The desktop builds a repository of its own: Synche runs `git init` in that directory once the files have landed, fetches the objects and refs from the laptop over the Synche connection, and moves HEAD to the laptop's commit. After the files land, `git log` shows the project's history and `git status` is clean. From here on the two repositories stay in step on their own:

- **A commit on the laptop** (`git commit`) reaches the desktop as a fast-forward of the same branch; `git log` there shows the new commit without touching the working tree (the files already arrived through the file engine).
- **A branch switch on the laptop** (`git switch feature`) switches the desktop too. Synche moves refs only — never `git checkout` — so the working tree stays under the file engine's control; the index is refreshed afterwards.
- **A linked worktree on the laptop** (`git worktree add -b render-branch render`, run inside `~/Synche/my-project/project`) appears on the desktop at `~/Synche/my-project/project/render`, with the branch and its files. If the laptop later removes it, the desktop empties the directory through ordinary file deletes but keeps the worktree registered, flagged `not announced by peers` — Synche never removes a worktree on its own.
- **A worktree can stay off the network on one device.** Mark it local-only in the GUI (the API call is `PUT /api/folders/{id}/worktrees/local` with body `{"path": "project/render", "local": true}`) or add to `config.toml` (read again at the next start), naming the worktree path relative to the folder root and the folder's id (lowercase hex, as `GET /api/folders` returns it):

  ```toml
  [[folder.local_worktree]]
  folder = "1a2b3c"
  path = "project/render"
  ```

  A local-only worktree is not announced and its files never leave the device; unmarking publishes it again.
- **If both devices commit to the same branch**, the branch diverges and Synche moves nothing on either side. The GUI lists the branch, the device and the ahead/behind counts (also in `GET /api/folders`, `repos[].diverged`, pushed as a `RepoStateChanged` event). Resolve as usual on one device — `git merge` or `git rebase` there — and the result fast-forwards the other.
- **A `.env` file, or anything else `.gitignore` keeps out of git**, still syncs when a `.worktreeinclude` file at the repository root lists it (gitignore syntax). `.syncheignore` and config ignore patterns still win over it.

---

## Configuration & CLI Flags

Synche reads its settings from `config.toml` in the OS config dir, but ports and the
state location can also be overridden on the command line.

### CLI flags

```
synche [OPTIONS] [COMMAND]

  --config-dir <DIR>       Keep all state (config, data, logs) under DIR;
                           overrides the OS-default directories
  --http-port <PORT>       Port for the web GUI and API (default 42880)
  --sync-port <PORT>       UDP port for the sync transport (default 42882)
  --http-bind <IP>         Address the web GUI binds to (default 127.0.0.1)
  -h, --help               Print help
  -V, --version            Print version

Subcommands:
  open [--paste]           Open the web GUI in your browser and sign in
  reset-identity           Replace this device's identity key (run while stopped)
```

### Configurable ports in `config.toml`

Add an optional `[ports]` block. Any missing field falls back to its default:

```toml
home_path = "/home/user/Synche"

[ports]
http = 42880
sync = 42882
```

**Precedence:** CLI flag > `config.toml` > built-in default. Each port resolves
independently, so overriding only `--http-port` leaves the others on their defaults.

### HTTP bind address in `config.toml`

Add an optional `[http]` block to change the address the web GUI binds to
(same CLI > config > default precedence, via `--http-bind`):

```toml
home_path = "/home/user/Synche"

[http]
bind = "0.0.0.0"
```

The default `127.0.0.1` keeps the GUI and API reachable from the local machine
only. With an unspecified bind (`0.0.0.0`), the GUI is reachable via any of
the machine's IP addresses — including VPN/Tailscale/DHCP addresses that
appear after startup; hostnames (`machine.local`, MagicDNS) stay rejected.
There are no user accounts: endpoints that change trust, sharing, or data —
devices, sharing, offers, deletes, conflicts, worktrees, settings — require a
session cookie that only `synche open` can mint from the API token; creating a
folder and rescanning it are open (see [API.md](API.md)). A non-loopback bind
has no auth and is logged as a warning.

### Running two instances on one host

Because `--config-dir` relocates *all* state (config, data, **and** the persistent
device key), you can run two fully independent instances on a single machine — useful
for testing. Give each a distinct config dir and a non-overlapping port set:

```sh
synche --config-dir /tmp/synche-a --http-port 42880 --sync-port 42882
synche --config-dir /tmp/synche-b --http-port 52880 --sync-port 52882
```
