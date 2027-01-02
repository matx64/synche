#!/usr/bin/env bash
set -eu

root="$(cd "$(dirname "$0")/.." && pwd)"
bin="${1:-target/release/synche}"
case "$bin" in
  /*) ;;
  *) bin="$root/$bin" ;;
esac

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

[ -x "$bin" ] || fail "binary not found or not executable: $bin"
command -v curl >/dev/null || fail "curl is required"
command -v jq >/dev/null || fail "jq is required"
command -v python3 >/dev/null || fail "python3 is required"
command -v git >/dev/null || fail "git is required"

case "$(uname -s)" in
  MINGW* | MSYS* | CYGWIN*)
    native() { cygpath -m "$1"; }
    jq() { command jq -b "$@"; }
    ;;
  *)
    native() { printf '%s' "$1"; }
    ;;
esac

tmp="$(mktemp -d "${TMPDIR:-/tmp}/synche-e2e.XXXXXX")"
cfg_a="$tmp/a"
cfg_b="$tmp/b"
home_a="$tmp/home-a"
home_b="$tmp/home-b"
mkdir -p "$home_a" "$home_b" "$cfg_a/config" "$cfg_b/config"
pid_a=""
pid_b=""
http_a=""
http_b=""

cleanup() {
  status=$?
  trap - EXIT
  set +e
  if [ "$status" -ne 0 ]; then
    for http in $http_a $http_b; do
      echo "=== folders on $http ===" >&2
      curl -fsS "http://127.0.0.1:$http/api/folders" >&2
      echo >&2
    done
  fi
  [ -n "$pid_a" ] && kill "$pid_a" 2>/dev/null
  [ -n "$pid_b" ] && kill "$pid_b" 2>/dev/null
  [ -n "$pid_a" ] && wait "$pid_a" 2>/dev/null
  [ -n "$pid_b" ] && wait "$pid_b" 2>/dev/null
  if [ "$status" -ne 0 ]; then
    for home in "$home_a" "$home_b"; do
      echo "=== files in $home ===" >&2
      find "$home/docs" -type f -not -path '*/.git/*' -exec sh -c 'for f; do echo "$f: $(cksum <"$f")"; done' sh {} + >&2
    done
    for repo in "$home_a/docs/code" "$home_b/docs/code"; do
      if [ -d "$repo/.git" ]; then
        echo "=== $repo ===" >&2
        git -C "$repo" status --short --branch >&2
        git -C "$repo" log --all --oneline --decorate -n 10 >&2
        git -C "$repo" worktree list >&2
      fi
    done
    for f in "$tmp/a.log" "$tmp/b.log"; do
      if [ -f "$f" ]; then
        echo "=== $f ===" >&2
        cat "$f" >&2
      fi
    done
    echo "temp root kept: $tmp" >&2
  else
    rm -rf "$tmp"
  fi
  exit "$status"
}
trap cleanup EXIT
trap 'exit 1' INT TERM

ports="$(python3 - <<'EOF'
import socket
used = set()
def grab(kind):
    while True:
        s = socket.socket(socket.AF_INET, kind)
        s.bind(("127.0.0.1", 0))
        p = s.getsockname()[1]
        s.close()
        if p not in used:
            used.add(p)
            return p
print(grab(socket.SOCK_STREAM), grab(socket.SOCK_DGRAM), grab(socket.SOCK_STREAM), grab(socket.SOCK_DGRAM), end="")
EOF
)"
read -r http_a sync_a http_b sync_b <<<"$ports"

step() {
  echo "== $*"
}

wait_until() {
  timeout="$1"
  shift
  deadline=$(( $(date +%s) + timeout ))
  while :; do
    if "$@"; then
      return 0
    fi
    if [ "$(date +%s)" -ge "$deadline" ]; then
      return 1
    fi
    sleep 0.5
  done
}

start_a() {
  "$bin" --config-dir "$(native "$cfg_a")" --http-port "$http_a" --sync-port "$sync_a" >>"$tmp/a.log" 2>&1 &
  pid_a=$!
}

start_b() {
  "$bin" --config-dir "$(native "$cfg_b")" --http-port "$http_b" --sync-port "$sync_b" >>"$tmp/b.log" 2>&1 &
  pid_b=$!
}

stop_instance() {
  pid="$1"
  kill -TERM "$pid" 2>/dev/null || return 0
  i=0
  while [ "$i" -lt 30 ]; do
    kill -0 "$pid" 2>/dev/null || break
    sleep 0.5
    i=$(( i + 1 ))
  done
  if kill -0 "$pid" 2>/dev/null; then
    kill -KILL "$pid" 2>/dev/null
  fi
  wait "$pid" 2>/dev/null || true
}

api() {
  http="$1"
  method="$2"
  path="$3"
  token="$4"
  body="${5:-}"
  if [ -n "$body" ]; then
    curl -fsS -X "$method" -H "X-Synche-Token: $token" -H "Content-Type: application/json" -d "$body" "http://127.0.0.1:$http$path"
  else
    curl -fsS -X "$method" -H "X-Synche-Token: $token" "http://127.0.0.1:$http$path"
  fi
}

info_up() {
  curl -fsS "http://127.0.0.1:$1/api/info" >/dev/null
}

connected_a() {
  curl -fsS "http://127.0.0.1:$http_a/api/devices" | jq -e --arg id "$id_b" 'any(.devices[]; .id == $id and .connected)' >/dev/null
}

connected_b() {
  curl -fsS "http://127.0.0.1:$http_b/api/devices" | jq -e --arg id "$id_a" 'any(.devices[]; .id == $id and .connected)' >/dev/null
}

offer_visible() {
  curl -fsS "http://127.0.0.1:$http_b/api/folders" | jq -e 'any(.offers[]; .name == "docs")' >/dev/null
}

conflict_on() {
  conflict_http="$1"
  conflict_token="$2"
  conflict_home="$3"
  row="$(curl -fsS "http://127.0.0.1:$conflict_http/api/conflicts" | jq -c '.conflicts[0] // empty')" || return 1
  [ -n "$row" ] || return 1
  conflict_copy="$(printf '%s' "$row" | jq -r .copy_path)"
  conflict_folder="$(printf '%s' "$row" | jq -r .folder_id)"
  [ -n "$conflict_copy" ] || return 1
  [ -f "$conflict_home/docs/$conflict_copy" ]
}

conflict_visible() {
  if conflict_on "$http_a" "$token_a" "$home_a"; then
    conflict_report="A: $conflict_copy"
    return 0
  fi
  if conflict_on "$http_b" "$token_b" "$home_b"; then
    conflict_report="B: $conflict_copy"
    return 0
  fi
  return 1
}

conflicts_empty_a() {
  curl -fsS "http://127.0.0.1:$http_a/api/conflicts" | jq -e '(.conflicts | length) == 0' >/dev/null
}

conflicts_empty_b() {
  curl -fsS "http://127.0.0.1:$http_b/api/conflicts" | jq -e '(.conflicts | length) == 0' >/dev/null
}

copies_gone() {
  [ -z "$(find "$home_a/docs" "$home_b/docs" -name '*_CONFLICT_*' -print -quit)" ]
}

kept_matches() {
  cmp -s "$home_a/docs/hello.txt" "$home_b/docs/hello.txt"
}

write_config() {
  path="$1"
  home="$2"
  peer_id="$3"
  peer_name="$4"
  peer_sync="$5"
  {
    printf 'home_path = "%s"\n' "$(native "$home")"
    [ -n "${CI:-}" ] || printf 'tray = false\n'
    if [ -n "$peer_id" ]; then
      printf '\n[[device]]\nid = "%s"\nname = "%s"\naddresses = ["127.0.0.1:%s"]\n' "$peer_id" "$peer_name" "$peer_sync"
    fi
  } >"$path"
}

step "binary: $bin"
step "temp root: $tmp (http A $http_a, sync A $sync_a, http B $http_b, sync B $sync_b)"

export GIT_CONFIG_GLOBAL="$(native "$tmp/gitconfig")"
printf '[user]\n\tname = e2e\n\temail = e2e@localhost\n[init]\n\tdefaultBranch = trunk\n' >"$tmp/gitconfig"

write_config "$cfg_a/config/config.toml" "$home_a" "" "" ""
write_config "$cfg_b/config/config.toml" "$home_b" "" "" ""

step "first start, capture device ids"
start_a
start_b
wait_until 30 info_up "$http_a" || fail "A did not come up on port $http_a"
wait_until 30 info_up "$http_b" || fail "B did not come up on port $http_b"
token_a="$(od -An -v -tx1 "$cfg_a/data/api.token" | tr -d ' \n')"
token_b="$(od -An -v -tx1 "$cfg_b/data/api.token" | tr -d ' \n')"
[ -n "$token_a" ] || fail "A has no API token"
[ -n "$token_b" ] || fail "B has no API token"
id_a="$(curl -fsS "http://127.0.0.1:$http_a/api/info" | jq -r .device)"
id_b="$(curl -fsS "http://127.0.0.1:$http_b/api/info" | jq -r .device)"
[ -n "$id_a" ] && [ -n "$id_b" ] || fail "could not read device ids"

step "pair A and B through the API"
api "$http_a" POST /api/devices "$token_a" "{\"id\":\"$id_b\",\"name\":\"B\"}" >/dev/null
api "$http_b" POST /api/devices "$token_b" "{\"id\":\"$id_a\",\"name\":\"A\"}" >/dev/null

step "restart with static loopback addresses"
stop_instance "$pid_a"
pid_a=""
stop_instance "$pid_b"
pid_b=""
write_config "$cfg_a/config/config.toml" "$home_a" "$id_b" B "$sync_b"
write_config "$cfg_b/config/config.toml" "$home_b" "$id_a" A "$sync_a"
start_a
start_b
wait_until 30 info_up "$http_a" || fail "A did not come back on port $http_a"
wait_until 30 info_up "$http_b" || fail "B did not come back on port $http_b"

step "create a folder on A, share it with B, accept the offer on B"
folder_id="$(api "$http_a" POST /api/folders "$token_a" '{"name":"docs"}' | jq -r .id)"
[ -n "$folder_id" ] || fail "folder creation on A failed"
api "$http_a" POST "/api/folders/$folder_id/share" "$token_a" "{\"device\":\"$id_b\"}" >/dev/null
wait_until 30 offer_visible || fail "B did not receive the folder offer"
offer_id="$(curl -fsS "http://127.0.0.1:$http_b/api/folders" | jq -r '.offers[] | select(.name == "docs") | .id' | head -n 1)"
[ -n "$offer_id" ] || fail "no offer id for docs on B"
api "$http_b" POST "/api/folders/$offer_id/accept" "$token_b" '{"name":"docs"}' >/dev/null
wait_until 60 connected_a || fail "A does not see B connected"
wait_until 60 connected_b || fail "B does not see A connected"

step "journey 1: a file written on A appears on B, and edits go both ways"
mkdir -p "$home_a/docs"
echo "hello from A" >"$home_a/docs/hello.txt"
wait_until 30 cmp -s "$home_a/docs/hello.txt" "$home_b/docs/hello.txt" || fail "hello.txt did not reach B with the same content"
echo "edited on B" >>"$home_b/docs/hello.txt"
wait_until 30 cmp -s "$home_a/docs/hello.txt" "$home_b/docs/hello.txt" || fail "the edit made on B did not reach A"
grep -q "edited on B" "$home_a/docs/hello.txt" || fail "the edit made on B was undone"
echo "edited on A" >>"$home_a/docs/hello.txt"
wait_until 30 cmp -s "$home_a/docs/hello.txt" "$home_b/docs/hello.txt" || fail "the edit made on A did not reach B"
grep -q "edited on A" "$home_b/docs/hello.txt" || fail "the edit made on A was undone"
step "journey 1 ok"

step "journey 2: deleting it on A removes it on B"
rm "$home_a/docs/hello.txt"
wait_until 30 test ! -e "$home_b/docs/hello.txt" || fail "hello.txt still exists on B after deletion on A"
step "journey 2 ok"

step "journey 3: concurrent edits while B is stopped produce a conflict"
stop_instance "$pid_b"
pid_b=""
echo "version A" >"$home_a/docs/hello.txt"
echo "version B" >"$home_b/docs/hello.txt"
start_b
wait_until 30 info_up "$http_b" || fail "B did not come back on port $http_b"
wait_until 60 connected_a || fail "A does not see B connected after restart"
conflict_report=""
conflict_http=""
conflict_token=""
conflict_folder=""
conflict_copy=""
wait_until 60 conflict_visible || fail "no conflict appeared in /api/conflicts on either side"
step "conflict copy visible ($conflict_report)"
api "$conflict_http" POST /api/conflicts/resolve "$conflict_token" "{\"folder_id\":\"$conflict_folder\",\"copy_path\":\"$conflict_copy\",\"action\":\"keep-mine\"}" >/dev/null
wait_until 30 conflicts_empty_a || fail "conflicts still listed on A after resolve"
wait_until 30 conflicts_empty_b || fail "conflicts still listed on B after resolve"
wait_until 30 copies_gone || fail "a conflict copy is still on disk after resolve"
wait_until 30 kept_matches || fail "kept content differs between A and B after resolve"
step "conflict resolved on $conflict_report side, copies gone, content matches"
step "journey 3 ok"

repo_on() {
  curl -fsS "http://127.0.0.1:$1/api/folders" |
    jq -e --arg head "$2" --argjson dirty "$3" 'any(.folders[].repos[]?; .path == "code" and .head == $head and .dirty == $dirty)' >/dev/null
}

peer_level_on() {
  curl -fsS "http://127.0.0.1:$1/api/folders" |
    jq -e --argjson count "$2" '[.folders[].repos[]? | select(.path == "code") | .peers[] | select(.ahead == 0 and .behind == 0)] | length == $count' >/dev/null
}

tip_matches() {
  tip_a="$(git -C "$home_a/docs/code" rev-parse -q --verify "$1")" &&
    tip_b="$(git -C "$home_b/docs/code" rev-parse -q --verify "$1")" &&
    [ "$tip_a" = "$tip_b" ]
}

same_repo() {
  tip_matches HEAD &&
    [ "$(git -C "$home_a/docs/code" symbolic-ref HEAD)" = "$(git -C "$home_b/docs/code" symbolic-ref HEAD)" ] &&
    [ -z "$(git -C "$home_a/docs/code" status --porcelain)" ] &&
    [ -z "$(git -C "$home_b/docs/code" status --porcelain)" ]
}

side_clean() {
  [ -z "$(git -C "$home_b/docs/code/side" status --porcelain)" ]
}

side_gone() {
  [ ! -e "$home_b/docs/code/side" ] && ! git -C "$home_b/docs/code" worktree list | grep -q side
}

step "journey 4: a repository created on A follows on B, and back"
mkdir "$home_a/docs/code"
printf 'one\n' >"$home_a/docs/code/file.txt"
git -C "$home_a/docs/code" init -q
wait_until 60 repo_on "$http_b" "trunk (no commits yet)" true || fail "B does not show the new repository"
git -C "$home_a/docs/code" switch -q -c main
git -C "$home_a/docs/code" add .
git -C "$home_a/docs/code" commit -q -m one
wait_until 30 same_repo || fail "the first commit did not reach B"
wait_until 60 repo_on "$http_b" main false || fail "B does not show the repository as clean on main"
wait_until 30 peer_level_on "$http_b" 1 || fail "B does not show A level with it"
wait_until 60 repo_on "$http_a" main false || fail "A does not show the repository as clean on main"
printf 'draft\n' >"$home_a/docs/code/draft.txt"
wait_until 15 repo_on "$http_a" main true || fail "A does not show the uncommitted file"
wait_until 15 repo_on "$http_b" main true || fail "B does not show the uncommitted file"
rm "$home_a/docs/code/draft.txt"
wait_until 15 repo_on "$http_a" main false || fail "A still shows uncommitted changes"
wait_until 15 repo_on "$http_b" main false || fail "B still shows uncommitted changes"
hook="$home_a/docs/code/.git/hooks/reference-transaction"
mkdir -p "$(dirname "$hook")"
printf '#!/bin/sh\necho ran >>"%s"\n' "$(native "$tmp/hook-ran")" >"$hook"
chmod +x "$hook"
git -C "$home_b/docs/code" switch -q -c feature
printf 'two\n' >>"$home_b/docs/code/file.txt"
git -C "$home_b/docs/code" commit -q -a -m two
wait_until 30 same_repo || fail "the branch and commit made on B did not reach A"
[ ! -e "$tmp/hook-ran" ] || fail "a repository hook ran while Synche moved the branch"
git -C "$home_a/docs/code" update-ref refs/keep/probe HEAD
[ -e "$tmp/hook-ran" ] || fail "the probe hook never runs, so the check above proves nothing"
rm "$hook"
git -C "$home_a/docs/code" worktree add -q --relative-paths "$(native "$home_a/docs/code/side")" main
wait_until 60 test -f "$home_b/docs/code/side/.git" || fail "the worktree did not reach B"
wait_until 30 test -f "$home_b/docs/code/side/file.txt" || fail "the worktree files did not reach B"
printf 'three\n' >"$home_a/docs/code/side/three.txt"
git -C "$home_a/docs/code/side" add .
git -C "$home_a/docs/code/side" commit -q -m three
wait_until 30 tip_matches main || fail "the worktree commit did not reach B"
wait_until 30 side_clean || fail "the worktree on B is not clean: $(git -C "$home_b/docs/code/side" status --porcelain)"
printf 'four\n' >"$home_a/docs/code/side/four.txt"
wait_until 30 test -f "$home_b/docs/code/side/four.txt" || fail "the uncommitted worktree file did not reach B"
git -C "$home_a/docs/code" worktree remove --force side
wait_until 30 side_gone || fail "the removed worktree is still on B: $(ls -A "$home_b/docs/code/side")"
[ ! -e "$home_a/docs/code/side" ] || fail "the removed worktree came back on A"
git -C "$home_b/docs/code" worktree add -q --relative-paths "$(native "$home_b/docs/code/side")" main
wait_until 60 test -f "$home_a/docs/code/side/.git" || fail "the worktree added again did not reach A"
wait_until 30 test -f "$home_a/docs/code/side/three.txt" || fail "the files of the worktree added again did not reach A"
echo later >"$home_a/docs/code/side/later.txt"
wait_until 30 test -f "$home_b/docs/code/side/later.txt" || fail "a file made in the worktree added again did not reach B"
wait_until 10 mv "$home_b/docs/code" "$home_b/docs/moved" || fail "the repository directory cannot be renamed while Synche runs"
step "journey 4 ok"

step "journey 5: a folder outside the home folder syncs where it is"
mkdir -p "$tmp/work-a/place" "$tmp/work-b"
echo "already here" >"$tmp/work-a/place/old.txt"
"$bin" --config-dir "$(native "$cfg_a")" --http-port "$http_a" share "$(native "$tmp/work-a/place")" || fail "synche share failed"
place_offered() {
  place_id="$(curl -fsS "http://127.0.0.1:$http_b/api/folders" | jq -r '.offers[] | select(.name == "place") | .id' | head -n 1)"
  [ -n "$place_id" ]
}
wait_until 30 place_offered || fail "B did not receive the offer for the folder shared in place"
api "$http_b" POST "/api/folders/$place_id/accept" "$token_b" "{\"path\":\"$(native "$tmp/work-b/kept")\"}" >/dev/null
wait_until 30 cmp -s "$tmp/work-a/place/old.txt" "$tmp/work-b/kept/old.txt" || fail "the file already in the folder did not reach B"
mv "$tmp/work-b/kept" "$tmp/work-b/away"
echo "while away" >"$tmp/work-a/place/new.txt"
sleep 3
[ -f "$tmp/work-a/place/old.txt" ] || fail "moving the folder away on B deleted files on A"
mv "$tmp/work-b/away" "$tmp/work-b/kept"
wait_until 30 cmp -s "$tmp/work-a/place/new.txt" "$tmp/work-b/kept/new.txt" || fail "the folder on B did not resume when it came back"
step "journey 5 ok"

step "journey 6: worktrees outside the folder follow, and go only when git drops them"
code_a="$home_a/docs/moved"
code_b="$home_b/docs/moved"
trees_b="$home_b/worktrees/moved"
wait_until 60 test -d "$code_a/.git" || fail "the renamed repository did not reach A"
wait_until 60 git -C "$code_a" rev-parse -q --verify main >/dev/null || fail "the renamed repository on A has no main branch"
git -C "$code_a" worktree add -q -b agent "$(native "$tmp/work-a/agent")" main
wait_until 60 test -f "$trees_b/agent/.git" || fail "the worktree outside the folder did not reach B"
wait_until 30 cmp -s "$tmp/work-a/agent/file.txt" "$trees_b/agent/file.txt" || fail "the files of the worktree outside the folder did not reach B"
printf 'agent work\n' >"$tmp/work-a/agent/work.txt"
wait_until 30 cmp -s "$tmp/work-a/agent/work.txt" "$trees_b/agent/work.txt" || fail "an uncommitted file in the worktree did not reach B"
git -C "$tmp/work-a/agent" add .
git -C "$tmp/work-a/agent" commit -q -m agent
agent_level() {
  [ "$(git -C "$tmp/work-a/agent" rev-parse HEAD)" = "$(git -C "$trees_b/agent" rev-parse HEAD)" ] &&
    [ -z "$(git -C "$tmp/work-a/agent" status --porcelain)" ] &&
    [ -z "$(git -C "$trees_b/agent" status --porcelain)" ]
}
wait_until 30 agent_level || fail "the commit in the worktree did not reach B clean: $(git -C "$trees_b/agent" status --porcelain)"
printf 'from B\n' >>"$trees_b/agent/work.txt"
git -C "$trees_b/agent" commit -q -a -m back
wait_until 30 agent_level || fail "the commit made in the worktree on B did not reach A clean"
mv "$trees_b/agent" "$tmp/work-b/agent-away"
printf 'while away\n' >"$tmp/work-a/agent/away.txt"
git -C "$tmp/work-a/agent" add .
git -C "$tmp/work-a/agent" commit -q -m away
sleep 8
[ -f "$tmp/work-a/agent/work.txt" ] || fail "moving the worktree away on B deleted files on A"
mv "$tmp/work-b/agent-away" "$trees_b/agent"
wait_until 30 cmp -s "$tmp/work-a/agent/away.txt" "$trees_b/agent/away.txt" || fail "the worktree on B did not resume when it came back"
wait_until 90 agent_level || fail "the commit made while the worktree was away left B behind or modified: $(git -C "$trees_b/agent" status --porcelain)"
git -C "$code_a" worktree remove --force "$(native "$tmp/work-a/agent")"
agent_gone() {
  [ ! -e "$trees_b/agent" ] && ! git -C "$code_b" worktree list | grep -q agent
}
wait_until 60 agent_gone || fail "the removed worktree is still on B: $(ls -A "$trees_b/agent")"
[ ! -e "$tmp/work-a/agent" ] || fail "the removed worktree came back on A"
step "journey 6 ok"

step "journey 7: a folder outside the home folder is found again after a restart"
stop_instance "$pid_b"
pid_b=""
start_b
echo "after the restart" >"$tmp/work-a/place/last.txt"
wait_until 30 cmp -s "$tmp/work-a/place/last.txt" "$tmp/work-b/kept/last.txt" || fail "B forgot where the folder is after a restart"
step "journey 7 ok"

step "all journeys passed"
