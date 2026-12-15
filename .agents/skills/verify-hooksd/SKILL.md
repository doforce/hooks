---
name: verify-hooksd
description: Drive the hooksd binary end to end and capture proof. Use when verifying that a git-branch watcher actually notices a commit, runs commands, updates a working directory, answers a webhook, or rotates its logs, and when checking a built binary rather than the test suite.
---

# Verify hooksd

hooksd is one binary with no UI: driving it means running it against a config
file and reading what it prints and writes. Prove behaviour by changing a real
branch, running the real binary, and asserting on the side effect, not by
running the test suite.

## Scripts

Scripts in `scripts/` take explicit arguments and can be run directly:

| script | use |
| --- | --- |
| `scaffold-remote.sh <base-dir> [branch...]` | throwaway bare remote, a clone, and an empty job dir |
| `push-change.sh <base-dir> [content]` | commit and push a change, print the new sha |
| `start-daemon.sh <base-dir> [addr]` | start `serve --foreground` in the background, wait until watching, print pid |
| `hook.sh <base-dir> [job-id]` | send an authenticated webhook and print the status line |
| `doctor.sh <base-dir> [pid]` | read-only "is this instance worth driving" check |
| `stop-daemon.sh <pid>` | TERM, wait, report |
| `idle-cost.sh <pid> [seconds]` | CPU and wakeups of a running daemon |
| `cleanup.sh <base-dir> [--keep-logs]` | stop what we started, delete scratch, keep evidence |

Base dirs must contain `hooksd-verify` in their path; scaffold and cleanup
refuse anything else.

## Launch

Build once and check the version:

    cd <repo root>
    cargo build --release
    ./target/release/hooksd --version

Modes:

| mode | behaviour |
| --- | --- |
| `--config F --check` | validate and print the plan, change nothing |
| `--config F serve [addr]` | run jobs and serve webhooks (the default) |

Every proof drives `serve`: a job does nothing until a webhook names it. Use
`pid=$(scripts/start-daemon.sh "$base" 127.0.0.1:8931)`. It waits for the
`watching` log line rather than a pid, and `--foreground` puts events on
stderr. A `--check` run proves the plan and nothing else.

## Doctor

Run before driving and after anything looks wrong:

    scripts/doctor.sh "$base" "$pid"

Exit 1 means do not drive it. It is read-only: checks the binary version, that
the pid is hooksd, and that state/log paths belong to this base dir.

## Drive

Shape of one drive (see `examples/jobs.yaml` for every config key):

    base=/root/build/hooksd-verify/<name>
    .agents/skills/verify-hooksd/scripts/scaffold-remote.sh "$base" main
    cat >"$base/jobs.yaml" <<YAML
    state_dir: $base/state
    log_dir: $base/logs
    jobs:
      - id: site
        url: $base/origin.git
        branch: main
        dir: $base/site
        sync: checkout
        run: "git rev-parse HEAD > deployed.txt"
    YAML
    scripts/doctor.sh "$base"
    ./target/release/hooksd --config "$base/jobs.yaml" --check
    pid=$(scripts/start-daemon.sh "$base" 127.0.0.1:8931)
    scripts/hook.sh "$base" site
    scripts/hook.sh "$base" site

The second hook proves the recorded commit is honoured: it answers `202`
either way, the event log carries one `success` and then one `unchanged`, and
`deployed.txt` is written once. A `push-change.sh` call between the two makes
the second hook run the commands again.

Assert on user-visible output: the config plan, the HTTP status for a webhook,
the side effect (files written, commit checked out), and the matching event log
line.

## Evidence

Keep proofs under `$base/evidence/`; `cleanup.sh` preserves that dir and
nothing else. Capture the exact command, the cycle or daemon output, the side
effect, and the matching event line. Prove a skipped run by absence (no second
line, counter unchanged). After a timeout or shutdown, look for stray children
with `ps -eo pid,pgid,args`. For idle cost, run `scripts/idle-cost.sh <pid> 20`
and assert `cpu_share_of_one_core` and `wakes_per_s`.

## Cleanup

    scripts/stop-daemon.sh <pid>
    scripts/cleanup.sh "$base" --keep-logs
    find "$base/evidence" -type f

An empty `find` means cleanup ate the proof. `cleanup.sh` stops only hooksd
whose `--config` names this base dir, never by process name.
