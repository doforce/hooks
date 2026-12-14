#!/bin/sh
# One way for a shell script to find the repository root.
#
# Two scripts resolved it by counting "/.." segments. Both were one level short
# and silently looked in a directory that exists but holds nothing useful, so
# the failure read as "the binary is missing" rather than "the path is wrong".
# Counting depth breaks the moment a file moves, and every copy is a fresh
# chance to be wrong.
#
# Ask git instead: it already knows, works from any depth, and needs nothing to
# stay in sync with the layout.
#
# Escape hatch: put `allow-hand-walked-root: <reason>` on the offending line.
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)

# The shape being banned is finding a root: a value computed from "$0" and then
# walked upward. A temporary directory next to $base is not a root, so the
# "$0" anchor is what keeps this precise rather than merely suspicious.
pattern='\$0.*\.\./'

hits=$(
	find "$here" -name '*.sh' -not -path "$here/target/*" -not -path "$here/.git/*" \
		-not -path "$here/check/*" -print |
		sort |
		while IFS= read -r f; do
			rel=${f#"$here"/}
			grep -nE "$pattern" "$f" |
				grep -v 'allow-hand-walked-root:' |
				sed "s|^|$rel:|" || true
		done
)

if [ -n "$hits" ]; then
	printf '%s
' "$hits" >&2
	cat >&2 <<'MSG'

A script is walking up from its own location with "/.." to find the repository
root. That is how two scripts ended up one level short and reported a missing
binary instead of a wrong path.

Use, instead:

  root=$(git -C "$(dirname -- "$0")" rev-parse --show-toplevel)

or publish the path from one place rather than recomputing it per script.
MSG
	exit 1
fi

printf 'ok: no script finds the root by counting directories
'
