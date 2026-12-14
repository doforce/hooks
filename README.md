# hooksd

Watch remote git branches and run commands when one moves. One static binary, no
third-party crates, and no runtime dependency beyond git and /bin/sh.

## What it does

Each job names a repository, a branch, a directory, and one or more commands. Each
job also chooses one mode: `poll` jobs are checked on a timer, while `webhook` jobs
are never polled and run only when an authenticated webhook names them. The daemon
asks git for the branch's current commit, compares it with the last commit it
fully processed, and runs the commands in that directory when the two differ.
A command that succeeds marks the commit as done. A command that fails is retried,
and after max_attempts the job gives up until the branch moves again.

## How it decides

One poll is one `git ls-remote` against the remote, and the sha it returns is
compared with the sha recorded in `state/`. Poll jobs pay that cost on their
interval; webhook jobs pay it only when a valid webhook arrives. Nothing else
decides anything, which is why even a valid webhook cannot cause a deploy on its
own.

    git ls-remote --heads <url> refs/heads/<branch>

Measured on this machine: 5 ms against a local bare repository and about 1.2 s
against GitHub, where TLS dominates and the payload is irrelevant. That is the
reason polling is the design rather than batching: N branches cost N
handshakes, and no amount of request merging changes that.

git answers for a branch that is not there with exit code 0 and no output, so
the program distinguishes three outcomes, not two: a sha, gone, or unreadable.

| outcome | what happens |
| --- | --- |
| a sha | compare with `acked`, run only when it differs |
| gone | log `branch_gone`, keep `acked`, so a delete and re-create is a change |
| unreadable | log `probe_error`, retry sooner, never count against `max_attempts` |

Commands run through `/bin/sh` in the job's directory, each in its own process
group, so a timeout or a shutdown takes background children with it.

## Install as a systemd service

On a machine with systemd, `run.sh` does the whole thing: builds the release
binary, installs it and a generated unit, enables it so it comes back after a
reboot, and starts it.

    sudo ./run.sh                 # deploy or redeploy, then restart
    sudo ./run.sh start           # start it
    sudo ./run.sh stop            # stop it
    sudo ./run.sh restart         # stop then start
    sudo ./run.sh status          # whether it runs, plus the last journal lines
    sudo ./run.sh logs            # follow journalctl
    sudo ./run.sh -r              # uninstall: stop, disable, remove unit and binary

Re-running `run.sh` rebuilds from src/, so what the service runs is always
the current source. Options:

| flag | meaning |
| --- | --- |
| `-c, --config <path>` | install this config instead of keeping the current one |
| `--addr <addr>` | webhook address, default `127.0.0.1:8931` |
| `-n, --no-start` | deploy and enable without starting now |
| `--user <name>` | run the service as this user instead of root |

The order matters and is the point: the build runs first, then the config is
checked with the binary that is about to run it, and only then is the service
touched. A build failure or a config this build cannot parse leaves the running
daemon exactly as it was, so a bad deploy cannot take the service down.

A config passed with `--config` is checked before it is moved into place,
for the same reason. An already installed `/etc/hooksd/jobs.yaml` is never
overwritten without `-c`, so redeploying does not revert your edits.

The first run, with no config installed, seeds `/etc/hooksd/jobs.yaml` from
the example and stops there without starting, because the example points at
paths that do not exist yet. Edit it and run `sudo ./run.sh start`. Give
it an absolute `state_dir` if you are not sure: without one it lands under
the config file's directory.

Uninstalling keeps the config, the environment file, the state directory and the
logs. Deleting a file you hand-edited is not a guess a script should make.

Webhook jobs read their secret from `HOOKS_SECRET`. The generated unit and the
unit in `examples/` read that value from `/etc/hooksd/hooksd.env` when the file
exists. Create it before deploying a config with a webhook job, and keep it
readable only by root:

    printf 'HOOKS_SECRET=%s\n' 'replace-with-a-long-random-secret' \
      | sudo install -m 0600 /dev/stdin /etc/hooksd/hooksd.env

`run.sh` loads the same file before it runs `--check`, so the check sees the
environment the service will see. For a manual run, export `HOOKS_SECRET` in
the shell that starts `hooksd`.

### By hand

    cargo build --release
    install -m 0755 target/release/hooksd /usr/local/bin/
    cp examples/hooksd.service /etc/systemd/system/
    systemctl enable --now hooksd

