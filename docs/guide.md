# User guide

- [Install](#install)
- [Pair two devices](#pair-two-devices)
- [Share a folder](#share-a-folder)
- [Conflicts and deletions](#conflicts-and-deletions)
- [Ignore files](#ignore-files)
- [Git repositories](#git-repositories)
- [Sync over Tailscale](#sync-over-tailscale)
- [Open the GUI from another device](#open-the-gui-from-another-device)
- [Configuration](#configuration)
- [Tray icon](#tray-icon)
- [Manage the service](#manage-the-service)
- [Troubleshooting](#troubleshooting)

## Install

Linux and macOS:

```sh
curl -fsSL https://github.com/matx64/synche/releases/latest/download/install.sh | sh
```

Windows, in PowerShell:

```powershell
irm https://github.com/matx64/synche/releases/latest/download/install.ps1 | iex
```

> [!NOTE]
> These commands work from release 0.1.0 on. Until it is out, [build from source](../CONTRIBUTING.md#build) and run `./packaging/install.sh target/release/synche`.

The command downloads the latest release, verifies its checksum, installs it for your user, starts it in the background and opens the web GUI. It needs no `sudo` or administrator rights.

```sh
synche update      # install the latest release and restart
synche uninstall   # stop and remove Synche; settings, data and folders stay
```

To install a certain release, set `SYNCHE_VERSION`:

```sh
curl -fsSL https://github.com/matx64/synche/releases/latest/download/install.sh | SYNCHE_VERSION=0.1.0 sh
```

Each [release archive](https://github.com/matx64/synche/releases/latest) also holds the binary and the scripts, to install without the download: `./packaging/install.sh ./synche`, or `powershell -ExecutionPolicy Bypass -File packaging\install.ps1 synche.exe`.

| | Linux | macOS | Windows |
| --- | --- | --- | --- |
| Binary | `~/.local/bin/synche` | `~/.local/bin/synche` | `%LOCALAPPDATA%\Programs\Synche\synche.exe` |
| Starts at login through | systemd user unit `synche.service` | LaunchAgent `dev.synche` | `Run` entry in the user registry |

Linux needs glibc 2.31 or newer (Debian 11, Ubuntu 20.04 and later). Without a systemd user session, as in some containers and WSL setups, only the binary is installed; start it with `synche`. On a server, run `loginctl enable-linger` so that Synche keeps running after you log out.

## Pair two devices

Install Synche on both. The GUI opens with a short setup; run `synche open` to open it again.

1. On one device, open **Devices**. The other one appears under **Nearby, not paired**. Click **Pair**.
2. On the other device, click **Accept** under **Pairing requests**.

If the device is not listed, click **+ Pair** and paste its id. Select **this device** under **Devices** on the other side to see it.

Devices that are not paired cannot connect to each other. To end a pairing, revoke the device on every device that paired with it.

## Share a folder

1. Under **Folders**, click **Add** and enter the path of a folder you already have, such as `~/code/my-project`. It syncs where it is. Enter only a name to create a new folder in the home folder, `~/Synche` unless you chose another.
2. Click **Share** next to **Shared with** and pick the other device.
3. On the other device, the folder appears under **Available from peers**. Click **Sync**, choose where to keep it there, then **Accept offer**. If that folder exists, Synche asks before it merges the two.

Files put in the folder now appear on the other device.

From a terminal, `synche share` does the first two steps for the current folder:

```sh
cd ~/code/my-project
synche share                  # or: synche share PATH --with laptop
```

Synced folders cannot overlap: to sync a folder that holds one already synced, stop syncing the inner one first. Each folder has to be on one drive. A bare repository, a `.git` directory or a directory that git ignores in the repository around it cannot be a synced folder.

## Conflicts and deletions

When two devices edit the same file before they sync, the newer edit stays and the other one is kept next to it as `notes_CONFLICT_….txt`. Under **Conflicts**, choose which one to keep. When one device edits a file and another deletes it, the edit wins.

Deletions sync like edits. A device that was offline for more than 30 days can bring deleted files back.

If a folder's drive is missing, or its `.synche` directory was deleted, Synche pauses the folder and deletes nothing on the other devices. Reconnect the drive and the folder resumes within a few seconds. If you copied the folder back instead, restart Synche when the copy is done. If `.synche` was deleted, click **Re-adopt** on the folder's page.

Synche is not a backup: a deletion reaches every device.

## Ignore files

| File | Effect |
|---|---|
| `.gitignore` | Matching files do not sync, inside a git repository or not, even when git tracks them |
| `.syncheignore` | The same syntax, for Synche only. It wins over `.gitignore` |
| `.worktreeinclude` | At the root of a git repository: lists files that `.gitignore` excludes but that should sync, such as `.env` |

## Git repositories

Share a repository, or a folder that holds some, and it syncs as a repository: commits, branches, the current branch and worktrees, plus uncommitted edits. Every device needs git 2.48 or newer; without it the folder syncs plain files and shows a warning.

- A commit or a branch switch on one device appears on the others.
- `git worktree add` creates the worktree on every device, wherever its path is. Inside the folder it gets the same path. Outside it, or in a directory that `.gitignore` excludes, the other device puts it in `worktrees/<repository>/<name>` in its home folder.
- `git worktree remove` removes it everywhere, except where it still has files or unfinished work. Deleting or moving its directory by hand, or unplugging its drive, removes nothing elsewhere while git still lists the worktree.
- A branch switch inside an existing worktree stays on that device.
- If two devices commit to the same branch, nothing moves. The folder's page shows how far they are apart. Merge or rebase on one device and the other follows.
- Deleting a branch affects that device only. Delete it while Synche runs, or it comes back from the other devices.
- Staged changes, stashes, tags, submodules and bare repositories do not sync.
- To keep a worktree on one device, mark it **Local only** on the page of its repository's folder.

## Sync over Tailscale

Devices on the same [Tailscale](https://tailscale.com) network and signed in as the same user find each other anywhere. Pair them by id: **Nearby** lists devices on the local network only.

To skip the **Accept** step between your own devices, turn on **Auto-approve Tailscale devices of the same user** in **Settings** on the device that would accept. You still click **+ Pair** on the other one, and folders still have to be shared.

This works on Linux and Windows. On macOS, or for a tagged node or one of another user, give the device's address in [`config.toml`](#configuration).

## Open the GUI from another device

The GUI is at `http://127.0.0.1:42880` and only this computer can reach it. To reach it from your phone, set `bind = "0.0.0.0"` under `[http]` in `config.toml` and open `http://<ip address>:42880`. Use the address, not a hostname. There is no encryption and anyone who can reach the page can see names and file paths, so do this on trusted networks only.

From another device or another user account you can only look and rescan until you sign in. To sign in, click **Sign in**, run `synche open --paste` on the computer where Synche runs, and paste the ticket. Sign in again after Synche restarts. On Windows with `0.0.0.0`, the computer itself has to sign in too: run `synche open`.

## Configuration

Most settings are under **Settings**. The rest are in `config.toml`; restart Synche after you edit it.

| | Linux | macOS | Windows |
| --- | --- | --- | --- |
| `config.toml` | `~/.config/synche` | `~/Library/Application Support/synche` | `%APPDATA%\synche` |
| Logs | `~/.local/share/synche/logs` | `~/Library/Application Support/synche/logs` | `%APPDATA%\synche\logs` |

```toml
home_path = "/home/me/Synche"
tray = true                     # icon in the system tray

[ports]
http = 42880                   # web GUI
sync = 42882                   # UDP, between devices

[http]
bind = "127.0.0.1"             # address of the web GUI

[network]
relays = "off"                 # "off", "n0" or a relay URL; devices still need a direct address
mdns = true                    # find devices on the local network

[tailscale]
auto_approve_same_user = false

[[device]]                     # Synche writes these when you pair
id = "<device id>"
name = "laptop"
addresses = ["192.168.1.10:42882"]   # optional: a fixed address to try
```

`--http-port`, `--sync-port` and `--http-bind` override the file. `--config-dir DIR` keeps the configuration, data and logs under `DIR`. `synche --help` lists everything.

## Tray icon

Synche shows an icon in the system tray, or in the menu bar on macOS. Its menu says what Synche is doing, lists pairing requests, offered folders and conflicts, opens the GUI and quits Synche. On Linux and Windows, clicking the icon opens the GUI.

A dot on the icon means that something needs you: red for an error or a stopped folder, violet for a conflict, green for a pairing request or an offered folder. macOS shows the icon and the dot in one color. A gray icon means that no device is connected or that files are waiting for one.

After you quit, Synche starts again at the next login, or with the start command [below](#manage-the-service).

To hide the icon, set `tray = false` at the top of `config.toml`. GNOME needs the [AppIndicator extension](https://extensions.gnome.org/extension/615/appindicator-support/), which Ubuntu includes.

## Manage the service

**Linux**

```sh
systemctl --user status synche
systemctl --user restart synche
systemctl --user stop synche
systemctl --user start synche
```

**macOS**

```sh
launchctl print gui/$(id -u)/dev.synche           # status
launchctl kickstart -k gui/$(id -u)/dev.synche    # restart
launchctl bootout gui/$(id -u)/dev.synche         # stop
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/dev.synche.plist   # start after a stop
launchctl kickstart gui/$(id -u)/dev.synche       # start after Quit in the menu bar
```

**Windows**

```powershell
Get-Process synche                                                       # status
Stop-Process -Name synche                                                # stop
conhost.exe --headless "$env:LOCALAPPDATA\Programs\Synche\synche.exe"    # start
```

On Linux and macOS the service restarts Synche if it fails. On Windows it starts again at the next sign-in.

## Troubleshooting

- **Devices do not find each other.** Allow inbound UDP on ports 42882 and 5353. On Windows, allow `synche` on private networks and make sure that the network is not set to Public. Otherwise pair by id, over Tailscale or with a fixed address.
- **Windows blocks `synche.exe`** (`os error 4551`). Smart App Control refuses unsigned programs. Turn it off, or run Synche in WSL.
- **A device shows "duplicated identity".** Two computers run with the same copied Synche data. On the copy, not on the device that shows the message, stop Synche, run `synche reset-identity`, start it and pair again.
- **Before you restore a synced folder from a backup,** stop Synche. Files deleted since the backup come back on every device.
- **Anything else:** the folder's page lists errors, and the logs have the details. Please [open an issue](https://github.com/matx64/synche/issues).
