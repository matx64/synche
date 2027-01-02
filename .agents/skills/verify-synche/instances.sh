#!/usr/bin/env bash
set -eu

usage="usage: instances.sh start ROOT NAME INDEX | doctor ROOT NAME INDEX | pair ROOT A B | stop ROOT"
root="$(cd "$(dirname "$0")/../../.." && pwd)"
bin="${SYNCHE_BIN:-$root/target/debug/synche}"
command="${1:?$usage}"
base="$(mkdir -p "${2:?$usage}" && cd "$2" && pwd)"

http_port() { echo $((43880 + $1 * 10)); }

doctor() {
  dir="$base/$1"
  url="http://127.0.0.1:$(http_port "$2")"
  home="$(curl -fsS "$url/api/settings" | jq -r .home_path)"
  [ "$home" = "$dir/home" ] || { echo "WRONG HOME: $home" >&2; exit 1; }
  curl -fsS "$url/api/info" | jq -er --arg url "$url" \
    'if .signed_in then "\($url) \(.version) \(.device) signed in" else error("not signed in") end'
}

case "$command" in
  start)
    name="${3:?$usage}"
    index="${4:?$usage}"
    dir="$base/$name"
    mkdir -p "$dir/config" "$dir/home"
    [ -f "$dir/config/config.toml" ] ||
      printf 'home_path = "%s"\ntray = false\n' "$dir/home" >"$dir/config/config.toml"
    setsid "$bin" --config-dir "$dir" --http-port "$(http_port "$index")" \
      --sync-port "$(($(http_port "$index") + 2))" >>"$dir/log" 2>&1 </dev/null &
    echo $! >"$dir/pid"
    for _ in $(seq 50); do
      curl -fsS -o /dev/null "http://127.0.0.1:$(http_port "$index")/api/info" 2>/dev/null && break
      sleep 0.2
    done
    doctor "$name" "$index"
    ;;
  doctor) doctor "${3:?$usage}" "${4:?$usage}" ;;
  pair)
    a="http://127.0.0.1:$(http_port "${3:?$usage}")"
    b="http://127.0.0.1:$(http_port "${4:?$usage}")"
    id_a="$(curl -fsS "$a/api/info" | jq -r .device)"
    id_b="$(curl -fsS "$b/api/info" | jq -r .device)"
    json='content-type: application/json'
    curl -fsS -o /dev/null -H "$json" -H "origin: $a" -d "{\"id\":\"$id_b\"}" "$a/api/devices"
    curl -fsS -o /dev/null -H "$json" -H "origin: $b" -d "{\"id\":\"$id_a\"}" "$b/api/devices"
    for _ in $(seq 60); do
      curl -fsS "$a/api/devices" | jq -e --arg id "$id_b" \
        'any(.devices[]; .id == $id and .connected)' >/dev/null && { echo connected; exit 0; }
      sleep 1
    done
    echo "NOT CONNECTED after 60 s" >&2
    exit 1
    ;;
  stop)
    for file in "$base"/*/pid; do
      [ -f "$file" ] || continue
      pid="$(cat "$file")"
      if tr '\0' ' ' 2>/dev/null <"/proc/$pid/cmdline" | grep -qF -- "--config-dir $base/"; then
        kill "$pid"
      fi
      rm "$file"
    done
    ;;
  *) echo "$usage" >&2; exit 2 ;;
esac
