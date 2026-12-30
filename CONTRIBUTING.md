# Contributing

Bug reports, ideas and pull requests are welcome. For a larger change, [open an issue](https://github.com/matx64/synche/issues) first so we can agree on the direction.

## Build

You need stable [Rust](https://rustup.rs) (1.94 or newer) and git. [Just](https://github.com/casey/just), Node.js and [cargo-deny](https://github.com/EmbarkStudios/cargo-deny) run the checks.

```sh
git clone https://github.com/matx64/synche.git
cd synche
just setup-hooks
cargo build --release    # target/release/synche
```

The web GUI is embedded in the binary: build again after you change it.

## Run

A development build uses your real settings and `~/Synche`. To keep it away from them, give it its own directory with its own home folder and ports:

```sh
mkdir -p /tmp/synche-a/config
echo 'home_path = "/tmp/synche-a/home"' > /tmp/synche-a/config/config.toml
cargo run -p synche -- --config-dir /tmp/synche-a --http-port 43880 --sync-port 43882
```

Start a second one with another directory and other ports to test syncing on one computer.

## Check

```sh
just ci     # format, lint, GUI syntax, test budget, tests, dependencies
just e2e    # two real instances syncing files and git repositories
```

CI runs both on Linux, clippy, tests and e2e on macOS, and clippy, a build and e2e on Windows.

The test suite is small on purpose, and `.config/test-budget` caps it. Test a contract (data loss, trust, the wire format, HTTP auth) by adding a row to the table that covers it. Only the maintainer raises the budget.

## Pull requests

- Keep each one to a single change, and say how you saw it work. Add screenshots when the GUI changes.
- Update the docs that describe what you changed, and add a line to [CHANGELOG.md](CHANGELOG.md) when users will notice.
- [AGENTS.md](AGENTS.md) has the rules for people and coding agents. [docs/internals.md](docs/internals.md) explains the decisions behind the code.
