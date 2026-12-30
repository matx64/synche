# AGENTS.md

Synche is peer-to-peer sync for folders and git repositories: one Rust binary with an embedded web GUI, for Linux, macOS and Windows.

## Never compromise

- **No data loss.** Every losing edit stays as a conflict copy. When in doubt, pause or keep both; never delete or overwrite.
- **Git is a first-class citizen.** Repositories and worktrees follow across devices without surprises, and the user's own git commands always win.
- **Fast and quiet.** Changes appear at once, and an idle Synche does no work.
- **Nothing in between.** No account, server or sign-in for the owner. Only paired devices get in.

## Protect the running app

The maintainer runs a real Synche on this machine: ports 42880 and 42882, folders in `~/Synche`.

- Never stop it, write to its folders, configuration or data, or pair with real devices.
- Never run the installers here; use a container.
- Test with throwaway instances through the `verify-synche` skill. `--config-dir` alone still syncs `~/Synche`: the instance needs its own `config.toml` with `home_path`.

## Where things are

| Path | What |
|---|---|
| `app/src/` | The crate; [docs/internals.md](docs/internals.md#map) maps the modules |
| `gui/` | Web GUI: static HTML, plain scripts, no build step |
| `packaging/` | Installers and service files |
| `scripts/e2e.sh` | Two real instances syncing files and git |
| `.agents/skills/verify-synche/` | Launch and drive the app |

**Read the matching section of [docs/internals.md](docs/internals.md) before you change versions, exchange, disk writes, trust, git or HTTP auth.** It holds the constraints that are easy to break and hard to notice.

## Commands

- `just ci` is the gate: format, clippy, GUI syntax, test budget, tests, cargo-deny. All green before a change is done.
- `cargo test -p synche <name>` runs matching tests.
- `just e2e` for changes to sync, git, startup or shutdown.
- Windows must compile. From Linux, with `llvm-ar` on `PATH`: `cargo xwin clippy -p synche --target x86_64-pc-windows-msvc --all-targets --locked -- -D warnings`.

## Code

- No code comments. No `#[allow(...)]` without the maintainer's approval; fix the cause.
- `expect("<why>")` only for what cannot fail. Input, disk and peer data return errors. Take std locks through `util::sync`.
- The folder actor is the only writer of a folder. User files change only through `folder::commit`.
- One rule, one place. Use these instead of writing another: `.git` and reserved names in `git`, running git in `git::service::command`, version merges and hostile-peer rules in `model`, marker decisions in `folder::marker`, admission in `identity::TrustStore`, guard and sign-in in `http::server`, `http::auth` and `http::owner`, conflict names and disk paths in `util::paths`, content hashes in `util::hash`.
- Platform code for files and the git helper stays in `folder/sys` and `git/service/sys`.
- Wire messages are frozen per version: add a message behind a capability instead of changing a struct.
- A new dependency has to pass `just deny`.

## Web GUI

- Colors, type, spacing and radii come from `gui/static/tokens.css`. Green means in sync or an action that starts it, violet a conflict, crimson an error, a pause or a destructive action.
- Lists render from the JSON API and refetch on events. Calls go through `requestApi` in `api_feedback.js`.
- It works from 390 px wide, in light and dark, with the keyboard. Icons are the shared inline SVG set, never emoji.
- Text is plain and specific: "Receiving main.rs from laptop", not "Sync in progress". Errors say what to do next.

## Tests

- Default: no new test. Test only contracts: data loss, trust, wire format, HTTP auth, git safety.
- Add a row to the table that owns the contract, not a function. `.config/test-budget` is pinned to the current count; agents never raise it.
- No real sleeps over a second and no shared state between tests.
- See the change work in the running app before you call it done.

## Documentation

- The code is the source of truth. Docs hold what it cannot say: how to use Synche ([docs/guide.md](docs/guide.md)) and why it is built this way ([docs/internals.md](docs/internals.md)).
- Correct wrong text in place, in the same change. Most changes need no new docs, and new files need a reason.
- Leave out field lists, control flow, file catalogs and history.
- Changes that users notice get a line in `CHANGELOG.md`; the release notes come from it.

## Git

- Start from a clean checkout and stage explicit paths, never `git add -A`. Never commit `branding/`.
- Squash-merged titles look like `Core v1: show uncommitted changes at once`. A pull request that resolves an issue starts with `Closes #X`.
- Never add an AI co-author or a "Generated with" line.
- Never tag a release; the maintainer does.
