# AGENTS.md

Notes for anyone changing this repository, agent or human. The user-facing
manual is README.md. This file records behaviour the program must keep and
constraints that are easy to break by accident. It does not prescribe the code
layout: that is a free choice, the behaviour is not.

## What it must do

Watch a set of remote git branches. For each one, notice when its tip commit
changes and run the configured commands in the configured directory.

- One job per branch. A job never runs beside itself; different jobs never wait
  on each other.
- A tip that was fully processed is recorded, and seeing it again does nothing.
- A change is processed only when the recorded commit differs from the remote.
  Nothing else, a webhook included, decides that.

## Invariants

Each of these carries a failure mode, which is why it is written down.

**Only a successful run advances the recorded commit.** Failures and timeouts
raise an attempt count; a new tip resets it. After the configured number of
attempts the job stops trying until the tip moves, and says so in the event log.
Advancing on failure would record work as done that never ran.

**A missing branch is neither an error nor a change.** The remote answers for a
deleted branch with success and no output, which a careless reading takes for
success. It must be recorded as gone, keep the last processed commit, and never
advance. Reading it as success silently stops watching the branch; reading it as
failure spends the attempt budget on nothing.

**A success records the commit the directory held, not just the remote tip.**
The remote tip is what was compared; the directory's HEAD is what the commands
ran against, and with `sync: "run"` the two can differ by many commits. A
success that names only the tip reads as evidence that the deployment caught up,
when the job was only ever asked to run commands in that directory. The value is
read before the run, because a command may move the checkout itself, and it is
omitted rather than guessed when the directory has no HEAD. Adding it to the
console line would put commit ids in the column an operator reads for the
directory, which the design deliberately keeps out.

**An unreadable remote never consumes the attempt budget.** Network and auth
failures are not the job's fault and must not weigh the same as a command that
exits non-zero.

**A run that cannot start is distinct from a remote that cannot be read.** Both
are failures, but a reader sent to the wrong place wastes the diagnosis.

**Every run gets its own process group.** A timeout, a shutdown, or a plain
successful exit has to take background children with it. A child that outlives
its run leaves two of them running the same deployment next time.

**Waiting has to be interruptible.** A shutdown must be noticed while a job is
sleeping through a long poll, not after it finishes. Blocking on an event is what
keeps shutdown to milliseconds when a poll interval is minutes.

**A wait blocks on an event; it does not re-check a flag on a timer.** Every
thread that has nothing to do must be asleep in a condition variable, or in
`poll()` on the stop pipe. Slicing a sleep to look at the stop flag is how
shutdown latency was solved before, and it costs a fixed share of a core on an
idle machine, forever, per job. Measured on this machine: 60 wakeups a second and
0.45% of a core with nothing to watch, against 0 and unmeasurable once the waits
block. The proof is `.agents/skills/verify-hooksd/scripts/idle-cost.sh <pid>`
against a running binary; a test can see shutdown latency but not this.

**A zombie is dead.** A process that has already exited cannot be killed, and
treating it as alive turns a fast shutdown into a slow one.

**Paths are absolute before they are compared or executed.** Commands run in the
job's directory, so a path that resolves correctly at startup can point
somewhere else at run time. Two paths are compared for overlap only after
symlinks are resolved, or the overlap is missed.

**A job has exactly one trigger mode.** Poll jobs own a polling thread and are
never triggered by webhooks. Webhook jobs own no polling timer, are not probed at
startup, and run only when a webhook names them. Running both modes for one job
wastes probes and makes behaviour depend on which trigger arrives first.

**The webhook is an authenticated hint, and its body is meaningless.** The
endpoint accepts `GET` and `POST`; other methods answer `405`, and neither
method requires a content type. A request must present a credential from the
`HOOKS_SECRET` environment
variable: the `k` query parameter (URL percent-decoded, literal `+` kept),
`X-Webhook-Secret`, `Authorization: Bearer`, or GitHub's
`X-Hub-Signature-256` HMAC over a `POST`'s raw body. Any one matching
credential authenticates. A config with any webhook job requires a non-empty
`HOOKS_SECRET`; startup refuses it otherwise, and `webhook_secret` in jobs.yaml
is an unknown key. The body is read only to verify the GitHub signature, never
to decide what work to do. Every request attempt logs one console line naming
the client, method, path without its query string, and response status; the query
string is never logged because it may carry the secret. The client address is
taken from `X-Forwarded-For` (nearest untrusted entry) then `X-Real-IP` only when
the TCP peer is in `webhook_trusted_proxies`, which defaults to loopback, so a
direct caller cannot spoof the log line and no forwarding header ever affects
authentication or job selection. Even after
authentication, safety comes from the commit comparison being the only thing
that authorises work, so a webhook can do no more than make the program ask git
once. Keep it that way: authenticating the hint must not make it authoritative,
or a second decision would slip in front of the only one that should exist.

