#!/bin/sh
# Everything that must hold before a change is accepted.
#
# CI runs this verbatim, so a check added here is a check that runs for real.
# Nothing here is optional: a rule that never runs is worse than no rule, because
# the table in AGENTS.md points at it.
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)

printf '== rules that no compiler can state:\n'
for rule in "$here"/check/*.sh; do
	[ -f "$rule" ] || continue
	printf -- "-- %s\n" "${rule#"$here"/}"
	"$rule"
done

printf '== format\n'
if ! out=$(cargo fmt --manifest-path "$here/Cargo.toml" --check 2>&1); then
	printf '%s\n' "$out" >&2
	printf 'cargo fmt --check failed; run cargo fmt and commit the result\n' >&2
	exit 1
fi

printf '== tests\n'
cargo test --manifest-path "$here/Cargo.toml" --quiet

printf '== clippy\n'
if ! out=$(cargo clippy --manifest-path "$here/Cargo.toml" --quiet --all-targets 2>&1); then
	printf '%s\n' "$out" >&2
	printf 'clippy failed\n' >&2
	exit 1
fi
# A warning is a failure here: the repository claims clippy is clean, and a
# claim nothing checks is a claim that decays.
if printf '%s\n' "$out" | grep -qE '^warning'; then
	printf '%s\n' "$out" >&2
	printf 'clippy warnings are failures here; fix them rather than muting\n' >&2
	exit 1
fi

printf '\nall checks passed\n'
