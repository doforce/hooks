#!/bin/sh
# Every list the manual states is a list the code holds.
#
# A wall of prose cannot be checked, but the enumerations can: a status code, an
# event name and a config key are lists the code already holds, and the manual
# writes them out for a reader. This compares the two and fails on a name that
# appears in one place only.
#
# The code side is read from named constants next to the behaviour they describe
# (Status::code / reason, Kind::as_str, TOP_KEYS / JOB_KEYS and the defaults), so
# the comparison is against the values the program actually emits rather than
# against a second copy.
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

# Constant <name> from a rust file, e.g. const_of src/webhook.rs CODE_ACCEPTED.
const_of() {
	sed -n "s/^pub const $2: [^=]*= *\"\\{0,1\\}\([^\";]*\\)\"\\{0,1\\};.*/\\1/p" "$1" | head -n 1
}

# Names of the constants with a given prefix, one per line.
const_names() {
	sed -n "s/^pub const \($2[A-Z_]*\):.*/\\1/p" "$1" | sort -u
}

# True when the space/newline separated list $1 holds the word $2.
contains() {
	for word in $1; do
		[ "$word" = "$2" ] && return 0
	done
	return 1
}

docs=$(find . -name '*.md' -not -path './target/*' -not -path './.git/*' | sort)

# --- HTTP statuses ---------------------------------------------------------
statuses=src/webhook.rs
codes=$(
	for name in $(const_names "$statuses" CODE_); do
		const_of "$statuses" "$name"
	done | sort -u
)
if [ -z "$codes" ]; then
	note "$statuses: cannot find the CODE_* constants; if they moved, update check/doc-drift.sh"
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
		contains "$codes" "$code" ||
			note "$f:$line: status $code is not one this program answers (see Status in $statuses)"
	done <<END
$hits
END
done

# --- Event names -----------------------------------------------------------
#
# The NAME_* constants are what Kind::as_str returns and what appears in the
# event file and on the console line. The manual lists them in one sentence; a
# name in the list that the code never emits sends a reader grepping for a
# record that cannot exist.
events=$(
	for name in $(const_names src/daemon.rs NAME_); do
		const_of src/daemon.rs "$name"
	done | sort -u
)
[ -z "$events" ] && note "src/daemon.rs: cannot find the NAME_* constants; if they moved, update check/doc-drift.sh"

# A tree without a manual has nothing to drift from; the manual is optional.
if [ -f README.md ]; then
	listed=$(
		sed -n '/^`event` is one of/p' README.md |
			sed 's/.*is one of//' |
			grep -oE '`[a-z_]+`' | tr -d '`' | sort -u
	)
	if [ -z "$listed" ]; then
		note "README.md: cannot find the event list sentence; if it was reworded, update check/doc-drift.sh"
	fi

	for name in $listed; do
		contains "$events" "$name" || note "README.md: event \"$name\" is listed but nothing emits it"
	done
	for name in $events; do
		contains "$listed" "$name" || note "README.md: event \"$name\" exists but the list of events omits it"
	done
fi

# --- Config keys and defaults ---------------------------------------------
top=$(sed -n '/^pub const TOP_KEYS/,/];/p' src/config.rs | grep -oE '"[a-z_]+"' | tr -d '"' | sort -u)
job=$(sed -n '/^pub const JOB_KEYS/,/];/p' src/config.rs | grep -oE '"[a-z_]+"' | tr -d '"' | sort -u)
[ -z "$top" ] && note "src/config.rs: cannot find TOP_KEYS; if it moved, update check/doc-drift.sh"
[ -z "$job" ] && note "src/config.rs: cannot find JOB_KEYS; if it moved, update check/doc-drift.sh"

if [ -f README.md ]; then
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
		contains "$readme_top" "$key" ||
			note "README.md: top-level key \"$key\" is accepted but not documented"
	done
	for key in $readme_top; do
		contains "$top" "$key" ||
			note "README.md: top-level key \"$key\" is documented but not accepted"
	done
	for key in $job; do
		contains "$readme_job" "$key" ||
			note "README.md: job key \"$key\" is accepted but not documented"
	done
	for key in $readme_job; do
		contains "$job" "$key" ||
			note "README.md: job key \"$key\" is documented but not accepted"
	done
fi
fi

# The defaults the key tables print, read from the named constants next to the
# parser. A default that moves in code and not in the table is a reader
# following a number the program does not use.
check_default() {
	[ -f README.md ] || return 0
	key=$1
	want=$2
	have=$(grep -E "^\\| \`$key\` \\| " README.md | head -n 1 | awk -F'|' '{print $3}' | tr -d ' `')
	if [ "$have" != "$want" ]; then
		note "README.md: default for \"$key\" is \"$have\", code says \"$want\""
	fi
}

check_default state_dir "$(const_of src/config.rs DEFAULT_STATE_DIR)"
check_default keep_run_logs "$(const_of src/config.rs DEFAULT_KEEP_RUN_LOGS)"
check_default keep_event_logs "$(const_of src/config.rs DEFAULT_KEEP_EVENT_LOGS)"
check_default timeout "$(const_of src/config.rs DEFAULT_TIMEOUT)"
check_default max_attempts "$(const_of src/config.rs DEFAULT_MAX_ATTEMPTS)"
check_default sync '"run"'
check_default clean false

# The shipped example is documentation too: every key it shows has to be one
# the parser accepts, or a reader copies a key that is rejected as unknown.
example=$(grep -vE '^[[:space:]]*(#|$)' examples/jobs.yaml | sed -n 's/^ *\([a-z_]*\):.*/\1/p' | sort -u)
for key in $example; do
	if ! contains "$top" "$key" && ! contains "$job" "$key"; then
		note "examples/jobs.yaml: key \"$key\" is not accepted by the parser"
	fi
done

# --- Systemd unit stays narrower than nothing ------------------------------
#
# The shipped unit deliberately omits ProtectSystem=strict: it cannot know the
# directories a config names, so a fixed read-only list breaks checkouts and
# builds and the failure reads as a bad command. run.sh generates the same unit.
unit=examples/hooksd.service
if grep -qE '^ProtectSystem=(strict|full)' "$unit"; then
	note "$unit: ProtectSystem=strict/full breaks job directories the unit cannot name"
fi
if ! grep -qE '^KillMode=mixed' "$unit"; then
	note "$unit: KillMode=mixed is what lets the daemon take its own process groups down"
fi
if grep -qE '^[[:space:]]*"ProtectSystem=(strict|full)' run.sh; then
	note "run.sh: the generated unit must not restrict the filesystem"
fi
if ! grep -q '"KillMode=mixed"' run.sh; then
	note "run.sh: the generated unit lost KillMode=mixed"
fi

# --- No third-party crates ------------------------------------------------
if sed -n '/^\[dependencies\]/,/^\[/p' Cargo.toml | grep -qE '^[A-Za-z0-9_-]+ *='; then
	note "Cargo.toml: dependencies are not allowed; this program is std-only"
fi

if [ "$fail" -gt 0 ]; then
	cat >&2 <<'MSG'

A document and the code disagree about a list or a default. Update the document,
or move the list into the code so this check can find it again:

  statuses   the CODE_* / REASON_* constants in src/webhook.rs
  events     the NAME_* constants in src/daemon.rs, listed in README under the event sentence
  keys       TOP_KEYS and JOB_KEYS in src/config.rs, tabled in README under Configure
  defaults   DEFAULT_* in src/config.rs, printed in README's key tables
MSG
	exit 1
fi

printf 'ok: statuses, events, config keys, defaults and the shipped unit agree with the code\n'
