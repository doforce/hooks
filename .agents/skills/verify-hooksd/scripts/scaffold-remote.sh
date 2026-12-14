#!/bin/sh
# Build a throwaway remote git repository plus a working clone, for driving hooksd.
#
#   scaffold-remote.sh <base-dir> [branch ...]
#
# Creates:
#   <base-dir>/origin.git     bare repo, the "remote" hooksd will poll
#   <base-dir>/work           a clone, committed to and pushed from
#   <base-dir>/site           an empty dir to use as a job's dir
#
# Prints the base dir on stdout when it succeeds. Rebuilding over the same base
# dir starts from scratch.

set -eu

base=${1:-}
shift || true
# Every remaining argument is a branch name, which is what the usage line says.
branches=${*:-main}

if [ -z "$base" ]; then
	printf 'usage: scaffold-remote.sh <base-dir> [branch ...]\n' >&2
	exit 2
fi

# Refuse to rm -rf anything that is not obviously ours.
case $base in
*/hooksd-verify/*) ;;
*)
	printf 'scaffold-remote.sh: base dir must be under a "hooksd-verify" path, got %s\n' "$base" >&2
	exit 2
	;;
esac

rm -rf "$base"
mkdir -p "$base/site"
git init -q --bare "$base/origin.git"
git clone -q "$base/origin.git" "$base/work"
cd "$base/work"
git config user.email verify@example.invalid
git config user.name "hooksd verify"
git config commit.gpgsign false

printf 'v1\n' > state.txt
git add state.txt
git commit -q -m "initial commit"
primary=$(printf '%s\n' $branches | head -1)
# Rename to the primary branch first: a clone of an empty repo starts on an
# unborn `master`, so `-f` on a sibling name would fail for lack of a ref.
git branch -M "$primary"
# Every other branch starts at the same commit as the primary.
for branch in $branches; do
	if [ "$branch" != "$primary" ]; then
		git branch "$branch" "$primary"
	fi
done
git push -q origin --all

printf '%s\n' "$base"
