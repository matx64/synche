# Synche Installation

This guide covers the installation of **Synche** from a prebuilt binary.

## 1. Installation

1.  Download the latest release from the [**GitHub Releases page**](https://github.com/matx64/synche/releases/latest).
2.  Extract the archive to a permanent location (e.g., `~/synche`, `/Applications/synche`, `C:\Tools\Synche`). The archive contains a single self-contained executable — the web GUI is embedded in the binary.

3.  **(Optional)** To run `synche` from any terminal, put it on your `PATH`.
    -   **Linux/macOS**: copy it to `~/.local/bin` (the location the service installer below uses):
        ```sh
        mkdir -p ~/.local/bin && cp synche ~/.local/bin/
        ```
    -   **Windows**: Add the Synche directory to your `Path` environment variable.

## 2. Running Synche

Start the application from your terminal:

```sh
synche
```

-   The Web GUI is available at **`http://localhost:42880`** and is reachable from the local machine only. To expose the GUI on your LAN, start Synche with `--http-bind 0.0.0.0` (or set `[http] bind` in `config.toml`) — the GUI is then reachable via the machine's IP addresses (e.g. `http://192.168.1.10:42880`), including addresses that appear after startup (VPN, Tailscale); accessing it by hostname (e.g. `machine.local`) stays blocked. The API has no user accounts: endpoints that change trust, sharing, or data require a session cookie that only `synche open` can mint from the API token (see [API.md](API.md)); still, expose it only on a trusted network.
-   Synche home directory is created by default at: `~/Synche` (Unix) or `C:\Users\<User>\Synche` (Windows).
-   Opening the GUI URL directly shows everything read-only; actions such as pairing a device answer `HTTP 401` until you sign in. Run `synche open` in a second terminal (`cargo run -p synche -- open` from a source checkout) to open the GUI signed in.
-   Stop the process with `Ctrl+C`.

**Windows Smart App Control** blocks unsigned executables, including the build scripts `cargo` compiles and an unsigned `synche.exe` (`os error 4551`). Turn Smart App Control off, or build and run Synche in WSL.

**Windows**: there is no service installer. Start `synche.exe` manually (double-click or from a terminal); to start it at logon, create a Task Scheduler entry — e.g. `schtasks /create /tn Synche /tr "C:\Tools\Synche\synche.exe" /sc onlogon` or use the Task Scheduler GUI — and stop it by ending the `synche.exe` process (Task Manager).

### Firewall

Peer-to-peer sync requires inbound UDP traffic on `42882` (the sync transport, QUIC); LAN discovery speaks standard mDNS multicast (UDP 5353). The web GUI (`42880`) binds to `127.0.0.1` only, so it needs no firewall rule unless you expose it with `--http-bind`. On Windows, allow `synche` on private networks when the firewall asks; LAN discovery stays empty when that prompt was dismissed or the network is set to Public.

## 3. Running as a service (Linux and macOS)

From the extracted release archive, or from a Synche checkout (any directory containing the `packaging/` folder), run the installer with the path to the binary:

```sh
./packaging/install.sh ./synche
```

The script:

-   installs the binary to `~/.local/bin/synche` (mode 0755);
-   **Linux**: copies a systemd **user** unit to `~/.config/systemd/user/synche.service` and starts it (`systemctl --user`); systemd restarts Synche whenever it exits, except after `systemctl --user stop`. The unit runs Synche with conservative sandboxing: no new privileges, private `/tmp`, the system read-only with `$HOME` and `$XDG_RUNTIME_DIR` writable — your synced folders, wherever `home_path` points inside your home, stay fully accessible.
-   **macOS**: writes a LaunchAgent (`dev.synche`) to `~/Library/LaunchAgents/` and boots it; launchd restarts Synche whenever it exits, until the agent is booted out.
-   never uses `sudo` and never touches system paths; running it twice is safe — a reinstall replaces the binary and restarts the service so it runs the new version.

Sign in with `synche open` (add `~/.local/bin` to your `PATH` if needed); the GUI is at `http://127.0.0.1:42880`, local-only like the manual run.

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

**Windows**: not applicable — start `synche.exe` manually (see section 2).

## 5. Uninstalling

```sh
packaging/install.sh --uninstall
```

This stops and disables the service, removes the installed unit/plist and deletes `~/.local/bin/synche`. It never deletes your configuration (`config.toml`), Synche's data (identity key, API token, sync store, its own logs) or your synced folders — remove those yourself if you truly want a wipe.

## 6. Configuration

On the first run, a `config.toml` file is created in the standard OS configuration directory:

-   **Linux**: `$XDG_CONFIG_HOME/synche` or `$HOME/.config/synche`
-   **macOS**: `$HOME/Library/Application Support/synche`
-   **Windows**: `%APPDATA%\synche`

You can edit this file to set `home_path`, ports, and network or device settings; folders and sharing are managed in the Web GUI. `config.toml` is read at startup — restart for file changes to take effect (changes made in the GUI apply immediately).
