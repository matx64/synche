<p align="center">
    <picture>
        <source
            media="(prefers-color-scheme: dark)"
            srcset="docs/assets/brand/synche-lockup-on-dark.svg"
        />
        <img
            alt="Synche"
            src="docs/assets/brand/synche-lockup-on-light.svg"
            width="280"
        />
    </picture>
</p>

<p align="center">
    <strong>Peer-to-peer sync for your folders and git repos.</strong><br>
    No cloud, no servers, no accounts.
</p>

**Synche** is an open-source sync tool that runs on your own network: devices connect directly over encrypted QUIC — on the LAN, over Tailscale, or through static addresses — and keep folders and git repositories equal, with no server in between.

> [!WARNING]
> Synche is alpha software and may diverge or lose edits. Use it only with copies of your data — never as the only copy of anything you care about.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/screenshots/gui-dark.png" />
  <source media="(prefers-color-scheme: light)" srcset="docs/assets/screenshots/gui-light.png" />
  <img alt="Synche GUI showing the Folders view" src="docs/assets/screenshots/gui-light.png" />
</picture>

## Features

-   **Direct and encrypted** — devices sync over QUIC (iroh) with keys pinned to device identities; nothing passes through a server, and no plaintext touches the wire.
-   **Discovery that fits your network** — peers find each other over LAN mDNS, through Tailscale, or via static addresses in `config.toml`.
-   **Pairing you control** — devices pair explicitly from the GUI; Tailscale devices of the same user can be auto-approved; revocation closes sessions and drops shares immediately.
-   **Crash-safe, near-real-time sync** — a file watcher propagates changes within seconds; every write is staged and swapped into place, so a crash never corrupts a file it already synced, and interrupted transfers resume.
-   **Conflicts become copies** — concurrent edits never overwrite each other; the losing edit becomes a named conflict copy you resolve in the GUI.
-   **Git repositories follow across devices** — commits, branch switches, and linked worktrees made on one device move the same repository on the others; working-tree files travel through the file engine, objects and refs through `git fetch` (git 2.48 or newer on both devices; the git transport runs on Linux and macOS).
-   **Web GUI** — one page served by the daemon: pair devices, add and share folders, accept offers, watch repositories, resolve conflicts, change settings.
-   **Per-user service** — `packaging/install.sh` registers a systemd user unit (Linux) or LaunchAgent (macOS) that starts Synche at login and restarts it when it exits; no sudo, no system paths.

## Quick start

1.  **Get the binary.** Download a [release](https://github.com/matx64/synche/releases/latest) or [build from source](docs/BUILD.md) (`cargo build --release`; the binary lands at `target/release/synche`).
2.  **Install it as a per-user service.** Extract the release archive (or use a source checkout) and run `./packaging/install.sh ./synche` from inside it — the binary is installed to `~/.local/bin/synche` and a systemd user unit (Linux) or LaunchAgent (macOS) keeps it running. The [installation guide](docs/INSTALL.md) covers manual runs, Windows, and firewall rules.
3.  **Sign in.** Run `synche open` — it opens the web GUI in your browser and signs you in (`synche open --paste` prints a sign-in URL and ticket instead).
4.  **Add a folder.** In the GUI, click **Add folder** and give it a name; Synche creates the directory under the home path (default `~/Synche`) and starts syncing it.
5.  **Pair a second device.** Install Synche there too. On the LAN it shows up under **Nearby, not paired** — click **Pair** and accept the request on the other device. Share your folder with it; the other device reviews and accepts the offer, and the files start moving.

The **[Practical Example](docs/EXAMPLE.md)** walks through every step, including syncing a git repository and running over Tailscale.

## Documentation

-   [Installation](docs/INSTALL.md) — prebuilt binaries, the per-user service, uninstalling.
-   [Practical Example](docs/EXAMPLE.md) — two devices, pairing, sharing, a git repository, Tailscale.
-   [Architecture Guide](docs/ARCHITECTURE.md) — how Synche works under the hood.
-   [HTTP API Reference](docs/API.md) — endpoints and SSE events.
-   [Design System](docs/DESIGN.md) — tokens, voice, and brand assets.
-   [Changelog](CHANGELOG.md) — what changed between releases.

Contributions are welcome — see the [Contributing Guide](docs/CONTRIBUTING.md).
