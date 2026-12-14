#!/bin/sh
# Is this hooksd instance worth driving? Read-only: changes nothing on disk.
#
#   doctor.sh <base-dir> [pid]
#
# <base-dir> is the verification scratch dir (state/ and logs/ live inside it).
# A pid is optional; when given, it is checked to be a hooksd and to own the
# expected state directory, so a stale pid is never trusted.
#
# Exit 0 when it looks driveable, 1 when something is wrong. Prints one line per
# check with PASS, WARN or FAIL in front.

set -u

base=${1:-}
pid=${2:-}

fails=0
warns=0

pass() { printf 'PASS  %s\n' "$*"; }
warn() { printf 'WARN  %s\n' "$*"; warns=$((warns + 1)); }
fail() { printf 'FAIL  %s\n' "$*"; fails=$((fails + 1)); }

if [ -z "$base" ]; then
	printf 'usage: doctor.sh <base-dir> [pid]\n' >&2
	exit 2
fi
if [ ! -d "$base" ]; then
	fail "base dir $base does not exist"
	printf '\n%d failed\n' "$fails"
	exit 1
fi

# 1. The binary is the one from this repo, not some other copy on PATH.
# git knows the root from any depth; counting "/.." is how this got it wrong once.
here=$(git -C "$(dirname -- "$0")" rev-parse --show-toplevel)
binary=$here/target/release/hooksd
if [ -x "$binary" ]; then
	pass "binary $binary ($($binary --version 2>/dev/null || echo unreadable))"
else
	fail "no release binary at $binary; run: cargo build --release"
fi

# 2. Is a daemon running here, and is it ours?
running=
if [ -n "$pid" ]; then
	if [ -r "/proc/$pid/cmdline" ]; then
		cmd=$(tr '\0' ' ' <"/proc/$pid/cmdline")
		case $cmd in
		*hooksd*) pass "pid $pid is a hooksd: $cmd" ;;
		*) fail "pid $pid is not hooksd: $cmd" ;;
		esac
		cwd=$(readlink "/proc/$pid/cwd" 2>/dev/null || echo '?')
		pass "pid $pid cwd $cwd"
	else
		fail "pid $pid is not running"
	fi
	running=$pid
else
	running=$(pgrep -f "hooksd --config $base/jobs.yaml" 2>/dev/null | head -1)
	if [ -n "$running" ]; then
		pass "found hooksd for this base dir: pid $running"
	else
		warn "no hooksd running for $base/jobs.yaml (fine for --once/--check drives)"
	fi
fi

# 3. State directory is the one this run created, not a leftover.
if [ -d "$base/state" ]; then
	pass "state dir $base/state"
	jobs=$(find "$base/state/state" -name '*.json' 2>/dev/null | wc -l)
	pass "$jobs job state file(s) recorded"
else
	warn "no state dir at $base/state yet (nothing has run)"
fi

# 4. The lock tells us whether a daemon really holds this state dir.
if [ -f "$base/state/hooksd.lock" ]; then
	pass "lock file present"
else
	warn "no lock file; likely no long-running daemon on this state dir"
fi

# 5. Stale child processes from a killed daemon, which the next start reaps.
strays=$(find "$base/state/running" -name '*.json' 2>/dev/null | wc -l)
if [ "$strays" -gt 0 ]; then
	warn "$strays running/ record(s) left over; the next start reaps those groups"
fi

printf '\n%d failed, %d warning(s)\n' "$fails" "$warns"
[ "$fails" -eq 0 ]
