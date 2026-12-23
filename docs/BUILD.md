# Build and Run Synche from source

This guide provides instructions on how to build, run, and configure **Synche** from source.

> [!IMPORTANT]
> The `main` branch is used for active development and may be unstable. For a stable version, please use one of the [published releases](https://github.com/matx64/synche/releases).

## Prerequisites

To build Synche from source, you will need:

- [Rust](https://www.rust-lang.org/tools/install) (version **1.94** or later — the project MSRV, kept in `rust-version` in `app/Cargo.toml`; `rust-toolchain.toml` tracks stable)
- [Git](https://git-scm.com/downloads)
- [Just](https://github.com/casey/just) (optional but recommended — see the development recipes below)

Synche is cross-platform and supports Linux, macOS, and Windows.

## Build Instructions

First, clone the repository and navigate into the project directory. Then, build the project in release mode for optimal performance.

```sh
git clone https://github.com/matx64/synche.git
cd synche
cargo build --release
```

The compiled binary will be available at `target/release/synche`.

## Development

`just` exposes the common workflow (see `justfile`):

```sh
just fmt         # cargo fmt --all
just lint        # cargo clippy --all-targets --locked, -D warnings
just test        # cargo test -p synche --locked
just test-budget # test-count budget (.config/test-budget)
just deny        # cargo deny check (advisories, licenses, bans, sources)
just e2e         # end-to-end journeys against two release binaries (scripts/e2e.sh)
just gui-check   # syntax check of the GUI scripts (needs Node.js)
just ci          # fmt, lint, GUI check, test budget, tests, deny — the same gate CI enforces
```

Running `cargo deny check` locally requires `cargo-deny` (`cargo binstall -y cargo-deny`, or `cargo install cargo-deny`).

## Running Synche

To run the application, execute the binary from any directory (the web assets are embedded in it):

```sh
./target/release/synche
```

Once running, you can access the web interface at **`http://127.0.0.1:42880`** (bound to `127.0.0.1` only; use `--http-bind <ip>` to expose it on the LAN — endpoints that change trust, sharing, or data require a session cookie that only the device's own user can get, with **Sign in** or `synche open`, see [API.md](API.md); hostname access like `machine.local` stays blocked, and an unspecified bind accepts any of the machine's IP addresses) to configure your synchronized folders, home path and monitor connected devices.

## Configuration

The first time you run Synche, it will automatically generate a `config.toml` file. This file is located in the standard configuration directory for your operating system:

- **Linux**: `$XDG_CONFIG_HOME/synche` or `$HOME/.config/synche`
- **macOS**: `$HOME/Library/Application Support/synche`
- **Windows**: `%APPDATA%\synche`

### `config.toml` Example

Here is an example configuration file with explanations for each setting.

```toml
# The root directory where your synchronized folders will be stored.
# If not specified, Synche defaults to:
# - Unix: $HOME/Synche
# - Windows: C:\Users\<User>\Synche
home_path = "/home/matx/Synche"

# Optional: the web GUI and API port (default 42880) and the UDP sync
# transport port (default 42882).
[ports]
http = 42880
sync = 42882

# Optional: the address the web GUI binds (default "127.0.0.1").
# [http]
# bind = "0.0.0.0"

# Optional network settings: relays ("off" (default), "n0", or a relay URL)
# and LAN discovery over mDNS (on unless set to false).
# [network]
# relays = "off"
# mdns = true

# Optional: pair devices of the same Tailscale user automatically.
# [tailscale]
# auto_approve_same_user = true

# Paired devices are recorded here by Synche; add a static address to dial
# a peer that LAN/Tailscale discovery cannot find.
# [[device]]
# id = "<52-character device id>"
# name = "laptop"
# addresses = ["192.168.1.10:42882"]
```

Folders are not declared in `config.toml`; create and share them in the web GUI
or through the API (see [EXAMPLE.md](EXAMPLE.md)).

**Note:** `config.toml` is read at startup — restart Synche for file changes to
take effect. Changes made in the GUI apply immediately.

## Feedback

Your feedback is very important at this stage. If you encounter issues or unexpected behavior, please [open an issue](https://github.com/matx64/synche/issues).
