<h1>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/brand/synche-lockup-on-dark.svg">
    <img src="docs/assets/brand/synche-lockup-on-light.svg" alt="Synche" height="64">
  </picture>
</h1>

Peer-to-peer sync for your folders and git repos.

Synche keeps the same folders on all your devices. They connect directly to each other, over your local network or Tailscale, with no cloud, server or account in between. Git repositories follow too: commits, branches and worktrees.

> [!WARNING]
> Synche is alpha software and may lose edits. Use it only with copies of your data.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/screenshots/gui-dark.png">
  <img src="docs/assets/screenshots/gui-light.png" alt="The Folders page: a folder shared with three devices is receiving a file">
</picture>

## Features

- **Direct:** encrypted connections between your devices, and only the ones you pair
- **Discovery:** finds devices on the local network and over Tailscale, or at a fixed address
- **Fast:** changes arrive within seconds, and interrupted transfers resume
- **Conflicts:** when two devices edit the same file, both versions are kept
- **Git:** commits, branch switches and linked worktrees follow across devices (Linux and macOS, git 2.48 or newer)
- **Web GUI:** folders, devices, conflicts and activity, on your computer or phone
- **Service:** runs in the background and starts at login, without sudo or administrator rights

## Setup

1. Install Synche.

   Linux and macOS:

   ```sh
   curl -fsSL https://github.com/matx64/synche/releases/latest/download/install.sh | sh
   ```

   Windows, in PowerShell:

   ```powershell
   irm https://github.com/matx64/synche/releases/latest/download/install.ps1 | iex
   ```

   These commands work from release 0.1.0 on. Until it is out, [build from source](docs/BUILD.md).

2. The web GUI opens and walks you through the setup. To open it again later:

   ```sh
   synche open
   ```

3. Do the same on a second device. The setup finds it on your network. To pair later, under **Devices**, click **Pair** on one and **Accept** on the other.

4. Under **Folders**, click **Add** and share the folder with the other device. Click **Sync** there to start.

The [practical example](docs/EXAMPLE.md) covers each step, plus git repositories and Tailscale.

## Documentation

- [Installation](docs/INSTALL.md): the service, Windows, firewall rules, uninstalling
- [Practical example](docs/EXAMPLE.md): two devices, a git repository, Tailscale, configuration
- [Architecture](docs/ARCHITECTURE.md): how it works
- [HTTP API](docs/API.md): endpoints and events
- [Design system](docs/DESIGN.md): tokens, voice and brand assets
- [Changelog](CHANGELOG.md)
- [Contributing](docs/CONTRIBUTING.md)

## License

[MIT](LICENSE)
