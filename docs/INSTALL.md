# Synche Installation

This guide covers the installation of **Synche** from a prebuilt binary.

## 1. Installation

1.  Download the latest release from the [**GitHub Releases page**](https://github.com/matx64/synche/releases/latest).
2.  Extract the archive to a permanent location (e.g., `~/synche`, `/Applications/synche`, `C:\Tools\Synche`). The archive contains a single self-contained executable — the web GUI is embedded in the binary.

3.  **(Optional)** To make the executable available system-wide, add it to your `PATH`.
    -   **Linux/macOS**: Create a symbolic link.
        ```sh
        # Adjust the path to where you extracted Synche
        sudo ln -s ~/synche /usr/local/bin/synche
        ```
    -   **Windows**: Add the Synche directory to your `Path` environment variable.

## 2. Running Synche

Start the application from your terminal:

```sh
synche
```

-   The Web GUI is available at **`http://localhost:42880`** and is reachable from the local machine only. To expose the GUI on your LAN, start Synche with `--http-bind 0.0.0.0` (or set `[http] bind` in `config.toml`) — the GUI is then reachable via the machine's IP addresses (e.g. `http://192.168.1.10:42880`), including addresses that appear after startup (VPN, Tailscale); accessing it by hostname (e.g. `machine.local`) stays blocked. The API has no user accounts: mutating endpoints require a session cookie that only `synche open` can mint from the API token (see [API.md](API.md)); still, expose it only on a trusted network.
-   Synche home directory is created by default at: `~/Synche` (Unix) or `C:\Users\<User>\Synche` (Windows).
-   Stop the process with `Ctrl+C`.

### Firewall

Peer-to-peer sync requires inbound UDP traffic on `42882` (the sync transport, QUIC); LAN discovery speaks standard mDNS multicast (UDP 5353). The web GUI (`42880`) binds to `127.0.0.1` only, so it needs no firewall rule unless you expose it with `--http-bind`.

## 3. Configuration

On the first run, a `config.toml` file is created in the standard OS configuration directory:

-   **Linux**: `$XDG_CONFIG_HOME/synche` or `$HOME/.config/synche`
-   **macOS**: `$HOME/Library/Application Support/synche`
-   **Windows**: `%APPDATA%\synche`

You can edit this file to set `home_path`, ports, and network or device settings; folders and sharing are managed in the Web GUI. `config.toml` is read at startup — restart for file changes to take effect (changes made in the GUI apply immediately).