The unit in `examples/` matches the one `run.sh` generates. It passes
`--foreground`, which echoes one CSV line per event to stderr so events show
up in `journalctl -u hooksd`. It also deliberately omits `ProtectSystem=strict`,
because that would make everything outside a fixed list read-only and the unit
cannot know which directories your config names.

## Watching the repository hooksd lives in

Nothing stops a job from pointing at the checkout it is running from, and it
works: `run` with `dir` set to that checkout is a perfectly ordinary job, and
the commands can rebuild the very binary the daemon is running from. A deploy
like that only takes effect on the next restart, because a running process keeps
executing the inode it opened.

The one combination to avoid is `sync: "checkout"` with `clean: true` on a
directory that contains the state or log directory. `clean` runs
`git clean -qxdf`, which deletes every file git does not track, and the runner
puts its script in `state_dir/running/` before executing it. The script is
deleted, the run fails with ENOENT, the event log keeps writing to an unlinked
file, and the next cycle tries the same thing again.

That is now refused at startup rather than discovered later:

    self: clean deletes every untracked file under /srv/site, and state_dir is
    inside it; move state_dir outside that directory or drop clean

Symlinks are resolved before comparing, so a link cannot hide the overlap.
Placing `state_dir` as a sibling of the job directory is enough to avoid it.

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
        mode: poll
        poll: 30
        timeout: 600
        retry: 60
        max_attempts: 3
        run:
          - npm ci
          - npm run build
          - systemctl reload nginx

      - id: docs
        url: https://github.com/me/docs.git
        branch: release
        dir: /srv/docs
        sync: checkout
        mode: webhook
        run: "make publish"

`run` takes a string or a list. Commands run in order through /bin/sh, with the
job's directory as the working directory, and the first non-zero exit stops the
rest of the run.

| key | default | meaning |
| --- | --- | --- |
| `state_dir` | `.hooksd` | where job state, run records and the instance lock live |
| `log_dir` | `<state_dir>/logs` | where run output and events live |
| `keep_run_logs` | `30` | days of run output to keep, 0 disables pruning |
| `keep_event_logs` | `90` | days of event log to keep, 0 disables pruning |
| `webhook_trusted_proxies` | loopback only | peers whose `X-Forwarded-For` or `X-Real-IP` is believed for the webhook log line; addresses or CIDR ranges |
| `jobs` | required | list of jobs |

The webhook secret is not a config key. Set `HOOKS_SECRET` in the environment.
A config with any `mode: webhook` job refuses to start when `HOOKS_SECRET` is
missing or blank. A `webhook_secret` key in the file is rejected as an unknown
key.

Per job:

| key | default | meaning |
| --- | --- | --- |
| `id` | required | unique name, letters digits `.` `_` `-`, used in file and log names |
| `url` | required | anything git accepts, ssh or https |
| `branch` | required | bare branch name, `refs/heads/` is added for you |
| `dir` | required | working directory for the commands, must already exist |
| `run` | required | string or list of shell commands |
| `sync` | `"run"` | `"run"` leaves the directory alone, `"checkout"` checks out `branch` in it and fast-forwards it |
| `clean` | `false` | with `sync: "checkout"`, run `git clean -qxdf` first. Deletes files |
| `mode` | `"poll"` | `"poll"` checks on a timer, `"webhook"` waits for an authenticated webhook |
| `poll` | `60` | poll mode only: seconds between checks, minimum 5 |
| `timeout` | `1800` | seconds a run may take before its process group is killed |
| `retry` | `30` | poll mode only: seconds to wait after a failed run |
| `max_attempts` | `5` | failed attempts per commit before giving up |
| `keep_run_logs` | from config | override the run-log retention for this job |
| `keep_event_logs` | from config | override the event retention for this job |

`poll` and `retry` may not be set on a webhook job, because it has no timer
to use them.

Unknown keys are an error, so a typo cannot silently do nothing.

The YAML reader covers what a config needs: nested maps, lists, flow collections
like `[a, b]`, quoted and plain scalars, comments, and `|` or `>` block
scalars. Anchors, aliases, tags, and tabs for indentation are not YAML here:
tabs are rejected, and the others are read as ordinary text rather than expanded.

