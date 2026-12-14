#!/bin/sh
# Stop a hooksd that this skill started. Never kills by process name.
#
#   stop-daemon.sh <pid>
#
# Sends TERM (hooksd shuts down its own process groups), waits for it to exit,
# and only then reports. Evidence is left alone.

set -u

pid=${1:-}

if [ -z "$pid" ]; then
	printf 'usage: stop-daemon.sh <pid>\n' >&2
	exit 2
fi
if ! kill -0 "$pid" 2>/dev/null; then
	printf 'stop-daemon.sh: pid %s is already gone\n' "$pid"
	exit 0
fi

# Confirm it is ours before signalling anything.
cmd=$(tr '\0' ' ' <"/proc/$pid/cmdline" 2>/dev/null || echo '')
case $cmd in
*hooksd*) ;;
*)
	printf 'stop-daemon.sh: pid %s is not hooksd (%s), refusing\n' "$pid" "$cmd" >&2
	exit 1
	;;
esac

kill -TERM "$pid" 2>/dev/null || true
i=0
while [ $i -lt 300 ]; do
	if ! kill -0 "$pid" 2>/dev/null; then
		printf 'stop-daemon.sh: pid %s exited cleanly\n' "$pid"
		exit 0
	fi
	sleep 0.1
	i=$((i + 1))
done

kill -KILL "$pid" 2>/dev/null || true
printf 'stop-daemon.sh: pid %s ignored TERM for 30s, killed\n' "$pid" >&2
exit 1