**Updating a working directory checks out the branch and moves it forward.** The
job owns `branch` in that directory, so the directory ends up on the branch, at
the remote tip. A detached HEAD was tried first, on the argument that a fixed
commit keeps the checked-out state disposable. It fails in the one case that
matters: the operator commits there, and those commits exist on no branch, so
the next update resets them out of reach and only the reflog still has them.

**An update never strands a commit.** A local branch holding commits the remote
lacks stops the update and says so. Moving the branch would orphan them, and
merging them would need a definition of a conflicted deploy plus a merge commit
the next poll cannot reproduce. Refusing is the one answer that loses nothing.

**Cleanup must not reach the program's own files.** Cleaning a working directory
deletes every untracked file, ignored ones included, while the program keeps
state, logs, and the script it is about to run in directories it also knows how
to delete. A configuration that puts those inside a cleaned directory is refused
before anything runs, rather than discovered as a job that wedges after one
cycle.

**Nothing in the configuration is silently ignored.** An unknown key is an
error, because a typo that quietly does nothing is worse than a startup failure.

**No third-party crates.** Everything uses the standard library and shells out
to git and the shell. That is a constraint on the solution rather than a taste:
the point of this program is being auditable and deployable without a dependency
review.

**A service definition must not be narrower than the configuration.** Anything
that makes the filesystem read-only outside a fixed list will break checkouts
and builds in directories the definition cannot know about, and the failure will
read as a bad command rather than a bad sandbox.

## Requirements on the machine

git and /bin/sh at run time. Installing as a service additionally needs cargo and
systemd. Nothing else, and adding a requirement is a decision worth arguing.

## Decisions that look arbitrary and are load-bearing

**git is a subprocess, not a reimplementation.** Asking git for a branch tip
inherits the machine's ssh agent, credentials and proxy settings. Speaking the
protocol would mean reimplementing authentication, which is the part that would
then be subtly and silently wrong.

**One state file per job.** This removes concurrent writes to a shared file
structurally, rather than relying on a lock that can be got wrong.

**Configuration is human-edited; everything the program writes is machine-read.**
Configuration is YAML. State, events and run records are JSON, with events one
object per line so they can be appended to and grepped. Both formats are
described by one shared value model, so there is one set of vocabulary rather
than two.

**The shipped example configuration must stay loadable.** It documents the
format and is checked by the suite.

## Conventions

- Tests are named as sentences and assert behaviour, not implementation.
- A test that needs a filesystem uses scratch space it owns and removes.
- A comment explains why a decision was made, not what the line does.
- Commits are type(scope): subject, with the reasoning in the body.
- Bump the version in the same change as any code change. The startup log
  prints the version, so code that moves without a bump leaves the journal
  naming a build that is not the one running.
- Keep an enumeration in the code, not in prose. A status, an event name and a
  config key are each one value in one place (a variant, a match arm, a key
  list) that the manual and the checks read, because the same list written
  twice is the list that disagreed about an HTTP status that no longer exists
  for a release.  <!-- allow-doc-drift: no code is named here on purpose -->

Every rule below is paired with the thing that fails when it is broken. A rule
with nothing enforcing it is a rule that will decay, so the checker column is
the real statement and the rule is its explanation.

| rule | what enforces it |
| --- | --- |
| A concept with one owner has one copy: days, short shas, day stamps | check/one-owner.sh |
| Retention keeps N days as today plus N-1 | check/one-owner.sh, plus the tests it guards |
| A script finds the repository root from git, not by counting /.. | check/script-root.sh |
| Code changes bump the package version in the same change | check/version-bump.sh |
| Code is rustfmt-formatted and clippy-clean before it lands | check.sh, .githooks/pre-commit |
| The manual's statuses, event names and config keys exist in the code | check/doc-drift.sh |
| The shipped example checks out every directory it deploys | src/config.rs, in the shipped-example test |
| Tests, clippy and the rules above all pass | check.sh, and CI runs check.sh verbatim |

Run everything with:

    ./check.sh

What the checkers do not cover, and why, is worth knowing before trusting them.
check/one-owner.sh bans a pattern, so a wrong day count or a short sha expressed
in a way the table does not name still passes; the tests around retention are
what catch that.
check/script-root.sh bans one shape of path arithmetic, so a script that is
wrong for a different reason still passes; the verification drive is what
catches that. check/version-bump.sh proves the version string moved, not that
it moved by enough for the change; choosing patch, minor, or major stays a
judgement about the change itself. check/doc-drift.sh compares enumerations, so
a sentence that describes behaviour without listing a value still rots; the
usage text and the prose remain judgement, which is why the enumerations are
kept in one place in the code rather than in two places in prose.

## When a rule cannot be checked

Some rules are judgement and nothing fails when they are skipped: the webhook
staying a hint, a service definition not being narrower than the configuration,
git staying a subprocess. Those live in Invariants above with their failure
modes spelled out, because the honest enforcement is that their failure mode is
expensive to discover and cheap to read.

Adding a rule that can be checked is preferred to writing a paragraph. If a
mistake happens a second time, the fix is a checker, not a louder paragraph.

