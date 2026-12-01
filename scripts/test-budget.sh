#!/bin/sh
set -eu

root=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
budget_file="$root/.config/test-budget"
app_dir="$root/app"

if [ ! -f "$budget_file" ]; then
	echo "test budget file missing: $budget_file" >&2
	exit 1
fi

counts_file=$(mktemp)
trap 'rm -f "$counts_file"' EXIT

find "$app_dir" -name '*.rs' -type f | sort | while read -r file; do
	if grep -qE '^[[:space:]]*#\[(rstest|sqlx::test|test_case)' "$file"; then
		echo "test budget: $file uses rstest/sqlx::test/test_case, which this counter cannot score" >&2
		exit 1
	fi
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
		actual=$(awk '{s += $2} END {print s + 0}' "$counts_file")
		matched=1
	else
		actual=0
		matched=0
		while read -r file n; do
			case $file in
			"$prefix" | "$prefix"/*)
				actual=$((actual + n))
				matched=$((matched + 1))
				;;
			esac
		done <"$counts_file"
	fi

	printf '%-35s %4d/%4d\n' "$prefix" "$actual" "$max"

	if [ "$actual" -gt "$max" ]; then
		over_budget="$over_budget
  $prefix: $actual test attributes, budget $max"
		status=1
	elif [ "$actual" -lt "$max" ]; then
		over_budget="$over_budget
  lower the budget for $prefix to $actual"
		status=1
	fi

	if [ "$matched" -eq 0 ] && [ ! -e "$root/$prefix" ]; then
		over_budget="$over_budget
  $prefix: stale budget line (matches no test file)"
		status=1
	fi
done <"$budget_file"

if [ "$status" -ne 0 ]; then
	echo "test budget drift (only the maintainer raises it):$over_budget" >&2
fi
exit "$status"
