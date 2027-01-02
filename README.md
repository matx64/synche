<h1>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/brand/synche-lockup-on-dark.svg">
    <img src="docs/assets/brand/synche-lockup-on-light.svg" alt="Synche" height="64">
  </picture>
</h1>

Synche keeps your work the same on all your computers, git repos included.

Edit on one computer and carry on at another: files, commits, branches and uncommitted changes are already there. Your devices connect directly to each other, over your local network or Tailscale, with no cloud, server or account in between. It runs on Linux, macOS and Windows.

> [!WARNING]
> Synche is alpha software and may lose edits. Use it only with copies of your data.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/screenshots/gui-dark.png">
  <img src="docs/assets/screenshots/gui-light.png" alt="The Folders page: a folder shared with three devices is receiving a file">
</picture>

## What it is for

- **Desktop and laptop:** leave one in the middle of a change and continue on the other, without a "WIP" commit to push and pull.
- **A dev box and your own computer:** code, or let agents work, on the box. Open and run the result on your machine, each worktree included.
- **Testing on another system:** change a project on Linux and build the same files on Windows or macOS, before you commit.
- **Everything else:** notes, documents, photos or any other folder.

Synche is not a backup, because a deletion reaches every device. It is for the computers of one person, not for sharing with a team.

## Git repositories

Most sync tools copy `.git` like any other directory, which can break a repository. Synche never copies it. It moves commits and branches with git itself, and syncs your working files next to them:

- Commits, branch switches and uncommitted edits follow.
- Worktrees follow wherever they are on your disk, and go away when you remove them.
- `.gitignore` is respected, so `node_modules` and build output stay where they are.
- When two devices commit to the same branch, nothing is merged or overwritten. Synche shows how far apart they are.

Each device needs git 2.48 or newer.

## Features

- **In place:** folders sync where they are, and each device picks its own path
- **Direct:** encrypted connections between your devices, and only the ones you pair
- **Discovery:** finds devices on the local network and over Tailscale, or at a fixed address
- **Fast:** changes arrive within seconds, and interrupted transfers resume
- **Conflicts:** when two devices edit the same file, both versions are kept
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

   These commands work from release 0.1.0 on. Until it is out, [build from source](CONTRIBUTING.md#build).

2. The web GUI opens and walks you through the setup. To open it again later:

   ```sh
   synche open
   ```

3. Do the same on a second device. The setup finds it on your network. To pair later, under **Devices**, click **Pair** on one and **Accept** on the other.

4. Share a folder or a repository you already have, under **Folders** or from a terminal:

   ```sh
   cd ~/code/my-project
   synche share
   ```

   On the other device, click **Sync** and choose where to keep it.

`synche update` installs the latest release and `synche uninstall` removes Synche. The [user guide](docs/guide.md) covers git repositories, Tailscale, settings and troubleshooting.

## Documentation

- [User guide](docs/guide.md)
- [Internals](docs/internals.md): the decisions behind the code
- [Contributing](CONTRIBUTING.md)
- [Changelog](CHANGELOG.md)

## License

[MIT](LICENSE)
