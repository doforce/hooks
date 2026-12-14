#!/bin/sh
# Tear down what a verification run created, keeping every piece of evidence.
#
#   cleanup.sh <base-dir>
#
# Removes: any hooksd started against that base dir, the scaffolded repos, the
# state and logs it wrote. Keeps: <base-dir>/evidence/*, and moves any run log
# and event log worth keeping into evidence/ first when --keep-logs is given.
#
#   cleanup.sh <base-dir> --keep-logs

set -u

base=${1:-}
keep=${2:-}

if [ -z "$base" ]; then
	printf 'usage: cleanup.sh <base-dir> [--keep-logs]\n' >&2
	exit 2
fi
case $base in
*/hooksd-verify/*) ;;
*)
	printf 'cleanup.sh: refusing to remove %s, not under a hooksd-verify path\n' "$base" >&2
	exit 2
	;;
esac

# 1. Stop any daemon we started for this base dir. By exact config path, so an
#    unrelated hooksd is never touched.
for pid in $(pgrep -f "hooksd --config $base/jobs.yaml" 2>/dev/null); do
	kill -TERM "$pid" 2>/dev/null && printf 'cleanup.sh: stopped pid %s\n' "$pid"
done
sleep 0.5
for pid in $(pgrep -f "hooksd --config $base/jobs.yaml" 2>/dev/null); do
	kill -KILL "$pid" 2>/dev/null && printf 'cleanup.sh: killed pid %s\n' "$pid"
done

# 2. Preserve logs before deleting what produced them.
mkdir -p "$base/evidence"
if [ "$keep" = "--keep-logs" ]; then
	[ -d "$base/logs" ] && cp -a "$base/logs" "$base/evidence/logs" 2>/dev/null
	# The lock is a held open file, not a record of what happened, and copying it
	# into evidence invites someone to think a daemon still holds it.
	[ -d "$base/state" ] && cp -a "$base/state" "$base/evidence/state" 2>/dev/null
	rm -f "$base/evidence/state/hooksd.lock" "$base/evidence/state/hooksd.lock.new"
	printf 'cleanup.sh: copied logs and state into %s/evidence\n' "$base"
fi

# 3. Evidence survives; everything else under base goes.
tmp_top=$(mktemp -d "$base/../.cleanup.XXXXXX")
mv "$base/evidence" "$tmp_top/evidence" 2>/dev/null || mkdir -p "$tmp_top/evidence"
rm -rf "$base"
mkdir -p "$base"
mv "$tmp_top/evidence" "$base/evidence" 2>/dev/null || true
rm -rf "$tmp_top"

# The base dir stays even when only evidence is left: an evidence path that
# survives cleanup has to exist, and a caller looking for it must not find a
# hole where the directory was.
printf 'cleanup.sh: removed scratch data, kept %s/evidence\n' "$base"