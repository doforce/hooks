---
name: verify-hooksd
description: Drive the hooksd binary end to end and capture proof. Use when verifying that a change to a git-branch watcher actually notices a commit, runs commands, updates a working directory, answers a webhook, or rotates its logs, and when checking a built binary rather than the test suite.
---

# Verify hooksd

hooksd watches remote git branches and runs commands when a branch tip moves. It
is one binary with no UI and no API, so "driving the app" means running the
binary against a config file and reading what it prints and writes.

The rule for every proof here: change a real branch, run the real binary, and
assert on the resulting files. Running the test suite is not a proof of
behaviour; it is a different activity.

Bundled scripts live in this skill's `scripts/` and are meant to be run
directly, all arguments explicit:

| script | use |
| --- | --- |
| `scripts/scaffold-remote.sh <base-dir> [branch...]` | build a throwaway remote plus a clone, and an empty dir for the job |
| `scripts/push-change.sh <base-dir> [content]` | commit and push, print the new sha |
| `scripts/start-daemon.sh <base-dir> [addr]` | start `serve --foreground` in the background, wait until it is usable, print the pid |
| `scripts/doctor.sh <base-dir> [pid]` | read-only "is this instance worth driving" check |
| `scripts/stop-daemon.sh <pid>` | TERM the pid, wait, report |
| `scripts/idle-cost.sh <pid> [seconds]` | CPU and wakeups of a running daemon, per thread |
| `scripts/cleanup.sh <base-dir> [--keep-logs]` | stop what we started, delete scratch, keep evidence |

Every base dir must be under a path containing `hooksd-verify`. The scaffold
and cleanup scripts refuse anything else, which is what stops a typo from
becoming an `rm -rf` of something that matters.

## Launch

There is no server to keep alive for most proofs. Launch means one build, then
run the binary in the mode the proof needs.

Build once:

    cd <repo root>
    cargo build --release        # target/release/hooksd
    ./target/release/hooksd --version   # hooksd <the Cargo.toml version>

Four modes, and the choice matters for the proof:

| mode | what it does | use it when |
| --- | --- | --- |
| `--config F --check` | validates and prints the plan, changes nothing | before anything else, and to prove rejection |
| `--config F --once` | cycles poll-mode jobs once, runs what changed, exits 0 | proving run and checkout behaviour deterministically |
| `--config F watch` | polls poll-mode jobs forever | proving polling itself works |
| `--config F serve [addr]` | runs all jobs and accepts webhooks for webhook jobs | proving the webhook |

`--once` is the right default for a proof: it has a definite end, and two calls
in a row show both "it ran" and "it did not run again".

For a long-running drive, launch through the script so readiness is defined:

    pid=$(.agents/skills/verify-hooksd/scripts/start-daemon.sh "$base" 127.0.0.1:8931)

It waits for the `watching` line in the log, not for a pid, because a process
that answers can still be mid-startup. `--foreground` is what makes events
appear on stderr, which is why the captured log is worth keeping.

## Doctor

Run this whenever anything looks off, before debugging the app:

    .agents/skills/verify-hooksd/scripts/doctor.sh "$base" "$pid"

It is read-only. It checks that the binary exists and prints its version, that
the pid belongs to a hooksd (so a stale pid is never signalled), that the state
dir and lock are the ones this base dir owns, and whether a previous run left
`running/` records behind. Exit 1 means do not drive it.

## Drive

The full recipe for one feature, which is the shape every file in `features/`
follows:

    base=/root/build/hooksd-verify/poll-and-run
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
        mode: poll
        poll: 5
        run: "printf '%s\n' \"$(git rev-parse HEAD)\" > deployed.txt"
    YAML

    .agents/skills/verify-hooksd/scripts/doctor.sh "$base"
    ./target/release/hooksd --config "$base/jobs.yaml" --check
    ./target/release/hooksd --config "$base/jobs.yaml" --once
    ./target/release/hooksd --config "$base/jobs.yaml" --once

Stable handles to drive on, all of them user-visible output rather than internals:

- Config plan lines: `config ok: N job(s)`, `state: <path>`, `logs:  <path>`.
- Cycle results per job: `Ran(Success { .. })`, `Unchanged at <sha>`, `GaveUp`,
  `ProbeError(..)`, `Gone`, `Skipped`.
- Events, one CSV line per event on stderr with `--foreground` and one JSON
  object per line in `<log_dir>/events/<date>.jsonl`, each carrying `job`,
  `dir` and `event` fields.
- HTTP status from the webhook: `202` for a known webhook job, `401` for a
  bad or missing secret or signature, `405` for a method other than GET/POST,
  `404` for an unknown id or a poll-mode job, `400` for a malformed request,
  `431` for headers over 16 KiB, `413` for a body over 25 MiB.

Prefer asserting on those over exit codes alone, since exit 2 is a config
rejection while exit 1 is a runtime failure.

## Evidence

Put evidence under `$base/evidence/`. `cleanup.sh` preserves that directory
while deleting everything else, so a proof survives its own teardown.

Capture, per proof:

- The command that ran the binary, verbatim, so the run is reproducible.
- The cycle line printed by `--once`, or the captured stderr from a `serve`
  drive (`$base/evidence/daemon.stderr`).
- The resulting side effect: the file the run wrote, `git -C <dir> rev-parse HEAD`,
  the HTTP status.
- The matching event line from the event log, so the printed result and the
  recorded history agree.

Proof standards, specific to this program:

- Exercise the user path: config file, binary, real git repository. Do not call
  internal functions, and do not drive the test suite in place of the binary.
- Two cycles, not one. The first cycle of a fresh state dir always runs; only a
  second `Unchanged` proves the recorded commit is being honoured.
- Assert the side effect, not the log wording. The log says what happened; the
  marker file, the commit in the working directory and the HTTP status are what
  happened.
- When a run is supposed to be skipped, prove the skip by absence: the marker
  gets no second line, the counter file keeps its value.
- For a timeout or shutdown proof, look for strays with
  `ps -eo pid,pgid,args | grep <distinctive-marker>` after stopping, since a
  documented real failure is background children surviving their parent.
- For an idle-cost proof, run `scripts/idle-cost.sh <pid> 20` against a daemon
  with nothing to do and assert on the printed `cpu_share_of_one_core` and
  `wakes_per_s`. Measure time to exit with a shell loop on `kill -0`, not with
  `stop-daemon.sh`: its own 100 ms poll is coarser than the thing under test.

## Cleanup

    .agents/skills/verify-hooksd/scripts/stop-daemon.sh <pid>       # if you have the pid
    .agents/skills/verify-hooksd/scripts/cleanup.sh "$base" --keep-logs

`cleanup.sh` stops only hooksd processes whose `--config` names this base dir, so
it never kills an unrelated instance, and never kills by bare process name. It
removes the scaffolded repos, state and logs, and keeps `$base/evidence`.

After cleanup, confirm the evidence is still there:

    find "$base/evidence" -type f

An empty result means the cleanup ate the proof, which is a failure of the drive
rather than a tidy ending.

## Wiring a new feature

Reach for `features/README.md` and the file for the feature being changed. A
proof that drives one convenient entry point is incomplete when the map lists
features it did not cover. If a journey fails because the seed data lacks a
precondition, record why in that feature's `Gotchas` and fix the journey rather
than the assertion.
