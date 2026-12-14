# Poll and run

## Sub-features

- Notices a changed branch tip and runs the configured commands in the job's
  directory.
- Runs nothing when the tip has not moved.
- Runs nothing twice for the same commit after a successful run.
- Captures the output of the run into a dated log file.

## How to get to it (user POV)

Write a job whose `run` writes a marker file, run `hooksd --config <file> --once`
after changing the branch, and look at the marker and at the event log. The
full user story is "I pushed, my server did the thing, and it did it once."

## Driving it with the CLI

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
        run:
          - echo "deployed" 
          - printf '%s
' "$(git rev-parse HEAD)" > deployed.txt
    YAML

    hooksd --config "$base/jobs.yaml" --check      # proves the config is accepted
    hooksd --config "$base/jobs.yaml" --once       # first run, tip is new
    hooksd --config "$base/jobs.yaml" --once       # second run, must be Unchanged

The first `--once` prints `site: Ran(Success ...)`, the second prints
`site: Unchanged at <sha>`. A third run after

    .agents/skills/verify-hooksd/scripts/push-change.sh "$base" second

prints `Ran` again, for the new sha.

## Gotchas

- The first cycle of a brand new state dir always runs, because there is no
  recorded commit yet. "It ran" alone proves nothing; the second run printing
  `Unchanged` is what proves the record works.
- `--once` with several jobs polls them in sequence, so a slow remote makes it
  slow. Use a local bare repo to keep a proof fast.
- The run's working directory is the job's `dir`, so `deployed.txt` appears
  there, not in the directory the command was typed in. Asserting on the wrong
  path is the easiest way to write a proof that always fails.
