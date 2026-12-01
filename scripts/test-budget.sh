#!/bin/sh
# Test-count ratchet: fails when any area in .config/test-budget, or the
# total, exceeds its budget. Counts #[test] and #[tokio::test] attributes
# (including multi-line forms) per Rust source file under app/src/.
set -eu

root=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
budget_file="$root/.config/test-budget"
src_dir="$root/app/src"

if [ ! -f "$budget_file" ]; then
	echo "test budget file missing: $budget_file" >&2
	exit 1
fi

counts_file=$(mktemp)
trap 'rm -f "$counts_file"' EXIT

find "$src_dir" -name '*.rs' -type f | sort | while read -r file; do
	n=$(grep -cE '^[[:space:]]*#\[(tokio::)?test[]()[:space:]]' "$file" || true)
	if [ "$n" -gt 0 ]; then
		printf '%s %s\n' "${file#"$root"/}" "$n"
	fi
done >"$counts_file"

status=0
over_budget=''
while read -r prefix max; do
	[ -n "$prefix" ] || continue
	case $prefix in
	'#'*) continue ;;
	esac

	if [ "$prefix" = "total" ]; then
		label=$prefix
		actual=$(awk '{s += $2} END {print s + 0}' "$counts_file")
	else
		label=$prefix
		actual=0
		while read -r file n; do
			case $file in
			"$prefix"*) actual=$((actual + n)) ;;
			esac
		done <"$counts_file"
	fi

	printf '%-35s %4d/%4d\n' "$label" "$actual" "$max"
	if [ "$actual" -gt "$max" ]; then
		over_budget="$over_budget
  $label: $actual test attributes, budget $max"
		status=1
	fi
done <"$budget_file"

if [ "$status" -ne 0 ]; then
	echo "test budget exceeded (only the maintainer raises it):$over_budget" >&2
fi
exit "$status"
