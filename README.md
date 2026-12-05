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

**Synche** is an open-source, peer-to-peer file synchronization tool that runs on your own network — like Dropbox or Syncthing, but with no cloud, servers, or accounts. Devices connect directly over encrypted QUIC, on your LAN, over Tailscale, or through static addresses.

> [!WARNING]
> Synche is alpha software and may diverge or lose edits. Use it only with copies of your data — never as the only copy of anything you care about.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="https://github.com/matx64/synche/releases/download/v0.0.6-alpha/ss-dark.png" />
  <source media="(prefers-color-scheme: light)" srcset="https://github.com/matx64/synche/releases/download/v0.0.6-alpha/ss-light.png" />
  <img alt="Synche GUI screenshot" src="https://github.com/matx64/synche/releases/download/v0.0.6-alpha/ss-light.png" />
</picture>

## Features

-   **Peer-to-peer, end-to-end authenticated** — devices connect directly over QUIC with keys pinned to device identities; no cloud, no accounts, no plaintext on the wire.
-   **Discovery that fits your network** — peers find each other over LAN mDNS, through Tailscale, or via static addresses.
-   **Real-time sync** — a file watcher propagates changes within seconds; interrupted transfers resume.
-   **Crash-safe by design** — every write is staged and swapped into place; a crash never corrupts a file it already synced.
-   **Trust you control** — explicit pairing, per-folder vouches for new devices, instant revocation that closes sessions and drops shares.
-   **Web GUI** — pair devices, create folders, accept offers, share, and resolve conflicts from the browser (`synche open`).
-   **Conflict safety** — concurrent edits never overwrite each other; conflicts become named copies you resolve in the GUI.

## Getting Started

> [!NOTE]
> Synche is currently in alpha. It is fully functional but may contain bugs. Please avoid using it with critical data.
>
> Also, check out the **[Practical Example](docs/EXAMPLE.md)** to learn how to synchronize your first folder between two devices.

You can either download a prebuilt binary or build it from source:

-   **[Latest Release](https://github.com/matx64/synche/releases/latest)** (Recommended for most users)
-   **[Build Guide](docs/BUILD.md)** (For developers who want to build from source)

## Documentation & Contributing

-   **[Architecture Guide](docs/ARCHITECTURE.md)** — how Synche works under the hood.
-   **[HTTP API Reference](docs/API.md)** — endpoints and events.
-   **[Design & Brand](docs/DESIGN.md)** — design tokens, logo set, and asset locations.

This project is in active development, and contributions are welcome — see the **[Contributing Guide](docs/CONTRIBUTING.md)**.