## Run

    hooksd --config /etc/hooksd/jobs.yaml --check     # validate, print the plan
    hooksd --config /etc/hooksd/jobs.yaml --once      # one pass over poll jobs, then exit
    hooksd --config /etc/hooksd/jobs.yaml             # poll poll-mode jobs forever
    hooksd --config /etc/hooksd/jobs.yaml serve       # run all jobs, accept webhooks
    hooksd --config /etc/hooksd/jobs.yaml serve 0.0.0.0:8931 --foreground

A config with a webhook-mode job needs `serve`; plain `watch` refuses it because
no listener would ever trigger that job. `--once` skips webhook jobs.

`--foreground` also echoes events to stderr, one CSV line each. Without it they
go only to the JSONL file.

A console event answers "what ran, and where", so it names the job directory
instead of the commits, and it is CSV rather than JSON because it is read by a
person:

    2026-12-14 20:17:57,"tinyllm","/srv/tinyllm","checkout","0","3"
    2026-12-14 20:18:54,"tinyllm","/srv/tinyllm","success","0","3","56.84","/var/log/hooksd/tinyllm/2026-12-14/121757-ed591aae.log"

The columns are time (local, matching the journal prefix in front of it), job,
directory, event, attempts so far, maximum attempts, then whichever of
`duration_s`, exit `code`, run `log` and `detail` this event carries. Every
cell is quoted, because a directory or git's complaint can contain a comma.

Directory is `jobs[].dir`, the resolved absolute path, so the line answers which
checkout the run touched without a second lookup. The commit ids are left out
here and kept in the event file, where they are the only way to join a record to
a revision. File names and retention stay UTC, because those are keys that get
compared and sorted.

## Log rotation

Nothing needs logrotate. Output is already split by day, and files past their
retention are deleted at startup and again each time the calendar date changes.

| path | contents |
| --- | --- |
| `logs/<job>/<date>/<time>-<sha>.log` | the output of one run |
| `logs/events/<date>.jsonl` | one JSON record per event, all jobs |
| `<state_dir>/state/<job>.json` | last processed commit and the attempt count |
| `<state_dir>/running/<job>.json` | present only while a run is in flight |
| `<state_dir>/hooksd.lock` | keeps two daemons off the same state directory |

Retention keeps today plus the N-1 days before it. `keep_event_logs` applies to
the shared day file. A job with a shorter `keep_event_logs` has only its own lines
removed from older files, so one noisy job cannot force another's history out.

An event record looks like this:

    {"ts":1797210307,"job":"site","event":"success","attempt":0,"max_attempts":3,
     "dir":"/srv/site","sha":"5ef16654...","prev":"4c1a2b93...","head":"5ef16654...",
     "log":"/srv/hooksd/logs/site/2023-11-14/221320-5ef16654.log","duration_s":7.09}

`ts` is unix seconds and `duration_s` is seconds here, because this file is read
by a program. The console line carries the same facts as a local timestamp and a
two-decimal duration, because that one is read by a person. Both durations are
rounded to two decimals at the point they are measured, so the two never disagree.

`event` is one of `success`, `failure`, `timeout`, `gave_up`, `unchanged`, `checkout`, `checkout_failed`, `probe_error`, `branch_gone`, `run_failed`.

`sha` is the remote tip the cycle compared against. `head` is present on a
`success` and is the commit the job directory had checked out when the commands
started. With `sync: "checkout"` the two are equal. With `sync: "run"` the
directory is never moved, so `head` is whatever the operator left there and can
lag `sha` by many commits. Recording both is what makes that difference visible.

The field is left out when the directory is not a repository or has no commit
yet, rather than filled with a placeholder. It is read before the run starts,
because a command may move the checkout itself.

## Webhooks

Webhook-mode jobs are not polled and get no polling thread. With `serve`, a request
to `http://host:port/hook/<id>` wakes that job to check its remote. Poll-mode jobs
reject webhooks.

The shared secret comes from the `HOOKS_SECRET` environment variable. The
endpoint accepts `GET` and `POST`; any other method answers `405 Method Not
Allowed`. Neither method requires a content type. Every webhook request must
present one of these credentials:

- The `k` query parameter, for example `/hook/docs?k=<secret>`. Percent-encoded
  values are decoded, and `+` stays literal. This is the easiest form for a GET.
- `X-Webhook-Secret: <secret>` for direct requests.
- `Authorization: Bearer <secret>` for direct requests.
- GitHub's `X-Hub-Signature-256: sha256=<hex>` header on a `POST`, an HMAC-SHA256
  of the raw request body using `HOOKS_SECRET`. GitHub sends this when you set
  the webhook secret in the repository settings.

