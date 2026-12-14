#!/bin/sh
# Every fact the manual states about the program is a fact the program holds.
#
# Three documentation bugs in one day, each a sentence that was true and then was
# not, and nothing failed when it stopped being true:
#
#   README said "--foreground echoes one JSON line per event" for a release after
#   events became CSV, because only the unit files above it were updated.
#   The verification skill listed "415 for a non-JSON content type" after the
#   415 branch and its reason phrase were deleted.
#   The feature map still said "an authenticated JSON request" after the JSON
#   content-type requirement was dropped, so a verifier would have sent JSON.
#
# A wall of prose cannot be checked, but the enumerations can: a status code, an
# event name and a config key are lists the code already holds. This compares
# the docs' lists against the code's lists and fails on a name that appears in
# one place only.
#
# Escape hatch: put `allow-doc-drift: <reason>` on the offending line, for a
# sentence that names a value on purpose without claiming the program emits it.
set -eu

root=$(git -C "$(dirname -- "$0")" rev-parse --show-toplevel)
cd "$root"

fail=0
note() {
	printf '%s\n' "$*" >&2
	fail=$((fail + 1))
}

docs=$(find . -name '*.md' -not -path './target/*' -not -path './.git/*' | sort)

# --- HTTP statuses ---------------------------------------------------------
statuses=src/webhook.rs
# The Status enum is the set of answers the endpoint can give, so it is the
# source of truth. A status the docs name and the enum does not hold is an
# answer the program cannot give; that is exactly how 415 outlived its branch.
codes=$(
	sed -n '/^    pub fn code(self)/,/^    }/p' "$statuses" |
		grep -oE '=> [1-5][0-9][0-9]' | grep -oE '[1-5][0-9][0-9]' | sort -u | tr '\n' ' '
)
if [ -z "$codes" ]; then
	note "$statuses: cannot find Status::code(); if it moved, update check/doc-drift.sh"
fi

# Every status a doc names has to be one this program can answer. Only 4xx and
# 5xx are scored: 200, 203 and 204 appear in addresses and header names, and the
# one success status the endpoint answers is asserted by webhook.rs itself.
for f in $docs; do
	hits=$(
		grep -noE '\b[45][0-9][0-9]\b' "$f" |
			grep -v 'allow-doc-drift:' || true
	)
	[ -z "$hits" ] && continue
	while IFS=: read -r line code; do
		[ -z "$code" ] && continue
		case " $codes " in
		*" $code "*) ;;
		*) note "$f:$line: status $code is not one this program answers (see Status in $statuses)" ;;
		esac
	done <<EOF
$hits
EOF
done

# --- Event names -----------------------------------------------------------
#
# Kind::as_str is the set of names that can appear in the event file and on
# the console line. The manual lists them in one sentence; a name in the list
# that the code never emits sends a reader grepping for a record that cannot
# exist.
events=$(
	sed -n '/^    pub fn as_str(self)/,/^    }/p' src/daemon.rs |
		grep -oE '"[a-z_]+"' | tr -d '"' | sort -u
)
[ -z "$events" ] && note "src/daemon.rs: cannot find Kind::as_str(); if it moved, update check/doc-drift.sh"

listed=$(
	sed -n '/^`event` is one of/p' README.md |
		sed 's/.*is one of//' |
		grep -oE '`[a-z_]+`' | tr -d '`' | sort -u
)
if [ -z "$listed" ]; then
	note "README.md: cannot find the event list sentence; if it was reworded, update check/doc-drift.sh"
fi

for name in $listed; do
	case " $(printf '%s\n' "$events" | tr '\n' ' ') " in
	*" $name "*) ;;
	*) note "README.md: event \"$name\" is listed but nothing emits it" ;;
	esac
done
for name in $events; do
	case " $(printf '%s\n' "$listed" | tr '\n' ' ') " in
	*" $name "*) ;;
	*) note "README.md: event \"$name\" exists but the list of events omits it" ;;
	esac
done

# --- Config keys -----------------------------------------------------------
#
# TOP_KEYS and JOB_KEYS are what the parser accepts, and the README tables are
# what a reader believes it accepts. A key in one and not the other is either a
# documented key that is rejected as unknown, or a key nobody can discover.
top=$(sed -n '/^const TOP_KEYS/,/];/p' src/config.rs | grep -oE '"[a-z_]+"' | tr -d '"' | sort -u)
job=$(sed -n '/^const JOB_KEYS/,/];/p' src/config.rs | grep -oE '"[a-z_]+"' | tr -d '"' | sort -u)
[ -z "$top" ] && note "src/config.rs: cannot find TOP_KEYS; if it moved, update check/doc-drift.sh"
[ -z "$job" ] && note "src/config.rs: cannot find JOB_KEYS; if it moved, update check/doc-drift.sh"

readme_top=$(
	awk '/^## Configure/,/^Per job:/' README.md |
		grep -E '^\| `[a-z_]+`' | sed -n 's/^| `\([a-z_]*\)`.*/\1/p' | sort -u
)
readme_job=$(
	awk '/^Per job:/,0' README.md |
		grep -E '^\| `[a-z_]+`' | sed -n 's/^| `\([a-z_]*\)`.*/\1/p' | sort -u
)
if [ -z "$readme_top" ] || [ -z "$readme_job" ]; then
	note "README.md: cannot find the key tables under Configure; if they were reworded, update check/doc-drift.sh"
else
	for key in $top; do
		case " $(printf '%s\n' "$readme_top" | tr '\n' ' ') " in
		*" $key "*) ;;
		*) note "README.md: top-level key \"$key\" is accepted but not documented" ;;
		esac
	done
	for key in $readme_top; do
		case " $(printf '%s\n' "$top" | tr '\n' ' ') " in
		*" $key "*) ;;
		*) note "README.md: top-level key \"$key\" is documented but not accepted" ;;
		esac
	done
	for key in $job; do
		case " $(printf '%s\n' "$readme_job" | tr '\n' ' ') " in
		*" $key "*) ;;
		*) note "README.md: job key \"$key\" is accepted but not documented" ;;
		esac
	done
	for key in $readme_job; do
		case " $(printf '%s\n' "$job" | tr '\n' ' ') " in
		*" $key "*) ;;
		*) note "README.md: job key \"$key\" is documented but not accepted" ;;
		esac
	done
fi

if [ "$fail" -gt 0 ]; then
	cat >&2 <<'MSG'

A document and the code disagree about a list. Update the document, or move the
list into the code so this check can find it again:

  statuses   the Status enum in src/webhook.rs, whose code() and reason() print it
  events     Kind::as_str in src/daemon.rs, listed in README under the event sentence
  keys       TOP_KEYS and JOB_KEYS in src/config.rs, tabled in README under Configure
MSG
	exit 1
fi

printf 'ok: statuses, events and config keys agree with the code\n'