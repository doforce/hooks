# AGENTS.md

Notes for anyone changing this repository. The user-facing manual is
README.md; the behaviour is asserted by `cargo test`, the `check/*.sh`
checkers, and `./check.sh` which runs everything CI runs.

What the program does and every rule a checker can state live in code, tests
and checkers. This file holds only the decisions a test cannot make for you,
with the failure mode that makes each one load-bearing.

## Invariants that are judgment, not assertions

**The webhook is an authenticated hint, and its body is meaningless.** The
commit comparison is the only thing that authorises work. Authenticating the
hint must never make it authoritative, or a second decision slips in front of
the only one that should exist. Tests cover the current credentials and statuses;
they cannot cover the next feature that tries to read the body for a job id.

**git is a subprocess, not a reimplementation.** Asking git for a branch tip
inherits the machine's ssh agent, credentials and proxy settings. Speaking the
protocol would reimplement authentication, which is the part that would then be
subtly and silently wrong.

**No third-party crates.** Everything uses the standard library and shells out
to git and the shell. The point is being auditable and deployable without a
dependency review. `check/doc-drift.sh` fails on a dependency; the reason is
here.

**An update never strands a commit.** A local branch holding commits the remote
lacks stops the update rather than resetting or merging: resetting orphans the
commits, and merging would need a definition of a conflicted deploy plus a merge
commit the next update cannot reproduce. Refusing loses nothing.

**Cleanup must not reach the program's own files.** `clean` deletes every
untracked file, ignored ones included, while the program keeps state, logs, and
the script it runs inside directories it also knows how to delete. A config
that overlaps is refused at startup rather than discovered as a job that wedges
after one cycle.

**A service definition must not be narrower than the configuration.** Anything
that makes the filesystem read-only outside a fixed list breaks checkouts and
builds in directories the definition cannot know about, and the failure reads as
a bad command rather than a bad sandbox.

**Configuration is human-edited; everything the program writes is machine-read.**
Configuration is YAML, state/events/run records are JSON, events are JSONL so
they can be appended and grepped. Both go through one value model so there is
one vocabulary rather than two.

**Requirements on the machine:** git and `/bin/sh` at run time; installing as a
service also needs cargo and systemd. Adding a requirement is a decision worth
arguing.

## Conventions

- Tests are named as sentences and assert behaviour, not implementation.
- A comment explains why a decision was made, not what the line does.
- Commits are `type(scope): subject`, with the reasoning in the body.
- Bump the package version in the same change as any code change. The startup
  log prints the version, so the journal names the build that is running;
  `check/version-bump.sh` enforces the bump.
- Keep an enumeration in the code, not in prose. A status, an event name and a
  config key are each one value in one place that the manual and
  `check/doc-drift.sh` read.
- Prefer a checker to a paragraph. If a mistake happens a second time, the fix
  is a checker or a test, not a louder paragraph.

Run everything with `./check.sh`.
