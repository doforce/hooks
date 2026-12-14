# hooksd

Watch remote git branches and run commands when one moves. One static binary, no
third-party crates, and no runtime dependency beyond git and /bin/sh.

## What it does

Each job names a repository, a branch, a directory, and one or more commands. The
daemon asks git for the branch's current commit, compares it with the last commit
it fully processed, and runs the commands in that directory when the two differ.
A command that succeeds marks the commit as done. A command that fails is retried,
and after max_attempts the job gives up until the branch moves again.

## Install

    cargo build --release
    install -m 0755 target/release/hooksd /usr/local/bin/

## Configure

Config is YAML. Paths are relative to the config file, not to the daemon's
working directory.

    state_dir: state
    log_dir: logs
    keep_run_logs: 30
    keep_event_logs: 90

    jobs:
      - id: site
        url: git@github.com:me/site.git
        branch: main
        dir: /srv/site
        sync: checkout
        poll: 30
        timeout: 600
        retry: 60
        max_attempts: 3
        run:
          - npm ci
          - npm run build
          - systemctl reload nginx

`run` takes a string or a list. Commands run in order through /bin/sh, with the
job's directory as the working directory, and the first non-zero exit stops the
rest of the run. A single command can also be written inline.

| key | default | meaning |
| --- | --- | --- |
| `state_dir` | `.hooksd` | where job state and locks live |
| `log_dir` | `<state_dir>/logs` | where run output and events live |
| `keep_run_logs` | `30` | days of run output to keep, 0 disables pruning |
| `keep_event_logs` | `90` | days of event log to keep, 0 disables pruning |
| `jobs` | required | list of jobs |

Per job:

| key | default | meaning |
| --- | --- | --- |
| `id` | required | unique name, letters digits `.` `_` `-`, used in file and log names |
| `url` | required | anything git accepts, ssh or https |
| `branch` | required | bare branch name, `refs/heads/` is added for you |
| `dir` | required | working directory for the commands, must already exist |
| `run` | required | string or list of shell commands |
| `sync` | `"run"` | `"run"` leaves the directory alone, `"checkout"` fetches the branch into it |
| `clean` | `false` | with `sync: "checkout"`, run `git clean -qxdf` first. Deletes files |
| `poll` | `60` | seconds between checks, minimum 5 |
| `timeout` | `1800` | seconds a run may take before its process group is killed |
| `retry` | `30` | seconds to wait after a failed run |
| `max_attempts` | `5` | failed attempts per commit before giving up |
| `keep_run_logs` | from config | override the run-log retention for this job |
| `keep_event_logs` | from config | override the event retention for this job |

Unknown keys are an error, so a typo cannot silently do nothing.

The YAML reader covers what a config needs: nested maps, lists, flow collections
like `[a, b]`, quoted and plain scalars, comments, and `|` or `>` block
scalars. Anchors, aliases, tags, and tabs for indentation are rejected rather than
guessed at.

## Run

    hooksd --config /etc/hooksd/jobs.yaml --check     # validate, print the plan
    hooksd --config /etc/hooksd/jobs.yaml --once      # one pass, then exit
    hooksd --config /etc/hooksd/jobs.yaml             # poll forever
    hooksd --config /etc/hooksd/jobs.yaml serve       # also accept webhook hints
    hooksd --config /etc/hooksd/jobs.yaml serve 0.0.0.0:8931 --foreground

`--foreground` also echoes events to stderr. Without it they go only to the
JSONL file, which is what you want under systemd.

## Log rotation

Nothing needs logrotate. Output is already split by day, and files past their
retention are deleted at startup and again each time the calendar date changes.

| path | contents |
| --- | --- |
| `logs/<job>/<date>/<time>-<sha>.log` | the output of one run |
| `logs/events/<date>.jsonl` | one JSON record per event, all jobs |
| `state/state/<job>.json` | last processed commit and the attempt count |
| `state/running/<job>.json` | present only while a run is in flight |
| `state/hooksd.lock` | keeps two daemons off the same state directory |

Retention keeps today plus the N-1 days before it. `keep_event_logs` applies to
the shared day file. A job with a shorter `keep_event_logs` has only its own lines
removed from older files, so one noisy job cannot force another's history out.

An event record looks like this:

    {"ts":1797210307,"job":"site","event":"success","attempt":0,"max_attempts":3,
     "sha":"5ef16654...","prev":"4c1a2b93...",
     "log":"/srv/hooksd/logs/site/2023-11-14/221320-5ef16654.log","duration_ms":7085}

`event` is one of `success`, `failure`, `timeout`, `gave_up`, `checkout`, `checkout_failed`, `probe_error`, `branch_gone`, `run_failed`.

## Webhooks

With `serve`, a request to `http://host:port/hook/<id>` makes that job check its
remote immediately instead of waiting for the next poll.

The body is ignored and the request is not authenticated, on purpose. The commit
comparison stays the only thing that decides whether commands run, so a forged
request can do no more than make the daemon ask git once. Keep the port on
loopback, or behind a proxy, if others can reach it.

## Behaviour worth knowing

- A branch that no longer exists is reported as `branch_gone`, not as an error,
  and the last processed commit is kept, so a delete and re-create shows up as a
  normal change.
- Network and auth failures never count against `max_attempts`. Only the job's
  own commands do.
- Every run gets its own process group, so a timeout, a shutdown, or a plain
  successful exit takes background children down with it. A daemon killed with
  -9 leaves a `running/` record behind, and the next start kills that group
  before doing anything else.
- A job that has given up still polls, so a new commit starts it again.
- Two jobs may not share a directory.
- With `sync: "checkout"`, a non-empty directory that is not a git repository
  is refused rather than overwritten.

## Tests

    cargo test

The suite builds real git repositories and runs real processes, because the parts
that break are process groups, timeouts, paths, and dates. Set `HOOKSD_TEST_DIR`
to move the scratch space off a small tmpfs.
