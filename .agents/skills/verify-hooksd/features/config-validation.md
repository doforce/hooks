# Config validation

## Sub-features

- Refuses an unknown key, naming the key and the accepted set.
- Refuses a duplicate job id.
- Refuses a missing required field, or an empty `run`.
- Refuses `clean` without `sync: checkout`.
- Refuses an unknown `mode`, poll settings on a webhook job, and a webhook job
  when `HOOKS_SECRET` is missing or empty. Rejects `webhook_secret` in the config
  as an unknown key.
- Refuses a `dir` that does not exist, is not absolute, or is shared with another job.
- Refuses `clean` when the state or log directory sits inside the job directory.
- Accepts a valid config and prints the plan it will run.

## How to get to it (user POV)

The user edits the config and runs `hooksd --config <file> --check` before
starting anything, and expects a message that points at the mistake rather than
at the parser.

## Driving it with the CLI

    base=/root/build/hooksd-verify/config-validation
    mkdir -p "$base"
    .agents/skills/verify-hooksd/scripts/scaffold-remote.sh "$base" main

Good config, want exit 0:

    printf 'jobs:
  - id: a
    url: %s/origin.git
    branch: main
    dir: %s/site
    run: "true"
' "$base" "$base" >"$base/ok.yaml"
    hooksd --config "$base/ok.yaml" --check; echo "exit=$?"
    # prints the plan, then "config ok: 1 job(s)", exit=0

Each bad config, want exit 2 and a pointed message:

    # unknown key
    sed 's/run: "true"/ruN: "true"/' "$base/ok.yaml" >"$base/bad1.yaml"
    hooksd --config "$base/bad1.yaml" --check; echo "exit=$?"
    # jobs[0]: unknown key "ruN", expected one of branch, clean, ...

    # clean without checkout
    sed 's|run: "true"|clean: true
    run: "true"|' "$base/ok.yaml" >"$base/bad2.yaml"
    hooksd --config "$base/bad2.yaml" --check; echo "exit=$?"

    # clean with the state dir inside the job dir
    sed 's|^jobs:|state_dir: '"$base"'/site/.hooksd
jobs:|' "$base/ok.yaml" >"$base/bad3.yaml"

## Gotchas

- `--check` reads files only: it takes no lock and writes no state. That is why
  it is safe to run while a daemon is live, and why a deploy script can use it
  as a gate.
- Exit code 2 means the config was rejected or the invocation was wrong (an
  unknown flag, a missing config file); exit code 1 means something else failed,
  such as the lock already being held. A proof that only checks "it failed"
  cannot tell those apart.
- Do not pipe the command straight into `head` and read `$?`: the pipeline
  reports `head`'s status, so a rejected config reads as exit 0. Redirect to a
  file, or keep the command alone, when the exit code is part of the proof.
- Messages are lowercase and name the job as `jobs[<index>]`, or by id once the
  id parsed. Match on the substance, not on the whole line.
