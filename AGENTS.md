# AGENTS.md

Notes for anyone changing this repository, agent or human. The user-facing
manual is README.md; this file holds what you need before editing, and the
reasons behind decisions that look arbitrary from the code.

## Shape of the program

One binary, std only. `[dependencies]` in Cargo.toml is empty on purpose and staying
empty is a constraint, not a coincidence.

| module | what lives there |
| --- | --- |
| `value.rs` | the neutral value tree both syntax layers produce |
| `json.rs`, `yaml.rs` | syntax only: text in, `Value` out, errors carry line numbers |
| `config.rs` | the only place that knows the config's shape; produces typed `Config` |
| `probe.rs` | asks git for a branch tip via `ls-remote` |
| `exec.rs` | runs commands in a process group, enforces timeouts, reaps strays |
| `state.rs`, `events.rs`, `rotation.rs` | what has been done, what happened, what to forget |
| `checkout.rs` | fast-forwards a working directory to a sha |
| `daemon.rs` | one cycle per job: probe, decide, run, record |
| `main.rs` | wiring, loops, signals, startup validation |
| `testutil.rs` | scratch directories for tests |

Data flows one way: text to `Value` to typed structs. Config parsing happens
once, at the boundary, so nothing below `config.rs` reads a `Value` in order to
make a decision. `Value` itself is the shared wire model: `state.rs` and
`events.rs` build one when writing JSON, which is intended, since that is how
both syntax layers and all the machine-written files stay on one vocabulary.
Only `json.rs` and `yaml.rs` parse text.

## Commands

    cargo test                                    # 132 tests, real git and real processes
    HOOKSD_TEST_DIR=/root/build/scratch cargo test  # when /tmp is a small tmpfs
    cargo clippy                                  # kept at zero warnings
    ./run.sh                                      # build, install, enable, start the service

`examples/jobs.yaml` is loaded by a test, so it has to stay valid: keep it
loadable, and keep its first job's `dir` at `/srv/site`, which the path test
asserts.

## Decisions that look arbitrary from the code

**git by subprocess, not a protocol implementation.** `probe.rs` shells out to
`git ls-remote` because that inherits the machine's ssh agent, credentials and
proxy settings for free. Writing the protocol would mean reimplementing auth.

**Empty output and exit 0 means the branch is gone.** git reports a missing
branch that way, so `Probe` has three cases, not two. Treating it as success
would silently stop watching a deleted branch.

**Only exit code 0 advances `acked`.** Failures and timeouts raise `attempts`;
a new tip resets the counter. Network errors advance nothing, because a flaky
remote is not the job's fault.

**One state file per job, `state/<job>.json`.** This removes concurrent writes to
a shared file structurally instead of with a lock.

**The webhook is an unauthenticated hint.** The body is ignored and no signature
is checked. Safety comes from the sha comparison deciding whether anything
runs, so a forged request can only make the daemon ask git once.

**Checkout uses a detached HEAD.** Moving `refs/heads/` would move the user's
branches around underneath them.

**Zombies count as dead.** `group_alive` parses `/proc/<pid>/stat` and skips state
`Z`. Treating them as alive made shutdown take 5 seconds instead of 0.1.

**The unit omits `ProtectSystem=strict`.** It would make everything outside a
fixed list read-only, and the unit cannot know which directories the config
names, so checkouts and builds would fail looking like bad commands.

**`clean` plus an inside `state_dir` is refused at startup.** `git clean -qxdf`
deletes the run script the runner just wrote, so the job wedges after one
cycle. `check_clean_scope` resolves symlinks and compares before anything runs.

**Dependencies on the machine:** `git`, `/bin/sh`, and for `run.sh`, cargo and
systemd.

## Traps that have bitten

Each of these was found by running the binary, not by reading it. They are the
first places to look when something behaves strangely.

1. **Relative paths break script lookup.** Commands run with the job's `dir` as
   cwd, so a relative script path resolves against the wrong directory. Paths
   are made absolute at the config boundary.
2. **A run that cannot start is not a probe error.** `Action::RunFailed` exists
   because the two send a reader looking in different places.
3. **A long poll ignores the stop flag** unless the wait is sliced. Job waits
   use `SLEEP_SLICE` for this reason; a 600 second poll otherwise hung shutdown
   for 190 seconds.
4. **`prev` must be read before it is overwritten.** It records the commit being
   replaced, not the new one.
5. **Resolve paths before comparing them.** Symlinks make a naive prefix check
   miss an overlap.

Four storage-worthy bugs also came from running: an inverted `--foreground` flag,
`prev` logging the new sha, a 600 second poll ignoring SIGTERM, and the
retention off-by-one where `keep 2` deleted three days instead of keeping two.

## Conventions

- Tests are named as sentences (`a_deleted_branch_is_reported_and_keeps_the_acknowledged_commit`)
  and assert behaviour, not implementation.
- A test that needs a filesystem goes through `testutil::scratch`.
- Comments explain why a decision was made, not what the line does.
- Commits are `type(scope): subject`, with the reasoning in the body.
- README.md is written in English for readers of the program; this file is
  English too, for consistency with the code.
