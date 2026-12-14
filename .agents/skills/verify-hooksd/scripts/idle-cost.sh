#!/bin/sh
# Measure what a running hooksd costs while it has nothing to do.
#
#   idle-cost.sh <pid> [seconds]
#
# Prints, for the window: total CPU used by the process (all threads), its wake
# count, and a per-thread breakdown. The number that matters is CPU as a share
# of one core, because that is what the machine pays for an idle watcher.
#
# Reads /proc and /proc/<pid>/task, so it works on any Linux without tooling.
# Clock ticks are assumed to be 100 Hz, which is the default on every distro
# kernel this program targets; a mismatch would scale the CPU column and leave
# the wake counts intact.

set -eu

pid=${1:-}
seconds=${2:-20}

if [ -z "$pid" ]; then
	printf 'usage: idle-cost.sh <pid> [seconds]\n' >&2
	exit 2
fi
if [ ! -d "/proc/$pid" ]; then
	printf 'idle-cost.sh: pid %s is not running\n' "$pid" >&2
	exit 1
fi

snapshot() {
	for task in /proc/"$pid"/task/*; do
		tid=${task##*/}
		[ -r "$task/stat" ] || continue
		# Fields 14 and 15 are utime and stime. comm can contain spaces and
		# parentheses, so count from the last ')' instead of splitting the line.
		set -- $(sed 's/^.*) //' "$task/stat")
		cpu=$((${12} + ${13}))
		wakes=0
		if [ -r "$task/status" ]; then
			wakes=$(sed -n 's/^voluntary_ctxt_switches:[[:space:]]*//p' "$task/status")
		fi
		printf '%s %s %s\n' "$tid" "$cpu" "$wakes"
	done
}

before=$(snapshot)
start=$(date +%s%N)
sleep "$seconds"
elapsed_ms=$(( ($(date +%s%N) - start) / 1000000 ))
after=$(snapshot)

printf '%s\n' "$before" >/tmp/.idle-cost-before.$$
printf '%s\n' "$after" >/tmp/.idle-cost-after.$$

printf 'pid=%s window=%sms\n' "$pid" "$elapsed_ms"
printf '%-8s %10s %12s\n' tid cpu_ms wakes_per_s
awk '
	NR == FNR { cpu[$1] = $2; wake[$1] = $3; next }
	{
		dt = ($2 - cpu[$1]) * 10
		dw = ($3 - wake[$1])
		if (dt < 0) dt = 0
		if (dw < 0) dw = 0
		printf "%-8s %10.1f %12.1f\n", $1, dt, dw * 1000 / '"$elapsed_ms"'
		total += dt
		allwakes += dw
	}
	END {
		printf "%-8s %10.1f %12.1f\n", "total", total, allwakes * 1000 / '"$elapsed_ms"'
		printf "\ncpu_share_of_one_core=%.3f%%\n", total * 100 / '"$elapsed_ms"'
	}
' /tmp/.idle-cost-before.$$ /tmp/.idle-cost-after.$$

rm -f /tmp/.idle-cost-before.$$ /tmp/.idle-cost-after.$$
