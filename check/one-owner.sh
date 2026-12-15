#!/bin/sh
# A decision with one owner has one copy.
#
# Three concepts in this tree were each written out more than once, and in each
# case the copies were the part nobody could keep in agreement:
#
#   Days to seconds. "Keep N days" was computed in three places (the event file,
#   per-job event trimming, run-log pruning). Two agreed and one was off by one,
#   so keeping 30 days kept 31 and only the run logs disagreed. Nothing failed.
#
#   How much of a commit to show. Five modules sliced a sha at eight characters:
#   four copies of the same three-line guard under three names, plus an inline
#   min() the others could not reuse. They agreed this time. The next change to
#   what a short sha means has to find all five.
#
#   What a day stamp looks like. Retention deletes by name, so it asks whether a
#   name is a date; both the event log and the run log answered that question
#   with their own hand-written byte test, one of them stricter than the other.
#
# Each rule below is one table row: a name, where the owner lives, a pattern, and
# what to call instead. Adding a row is cheaper than writing a paragraph about
# why the next copy would be wrong.
#
# Escape hatch: put the rule's own `allow-<rule>: <reason>` marker on the
# offending line. A marker with no reason is not a reason.
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$here"

fail=0

# rule <name> <owner> <pattern> <replacement...>
#
# The pattern is an extended regular expression. The owner is the file whose
# copies are the definition, not a copy. Everything else under src/ is checked
# with the file's test module cut off, because a test may name a value
# directly: it is asserting what the owner produces, not computing a second
# answer.
rule() {
	name=$1
	owner=$2
	pattern=$3
	shift 3

	hits=$(
		for f in src/*.rs; do
			rel=$f
			[ "$rel" = "$owner" ] && continue
			# Cut at the #[cfg(test)] mod tests block, not at the first
			# #[cfg(test)] line: main.rs has a cfg(test) module of test
			# helpers near the top, and cutting there hid every copy below
			# it. This was found by replaying a real past line and watching
			# the rule stay silent.
			testmod=$(grep -n '^mod tests {' "$f" | head -1 | cut -d: -f1)
			if [ -n "$testmod" ]; then
				body=$(head -n "$((testmod - 1))" "$f")
			else
				body=$(cat "$f")
			fi
			printf '%s\n' "$body" |
				grep -nE "$pattern" |
				grep -v "allow-$name:" |
				sed "s|^|$rel:|" || true
		done
	)

	[ -z "$hits" ] && return 0
	printf '%s\n' "$hits" >&2
	printf '\n%s: %s has a copy outside %s.\n' "$name" "$pattern" "$owner" >&2
	printf '%s\n' "$@" >&2
	fail=$((fail + 1))
}

rule days-to-seconds src/events.rs '(^|[^0-9_])(86_400|86400)([^0-9_]|$)' \
	'Use the one owner of date arithmetic instead:' \
	'' \
	'  events::cutoff_stamp(now_unix, keep_days)   the oldest day a retention keeps' \
	'  events::day_stamp(unix_seconds)             YYYY-MM-DD in UTC' \
	'  events::clock_stamp(unix_seconds)           HHMMSS in UTC' \
	'' \
	'Keeping N days means today plus the N-1 days before it. Being off by one is' \
	'silent: the program keeps a day too many and nothing notices.'

# The three shapes are what a short sha looks like: the bare slice, the min()
# clamp, and the length guard.
rule short-sha src/probe.rs '(\[\.\.8\]|sha\[\.\.8\.min\(|len\(\) >= 8)' \
	'Use the one abbreviation instead:' \
	'' \
	'  probe::short(sha)   eight characters, or the whole sha when it is shorter' \
	'' \
	'A sha can be shorter than eight characters in a test, so the guard is the' \
	'point and a bare slice is a panic waiting for one.'

rule day-stamp-shape src/events.rs 'len\(\) == 10' \
	'Use the one day-stamp check instead:' \
	'' \
	'  events::is_day_stamp(name)   whether a file or directory name is a date' \
	'' \
	'Retention deletes by name, so the check that stops it deleting something it' \
	'did not create has to be the same check everywhere.'

# Idle waits block on an event, not on a timer that re-checks a flag. The three
# remaining sleeps are each a bounded wait for a child or a backoff, marked on
# the line with allow-sleep-waits so a new timer loop has to say why.
rule sleep-waits src/wake.rs 'thread::sleep' \
	'Use an event wait instead:' \
	'' \
	'  wake::Stop::wait / wait_change, or poll() on the stop pipe.' \
	'' \
	'An idle thread that wakes on a timer costs a fixed share of a core forever.'

# Tests write into scratch space they own and remove, never a fixed path.
rule scratch-root src/testutil.rs 'std::env::temp_dir' \
	'Use testutil::scratch(name), which owns and removes the directory:' \
	'' \
	'  let base = crate::testutil::scratch("name");'

if [ "$fail" -gt 0 ]; then
	printf '\n%s concept(s) written down more than once.\n' "$fail" >&2
	exit 1
fi

printf 'ok: days, short shas and day stamps each have one owner\n'
