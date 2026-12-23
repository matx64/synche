#!/bin/sh
set -eu

cd "$(dirname "$0")/.."

command -v node >/dev/null 2>&1 || {
  echo "gui-check requires Node.js to parse gui/static/*.js" >&2
  exit 1
}

for script in gui/static/*.js; do
  node --check --input-type=module <"$script" || {
    echo "gui-check: $script does not parse; the GUI would not load" >&2
    exit 1
  }
done
