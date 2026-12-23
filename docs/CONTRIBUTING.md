# Contributing & Feedback

**Synche** is in active development, and contributions are welcome. There are multiple **[issues](https://github.com/matx64/synche/issues)** opened but if you find a bug, have a feature request, or want to contribute, please open an issue or submit a pull request.

## Roadmap

The roadmap below outlines the high-level goals and major milestones for the project. Please check the [Issues](https://github.com/matx64/synche/issues) to see if work has already started, or open a new discussion to coordinate with the maintainers. We also welcome smaller improvements, bug fixes, and documentation updates not explicitly listed here.

-   [x] Local network device discovery (mDNS)
-   [x] File watcher and P2P sync over QUIC (iroh)
-   [x] Version vectors for conflict resolution and integrity checks
-   [x] SQLite persistence for metadata
-   [x] `.gitignore` support
-   [x] Web GUI
-   [ ] General Alpha improvements
-   [ ] Transfer file blocks instead of the whole file
-   [ ] Performance and resource optimization

## Development Workflow

Synche is primarily written in Rust with a simple web frontend.

### Prerequisites

- [Rust and Cargo](https://rustup.rs/) (version 1.94 or later — see `rust-version` in `app/Cargo.toml`)
- [Git](https://git-scm.com/downloads)
- [Just](https://github.com/casey/just) (runs the development recipes and the pre-commit hook)
- [Watchexec](https://github.com/watchexec/watchexec) (optional, only for `just dev`)
- [cargo-deny](https://github.com/EmbarkStudios/cargo-deny) (optional locally; required for `just deny`, enforced by CI)

Check the [Build Guide](BUILD.md). Optionally, you can use `watchexec + just` tools for iterating during development, by executing `just dev` in your terminal.

### Making Changes

1.  Create a new branch for your feature or fix:
    ```bash
    git checkout -b feature/my-new-feature
    ```
2.  Implement your changes.
3.  Run the full gate (same as CI):
    ```bash
    just ci
    ```
    The individual recipes are `just fmt` (format), `just lint` (clippy), `just gui-check` (GUI script syntax, needs Node.js), `just test-budget` (test-count ratchet), `just test` (test suite), and `just deny` (dependency advisories/licenses).

> The `pre-commit` git hook (`just setup-hooks`) runs `just fmt-check lint`
> locally on every commit for fast feedback. The full `just ci` gate is
> enforced by CI (`.github/workflows/ci.yml`) on pull requests and pushes to `main`.

## Pull Request Process

1.  Update the documentation if you are changing functionality.
2.  Add a test only when it protects a contract (see `AGENTS.md`). The
    test-count budget in `.config/test-budget` is a ratchet: adding a test
    requires deleting or merging one first, and only the maintainer raises it.
3.  Ensure `just ci` passes locally; CI runs the same gate on your pull request.
4.  Push your branch to your fork and submit a Pull Request to the `main` branch of the `matx64/synche` repository.
5.  Provide a clear description of the changes and link to any relevant issues.
