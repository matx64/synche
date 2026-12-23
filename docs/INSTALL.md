# Synche Installation

## 1. Installation

> [!NOTE]
> The install commands work from release 0.1.0 on. Until it is out, [build from source](BUILD.md) and pass the binary to the script: `./packaging/install.sh target/release/synche`.

**Linux and macOS**

```sh
curl -fsSL https://github.com/matx64/synche/releases/latest/download/install.sh | sh
```

**Windows** (PowerShell, no administrator rights)

```powershell
irm https://github.com/matx64/synche/releases/latest/download/install.ps1 | iex
```

The command downloads the latest release for your system, verifies its SHA256 checksum, installs it for your user, starts it in the background and opens the web GUI, signed in. Run the same command again to update: your configuration, data and synced folders stay as they are.

| | Linux | macOS | Windows |
| --- | --- | --- | --- |
| Binary | `~/.local/bin/synche` | `~/.local/bin/synche` | `%LOCALAPPDATA%\Programs\Synche\synche.exe` |
| Starts at login through | systemd user unit `synche.service` | LaunchAgent `dev.synche` | `Run` entry in the user registry |
| On your `PATH` | the script prints the line to add if needed | the script prints the line to add if needed | added for you, in new terminals |

Linux builds need glibc 2.31 or newer (Debian 11, Ubuntu 20.04 and later). Without a systemd user session, as in some WSL setups and containers, only the binary is installed; start it with `synche`. On a server, run `loginctl enable-linger` so Synche keeps running after you log out.

**From a downloaded archive or your own build**: each [release archive](https://github.com/matx64/synche/releases/latest) holds the binary and the same scripts. Pass the binary to install that one:

```sh
./packaging/install.sh ./synche
```

```powershell
powershell -ExecutionPolicy Bypass -File packaging\install.ps1 synche.exe
```

**Windows Smart App Control** blocks unsigned executables, including `synche.exe` and the build scripts `cargo` compiles (`os error 4551`). Turn Smart App Control off, or run Synche in WSL.

## 2. Running Synche

To run Synche in a terminal instead of the background, start `synche` and stop it with `Ctrl+C`. In both cases:

-   The Web GUI is available at **`http://127.0.0.1:42880`** and is reachable from the local machine only. To expose the GUI on your LAN, start Synche with `--http-bind 0.0.0.0` (or set `[http] bind` in `config.toml`) — the GUI is then reachable via the machine's IP addresses (e.g. `http://192.168.1.10:42880`), including addresses that appear after startup (VPN, Tailscale); accessing it by hostname (e.g. `machine.local`) stays blocked. The API has no user accounts: endpoints that change trust, sharing, or data work only for the user Synche runs as, or after signing in with a ticket from that user (see [API.md](API.md)); still, expose it only on a trusted network.
-   Synche home directory is created by default at: `~/Synche` (Unix) or `C:\Users\<User>\Synche` (Windows).
-   Open the URL in a browser on the same computer and it works, with nothing to sign in to. The first visit starts a short setup: home folder, pairing, first folder. **Settings** can run it again.
-   From another device or another account on the computer, the GUI is read-only until you sign in: press **Sign in**, run the command it shows (`synche open --paste`) on the device where Synche runs, and paste the ticket it prints. You sign in again after Synche restarts. On Windows with `--http-bind 0.0.0.0`, the computer itself needs this too, or `synche open`.

### Firewall

Peer-to-peer sync requires inbound UDP traffic on `42882` (the sync transport, QUIC); LAN discovery speaks standard mDNS multicast (UDP 5353). The web GUI (`42880`) binds to `127.0.0.1` only, so it needs no firewall rule unless you expose it with `--http-bind`. On Windows, allow `synche` on private networks when the firewall asks; LAN discovery stays empty when that prompt was dismissed or the network is set to Public.

## 3. What the service does

-   **Linux**: systemd restarts Synche whenever it exits, except after `systemctl --user stop`. The unit applies conservative sandboxing: no new privileges, private `/tmp`, the system read-only with `$HOME` and `$XDG_RUNTIME_DIR` writable. Your synced folders, wherever `home_path` points inside your home, stay fully accessible.
-   **macOS**: launchd restarts Synche whenever it exits, until the agent is booted out.
-   **Windows**: Synche starts at sign-in without a window. Nothing restarts it if it exits.

The scripts never use `sudo` or administrator rights and never touch system paths.

## 4. Managing the service

**Linux** (systemd user unit `synche.service`):

```sh
systemctl --user status synche      # status
systemctl --user restart synche     # restart (e.g. after editing config.toml)
systemctl --user stop synche        # stop
journalctl --user -u synche -f      # service output
```

Synche's own daily-rotated logs are written to `~/.local/share/synche/logs` (or `$XDG_DATA_HOME/synche/logs`).

**macOS** (LaunchAgent `dev.synche`):

```sh
launchctl print gui/$(id -u)/dev.synche         # status
launchctl kickstart -k gui/$(id -u)/dev.synche  # restart (e.g. after editing config.toml)
launchctl bootout gui/$(id -u)/dev.synche       # stop (bootstrap again to start)
```

Service output goes to `~/Library/Logs/Synche/synche.out.log` and `synche.err.log`; Synche's own daily-rotated logs are written to `~/Library/Application Support/synche/logs`.

**Windows**:

```powershell
Get-Process synche                                                              # status
Stop-Process -Name synche                                                       # stop
conhost.exe --headless "$env:LOCALAPPDATA\Programs\Synche\synche.exe"           # start
```

Synche's own daily-rotated logs are written to `%APPDATA%\synche\logs`.

## 5. Uninstalling

Linux and macOS:

```sh
curl -fsSL https://github.com/matx64/synche/releases/latest/download/install.sh | sh -s -- --uninstall
```

Windows:

```powershell
& ([scriptblock]::Create((irm https://github.com/matx64/synche/releases/latest/download/install.ps1))) -Uninstall
```

This stops Synche and removes its startup entry and the binary. It never deletes your configuration (`config.toml`), Synche's data (identity key, API token, sync store, its own logs) or your synced folders — remove those yourself if you truly want a wipe.

## 6. Configuration

On the first run, a `config.toml` file is created in the standard OS configuration directory:

-   **Linux**: `$XDG_CONFIG_HOME/synche` or `$HOME/.config/synche`
-   **macOS**: `$HOME/Library/Application Support/synche`
-   **Windows**: `%APPDATA%\synche`

You can edit this file to set `home_path`, ports, and network or device settings; folders and sharing are managed in the Web GUI. `config.toml` is read at startup — restart for file changes to take effect (changes made in the GUI apply immediately).
