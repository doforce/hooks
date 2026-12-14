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

    {
      // Paths are relative to this file, not to the daemon's working directory.
      "state_dir": "state",
      "jobs": [
        {
          "id": "site",
          "url": "git@github.com:me/site.git",
          "branch": "main",
          "dir": "/srv/site",
          "sync": "checkout",
          "poll": 30,
          "timeout": 600,
          "retry": 60,
          "max_attempts": 3,
          "run": ["npm ci", "npm run build", "systemctl reload nginx"]
        }
      ]
    }

`run` takes a string or an array. Commands run in order through /bin/sh, with the
job's directory as the working directory, and the first non-zero exit stops the
rest of the run.

| key | default | meaning |
| --- | --- | --- |
| `id` | required | unique name, letters digits `.` `_` `-`, used in file and log names |
| `url` | required | anything git accepts, ssh or https |
| `branch` | required | bare branch name, `refs/heads/` is added for you |
| `dir` | required | working directory for the commands, must already exist |
| `run` | required | string or array of shell commands |
| `sync` | `"run"` | `"run"` leaves the directory alone, `"checkout"` fetches the branch into it |
| `clean` | `false` | with `sync: "checkout"`, run `git clean -qxdf` first. Deletes files |
| `poll` | `60` | seconds between checks, minimum 5 |
| `timeout` | `1800` | seconds a run may take before its process group is killed |
| `retry` | `30` | seconds to wait after a failed run |
| `max_attempts` | `5` | failed attempts per commit before giving up |

Unknown keys are an error, so a typo cannot silently do nothing.

## Run

    hooksd --config /etc/hooksd/jobs.json --check     # validate, print the plan
    hooksd --config /etc/hooksd/jobs.json --once      # one pass, then exit
    hooksd --config /etc/hooksd/jobs.json             # poll forever
    hooksd --config /etc/hooksd/jobs.json serve       # also accept webhook hints
    hooksd --config /etc/hooksd/jobs.json serve 0.0.0.0:8931 --foreground

`--foreground` also echoes events to stderr. Without it they go only to the
JSONL file, which is what you want under systemd.

## Files

Everything lives under `state_dir`:

| path | contents |
| --- | --- |
| `state/<job>.json` | last processed commit and the attempt count, one file per job |
| `YYYY-MM-DD.jsonl` | one JSON record per event |
| `logs/<job>-<time>-<sha>.log` | the output of one run |
| `running/<job>.json` | present only while a run is in flight, used to reap a crashed daemon |
| `hooksd.lock` | keeps two daemons off the same state directory |

An event record looks like this:

    {"ts":1797210307,"job":"site","event":"success","attempt":0,"max_attempts":3,
     "sha":"5ef16654...","log":"/srv/hooksd/state/logs/site-1797210307-5ef16654.log",
     "duration_ms":7085}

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
that break are process groups, timeouts, and paths. Set `HOOKSD_TEST_DIR` to move
the scratch space off a small tmpfs.
