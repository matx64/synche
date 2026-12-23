default:
    @just --list

fmt:
    cargo fmt --all

fmt-check:
    cargo fmt --all -- --check

lint:
    cargo clippy -p synche --all-targets --locked -- -D warnings

gui-check:
    sh scripts/gui-check.sh

test:
    cargo test -p synche --locked

test-budget:
    sh scripts/test-budget.sh

deny:
    cargo deny check

e2e binary="target/release/synche":
    cargo build --release
    scripts/e2e.sh {{binary}}

ci: fmt-check lint gui-check test-budget test deny

dev:
    #!/bin/sh
    if ! command -v watchexec >/dev/null 2>&1; then
        echo "'just dev' requires watchexec. Install it first: https://github.com/watchexec/watchexec#installation" >&2
        exit 1
    fi
    exec watchexec --watch app --watch gui/index.html --ignore target --restart "cargo run -p synche"

setup-hooks:
    git config core.hooksPath .githooks
    @echo "Git hooks installed. Run 'just setup-hooks' once after cloning."
