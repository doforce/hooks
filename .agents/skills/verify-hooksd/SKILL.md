---
name: verify-hooksd
description: Drive the hooksd binary end to end and capture proof. Use when verifying that a git-branch watcher actually notices a commit, runs commands, updates a working directory, answers a webhook, or rotates its logs, and when checking a built binary rather than the test suite.
---

# Verify hooksd

hooksd has no UI: prove behaviour by changing a real branch, running the real
binary, and asserting on the side effect, not by running the test suite. Every
proof drives `serve`; a job does nothing until an authenticated webhook names it.

## Scripts

Scripts in `scripts/` take explicit arguments. Run `scripts/<name>.sh` with no
arguments for its usage line; each one refuses a base dir whose path does not
contain `hooksd-verify`.

| script | use |
| --- | --- |
| `scaffold-remote.sh` | bare remote, a clone, an empty job dir |
| `push-change.sh` | commit and push a change, print the new sha |
| `start-daemon.sh` | start `serve --foreground`, wait for `watching`, print pid |
| `hook.sh` | send an authenticated webhook, print the status line |
| `doctor.sh` | read-only "is this instance worth driving" check; exit 1 means do not drive |
| `stop-daemon.sh` | TERM, wait, report |
| `idle-cost.sh` | CPU share and wakeups of a running daemon |
| `cleanup.sh` | stop what we started, keep `evidence/` |

## Drive

Build once (`cargo build --release`), then:

    base=/root/build/hooksd-verify/<name>
    scripts/scaffold-remote.sh "$base" main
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

The second hook answers `202` either way; the event log carries one `success`
then one `unchanged`, and `deployed.txt` is written once. `push-change.sh`
between the two makes the second hook run the commands again.

## Evidence

Keep proofs under `$base/evidence/`; `cleanup.sh` preserves that dir and
nothing else. Capture the exact command, the daemon output, the side effect, and
the matching event line. Prove a skipped run by absence. After a timeout or
shutdown, look for stray children with `ps -eo pid,pgid,args`; for idle cost run
`scripts/idle-cost.sh <pid> 20` and assert `cpu_share_of_one_core` and
`wakes_per_s`.

## Cleanup

    scripts/stop-daemon.sh <pid>
    scripts/cleanup.sh "$base" --keep-logs
    find "$base/evidence" -type f

An empty `find` means cleanup ate the proof.
