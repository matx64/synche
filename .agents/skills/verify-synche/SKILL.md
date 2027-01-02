---
name: verify-synche
description: Launch and drive Synche to verify any change: throwaway instances with their own home folder, pairing, the web GUI and the HTTP API. Use when a change needs to be seen working in the running app.
---

# Verify Synche

Run everything from the repository root. `just e2e` already covers file sync, deletion and conflicts between two release builds; use this skill for anything else.

## Launch

GUI files are embedded in the binary, so build again and restart after every change, GUI included.

```sh
cargo build -p synche --locked
run=.agents/skills/verify-synche/instances.sh
dir=$(mktemp -d)
$run start "$dir" a 0
$run start "$dir" b 1
$run pair "$dir" 0 1
```

Instance `INDEX` serves the GUI on `43880 + 10 * INDEX` and syncs on the port two above it, away from the defaults (`42880`, `42882`) a real Synche may be using. Each instance keeps its state in `$dir/NAME` and syncs under `$dir/NAME/home`. `SYNCHE_BIN` picks another binary. Needs `curl` and `jq`; Linux only (`setsid`, `/proc`).

## Doctor

```sh
$run doctor "$dir" a 0
```

Prints the URL, version and device id. It fails when the instance uses the wrong home folder or does not recognise you as its owner.

## Drive

- **Signing in:** a browser or `curl` run by the same OS user at `http://127.0.0.1:<port>` needs nothing. Changes need `Origin: http://127.0.0.1:<port>`. For a visitor who is not the owner, add `X-Forwarded-For: 10.0.0.1`; that request then needs a ticket from `synche --config-dir "$dir/a" --http-port 43880 open --paste`.
- **GUI:** open `http://127.0.0.1:43880`. The first visit opens the setup at `#setup/welcome`; clear localStorage `synche-setup` to see it again. Buttons carry `data-action`, views are hash routes. Check 1280 and 390 px wide, light and dark.
- **API:** `app/src/http/api.rs` lists every endpoint in `routes`. `curl -N .../api/events` shows the live events.

Smoke path, after pairing `a` and `b`:

```sh
a=http://127.0.0.1:43880; b=http://127.0.0.1:43890; json='content-type: application/json'
id=$(curl -fsS -H "$json" -H "origin: $a" -d '{"name":"smoke"}' $a/api/folders | jq -r .id)
peer=$(curl -fsS $b/api/info | jq -r .device)
curl -fsS -H "$json" -H "origin: $a" -d "{\"device\":\"$peer\"}" $a/api/folders/$id/share
until curl -fsS $b/api/folders | jq -e '.offers | length > 0' >/dev/null; do sleep 0.5; done
curl -fsS -H "$json" -H "origin: $b" -d '{"name":"smoke"}' $b/api/folders/$id/accept
echo hello > "$dir/a/home/smoke/hello.txt"
timeout 30 sh -c "until cat '$dir/b/home/smoke/hello.txt' 2>/dev/null; do sleep 0.5; done"
```

It ends by printing `hello` from the second device's folder.

## Evidence

Keep it outside the repository: responses of the endpoint you changed, files under `$dir/*/home`, `$dir/NAME/log`, and screenshots.

## Cleanup

```sh
$run stop "$dir"
```

Stops only the instances started under that directory and keeps their files.

## Features

| Area | Reach it | Needs | Working result |
|---|---|---|---|
| Setup | `#setup/welcome` | a browser that has not finished it | five steps, ends in Folders |
| Folders | `#folders`, `#folders/<id>` | a folder | state, shares, transfers, repositories |
| Devices | `#devices`, `#devices/self` | a second instance | paired, pending and nearby devices |
| Git repositories | `git init` and commit inside a shared folder | git 2.48+ | branch and status in the folder view, the same commit on the peer |
| Conflicts | `#conflicts` | the same file edited on both sides while one is stopped | a conflict copy to keep or drop |
| Activity | `#activity` | a synced file | the transfer listed |
| Settings | `#settings` | | values saved, `config.toml` updated |
| CLI | `synche --help`, `open`, `share`, `reset-identity`; never `update` or `uninstall`, which act on the real install | | |

## Gotchas

- Never start an instance without its own `config.toml` naming `home_path`: `--config-dir` alone still syncs under the real `~/Synche`. `instances.sh` writes it and checks it.
- Instances also discover real Synche devices on the network. Pair only the ids from your own instances.
- Pairing by hand from both sides can take up to a minute to connect.
- `http://localhost:<port>` is never recognised as the owner; use `127.0.0.1`.
