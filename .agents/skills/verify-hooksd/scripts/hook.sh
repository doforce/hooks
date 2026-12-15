#!/bin/sh
# Send an authenticated webhook for a job and print the response status line.
#
#   hook.sh <base-dir> [job-id] [addr]
#
# <base-dir> is the verification scratch dir, used to find HOOKS_SECRET. The job
# id defaults to "site" and the address to 127.0.0.1:8931, matching
# start-daemon.sh. Nothing about the branch is asserted here: a 202 only means
# the hint arrived, and the event log is what says whether anything ran.

set -eu

base=${1:-}
job=${2:-site}
addr=${3:-127.0.0.1:8931}

if [ -z "$base" ]; then
	printf 'usage: hook.sh <base-dir> [job-id] [addr]\n' >&2
	exit 2
fi
if [ -z "${HOOKS_SECRET:-}" ]; then
	if [ -f "$base/evidence/env" ]; then
		# shellcheck disable=SC1091
		. "$base/evidence/env"
	fi
fi
if [ -z "${HOOKS_SECRET:-}" ]; then
	printf 'hook.sh: HOOKS_SECRET is not set; export it or write it to %s/evidence/env\n' "$base" >&2
	exit 2
fi

# -s keeps the body out of the evidence; the status line is the proof.
response=$(curl -s -o /dev/null -w '%{http_code} %{url_effective}' \
	"http://$addr/hook/$job?k=$HOOKS_SECRET")
printf '%s\n' "$response"
