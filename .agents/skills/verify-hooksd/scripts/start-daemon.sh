#!/bin/sh
# Start hooksd in the background for a drive, with logs captured for evidence.
#
#   start-daemon.sh <base-dir> [addr]
#
# Waits until the daemon is actually usable (the log line that says it is
# watching), not merely until a pid exists. Prints the pid on stdout.

set -eu

base=${1:-}
addr=${2:-127.0.0.1:8931}

if [ -z "$base" ]; then
	printf 'usage: start-daemon.sh <base-dir> [addr]\n' >&2
	exit 2
fi
# git knows the root from any depth; counting "/.." is how this got it wrong once.
here=$(git -C "$(dirname -- "$0")" rev-parse --show-toplevel)
binary=$here/target/release/hooksd
[ -x "$binary" ] || { printf 'start-daemon.sh: no binary, run cargo build --release\n' >&2; exit 1; }
[ -f "$base/jobs.yaml" ] || { printf 'start-daemon.sh: no %s/jobs.yaml\n' "$base" >&2; exit 1; }

mkdir -p "$base/evidence"
: >"$base/evidence/daemon.stderr"

# --foreground is what makes events appear on stderr, which is the evidence here.
"$binary" --config "$base/jobs.yaml" serve "$addr" --foreground \
	>>"$base/evidence/daemon.stderr" 2>&1 &
pid=$!

# Ready means it said it is watching, not that a pid exists.
i=0
while [ $i -lt 100 ]; do
	if grep -q 'watching' "$base/evidence/daemon.stderr" 2>/dev/null; then
		printf '%s\n' "$pid"
		exit 0
	fi
	if ! kill -0 "$pid" 2>/dev/null; then
		printf 'start-daemon.sh: daemon exited during startup:\n' >&2
		cat "$base/evidence/daemon.stderr" >&2
		exit 1
	fi
	sleep 0.1
	i=$((i + 1))
done
printf 'start-daemon.sh: not ready after 10s:\n' >&2
cat "$base/evidence/daemon.stderr" >&2
kill "$pid" 2>/dev/null || true
exit 1