Any one matching credential authenticates the request.

A missing or wrong credential answers `401 Unauthorized`; an unknown id or a
poll-mode job answers `404 Not Found`; a known webhook job answers
`202 Accepted`. A malformed or incomplete request answers `400 Bad Request`,
headers over 16 KiB answer `431 Request Header Fields Too Large`, and a
GitHub-signed body declaring more than 25 MiB answers `413 Payload Too Large`.
Those are every answer the endpoint gives; the `Status` type in the source is
the same list, so a status cannot be documented without existing.

Every webhook request attempt logs one line to stderr for its final response, so
an operator can tell whether a webhook reached the daemon:

    hooksd: webhook request from 127.0.0.1:51234: GET /hook/docs -> 202 Accepted

When the request arrives through Caddy, nginx or another local reverse proxy,
the line names the client address from the forwarding header and shows the TCP
peer in parentheses, so a wrong proxy setting is visible:

    hooksd: webhook request from 203.0.113.5 (peer 127.0.0.1:51234): GET /hook/docs -> 202 Accepted

The client address comes from the rightmost `X-Forwarded-For` entry that is not
itself a trusted proxy, falling back to `X-Real-IP`, and only when the TCP peer
is in `webhook_trusted_proxies`. Any other peer is logged as itself, because a
direct caller can set those headers too, and the headers never affect
authentication or which job runs. The line names the method, path and status.
The query string is never logged, so a `?k=` secret does not reach the journal,
and control characters in the request line are replaced.

To trigger from GitHub, add a webhook with the payload URL
`https://your-host/hook/<job-id>` and the secret set to the same value as
`HOOKS_SECRET`. GitHub's chosen content type does not matter; a push to the
watched branch makes GitHub deliver an event, the webhook wakes the job and the
commit comparison decides whether commands run.

To trigger by hand:

    curl "http://127.0.0.1:8931/hook/docs?k=$HOOKS_SECRET"

    curl -X POST http://127.0.0.1:8931/hook/docs \
      -H "X-Webhook-Secret: $HOOKS_SECRET" \
      -d '{}'

The body is read only to verify a GitHub HMAC signature, and ignored otherwise.
The commit comparison stays the only thing that decides whether commands run, so
even an authenticated request can do no more than make the daemon ask git once.
A webhook that arrives while the branch is still at the recorded commit logs
`unchanged` and runs nothing.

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
- A poll job that has given up still polls, so a new commit starts it again. A
  webhook job that has given up runs again when the next webhook names a new tip.
- An idle daemon sleeps on its sockets and condition variables rather than on a
  timer, so it costs no measurable CPU and `SIGTERM` lands in milliseconds.
- With `sync: "checkout"`, a directory already at the remote tip with no failed
  attempts behind it logs `unchanged` and skips the commands. This keeps a
  self-restarting deploy from running again after it stopped the daemon before
  the success could be recorded.
- Two jobs may not share a directory.
- With `sync: "checkout"`, the directory ends up on the configured `branch` at
  the remote tip, not on a detached commit, so a commit made there belongs to a
  branch. A local branch holding commits the remote lacks stops the update
  instead of being reset, because resetting is how such a commit gets lost.
- With `sync: "checkout"`, a non-empty directory that is not a git repository
  is refused rather than overwritten.

## Formatting and pre-commit

    git config core.hooksPath .githooks

That one-time setting turns on `.githooks/pre-commit`, which formats staged
`.rs` files with `rustfmt` and re-stages them, then runs the same clippy
invocation `check.sh` does and refuses the commit on any warning. A file that
also has unstaged edits is left alone rather than half-committed, and the hook
says which. `HOOKSD_SKIP_HOOKS=1` skips it for one commit.

The formatting opinion lives in `rustfmt.toml`, so `cargo fmt --check` in
`check.sh` and the hook agree. `use_small_heuristics = "Max"` is the one
choice beyond the defaults: a struct literal or call that fits on a line stays
on a line, which keeps formatting-only diffs small.

## Tests

    cargo test

The suite builds real git repositories and runs real processes, because the parts
that break are process groups, timeouts, paths, and dates. Set `HOOKSD_TEST_DIR`
to move the scratch space off a small tmpfs.

What a test cannot see is what an idle daemon costs. For that, run a binary and
measure it:

    .agents/skills/verify-hooksd/scripts/idle-cost.sh <pid> 20
