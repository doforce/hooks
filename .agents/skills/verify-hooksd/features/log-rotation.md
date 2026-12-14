# Log rotation

## Sub-features

- Run output lands in `<log_dir>/<job>/<date>/<time>-<sha8>.log`.
- Events land in `<log_dir>/events/<date>.jsonl`, one JSON object per line.
- Days older than the retention are deleted at startup and when the date changes.
- A per-job retention may be shorter than the global one.
- State lives in `<state_dir>/state/<job>.json` and is not rotated away.

## How to get to it (user POV)

"I want to read what my deploy printed last Tuesday, and I do not want to run
logrotate."

## Driving it with the CLI

    base=/root/build/hooksd-verify/log-rotation
    .agents/skills/verify-hooksd/scripts/scaffold-remote.sh "$base" main
    # jobs.yaml with keep_run_logs: 2, keep_event_logs: 2

Plant old days, then run `--once` and check they are gone:

    mkdir -p "$base/logs/site/2020-01-01" "$base/logs/events"
    echo old >"$base/logs/site/2020-01-01/000000-deadbeef.log"
    echo '{"event":"old"}' >"$base/logs/events/2020-01-01.jsonl"

    hooksd --config "$base/jobs.yaml" --once
    find "$base/logs" -type f | sort

New run output and today's event file should remain; the 2020 day should not.
Retention counts today as day one, so `keep_run_logs: 2` keeps today and
yesterday.

## Gotchas

- Dates are UTC. A machine in another timezone can disagree with the calendar
  in front of you, so assert on files rather than on a guessed date string.
- Pruning runs at startup and on a date change, not on every cycle. A proof that
  plants an old day and expects it gone after one cycle is right only because
  startup pruned it.
- `keep_*: 0` disables pruning. It does not delete everything.
