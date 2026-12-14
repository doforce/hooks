#!/bin/sh
# Civil-time arithmetic belongs to one module.
#
# "Keep N days" was once computed in three places (the event file, per-job event
# trimming, and run-log pruning). Two agreed and one was off by one, so keeping
# 30 days kept 31, and only the run logs disagreed. A rule that lives in three
# places is a rule that will disagree with itself.
#
# The banned literals are the tell: a second count of a day outside the module
# that owns date stamps is a second opinion about what a day is.
#
# Escape hatch: put `allow-day-arithmetic: <reason>` on the offending line.
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
owner=src/events.rs

bad=0
for f in "$here"/src/*.rs; do
	rel=${f#"$here"/}
	[ "$rel" = "$owner" ] && continue
	# Tests may name a day directly; they are asserting, not computing. Cut the
	# file at its test module so test code cannot hide a real violation.
	testmod=$(grep -n '^#\[cfg(test)\]' "$f" | head -1 | cut -d: -f1)
	if [ -n "$testmod" ]; then
		body=$(head -n "$((testmod - 1))" "$f")
	else
		body=$(cat "$f")
	fi
	# 86400 or 86_400, in any position, not escaped by the marker above.
	if matches=$(printf '%s
' "$body" | grep -nE '(^|[^0-9_])(86_400|86400)([^0-9_]|$)' | grep -v 'allow-day-arithmetic:'); then
		while IFS= read -r hit; do
			printf '%s:%s
' "$rel" "$hit"
			bad=$((bad + 1))
		done <<EOF
$matches
EOF
	fi
done

if [ "$bad" -gt 0 ]; then
	printf '
%s place(s) outside %s turn days into seconds.
' "$bad" "$owner" >&2
	cat >&2 <<'MSG'
Use the one owner of date arithmetic instead:

  events::cutoff_stamp(now_unix, keep_days)   the oldest day a retention keeps
  events::day_stamp(unix_seconds)             YYYY-MM-DD in UTC
  events::clock_stamp(unix_seconds)           HHMMSS in UTC

Keeping N days means today plus the N-1 days before it. Being off by one is
silent: the program keeps a day too many and nothing notices.
MSG
	exit 1
fi

printf 'ok: day arithmetic only in %s
' "$owner"
