#!/bin/sh
# Push a new commit to the scaffolded remote, the way a real deploy would start.
#
#   push-change.sh <base-dir> [content]
#
# Appends to state.txt so every call produces a new commit, then prints the new
# commit sha, which is what the event log should eventually show.

set -eu

base=${1:-}
content=${2:-change}

if [ -z "$base" ] || [ ! -d "$base/work" ]; then
	printf 'usage: push-change.sh <base-dir> [content]\n' >&2
	exit 2
fi

cd "$base/work"
printf '%s\n' "$content" >> state.txt
git commit -q -am "verify: $content"
git push -q origin HEAD
git rev-parse HEAD
