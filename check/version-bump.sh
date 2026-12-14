#!/bin/sh
# Code changes bump the package version in the same change.
#
# Startup prints the version on the webhook listener line, so the journal is the
# operator's evidence for which build is running. Code that moves without a
# bump leaves that line naming the old build while the new binary serves, and
# the next diagnosis starts from a fact that is no longer true.
#
# Scope is the shipped code: src/, Cargo.toml, and run.sh. Documentation and
# the check scripts themselves can change without a bump, because neither runs
# as the service. The comparison is against the parent of HEAD plus the
# uncommitted diff, so the same check bites before a commit locally and on a
# clean checkout in CI.
set -eu

here=$(git -C "$(dirname -- "$0")" rev-parse --show-toplevel 2>/dev/null || true)
if [ -z "$here" ]; then
	printf 'ok: not a git checkout, version bump not checked\n'
	exit 0
fi

if ! git -C "$here" rev-parse -q --verify HEAD >/dev/null 2>&1; then
	printf 'ok: no HEAD yet, version bump not checked\n'
	exit 0
fi

version_in() {
	# $1 is a file, or "-" to read Cargo.toml from standard input.
	if [ "$1" = "-" ]; then
		sed -n 's/^version[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1
	else
		sed -n 's/^version[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "$1" | head -n 1
	fi
}

current=$(version_in "$here/Cargo.toml")
if [ -z "$current" ]; then
	printf 'cannot read the package version from %s/Cargo.toml\n' "$here" >&2
	exit 1
fi

scope="src Cargo.toml run.sh"

if git -C "$here" rev-parse -q --verify HEAD~1 >/dev/null 2>&1; then
	base=$(git -C "$here" show HEAD~1:Cargo.toml | version_in -)
	committed=$(git -C "$here" diff --name-only HEAD~1 HEAD -- $scope)
else
	base=$(git -C "$here" show HEAD:Cargo.toml | version_in -)
	committed=""
fi

if [ -z "$base" ]; then
	printf 'cannot read the package version at the base revision\n' >&2
	exit 1
fi

# Staged and unstaged changes against HEAD, plus untracked code files.
uncommitted=$(
	{
		git -C "$here" diff --name-only HEAD -- $scope
		git -C "$here" ls-files --others --exclude-standard -- $scope
	}
)

if [ -z "$committed$uncommitted" ]; then
	printf 'ok: no code change, no version bump needed\n'
	exit 0
fi

if [ "$current" != "$base" ]; then
	printf 'ok: version bumped %s -> %s\n' "$base" "$current"
	exit 0
fi

printf 'code changed but the package version is still %s.\n' "$current" >&2
printf 'Startup prints this version, so a bump belongs in the same change.\n' >&2
printf 'Changed code:\n' >&2
printf '%s\n%s\n' "$committed" "$uncommitted" | sed '/^$/d' | while IFS= read -r f; do
	printf '  %s\n' "$f" >&2
done
printf 'Bump version in Cargo.toml (and let Cargo.lock follow), then rerun check.sh.\n' >&2
exit 1
