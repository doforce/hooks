# Checkout sync

## Sub-features

- Brings the job directory to the branch tip before running the commands.
- Leaves the directory alone when the tip has not moved.
- Checks out the configured branch and fast-forwards it, so the directory is not left on a fixed commit.
- Refuses to move a branch holding commits the remote lacks.
- With `clean: true`, deletes untracked files first.
- Refuses to take over a non-empty directory that is not a git repository.

## How to get to it (user POV)

"I want my server's working copy to be the commit I just pushed, then the build
command to run in it."

## Driving it with the CLI

    base=/root/build/hooksd-verify/checkout-sync
    .agents/skills/verify-hooksd/scripts/scaffold-remote.sh "$base" main
    # jobs.yaml with sync: checkout, dir: $base/site, poll: 5

    hooksd --config "$base/jobs.yaml" --once
    cat "$base/site/state.txt"                # v1
    git -C "$base/site" rev-parse HEAD        # equals the pushed sha
    git -C "$base/site" symbolic-ref --short HEAD   # main, not detached

Then push and run again:

    new=$(.agents/skills/verify-hooksd/scripts/push-change.sh "$base" v2)
    hooksd --config "$base/jobs.yaml" --once
    git -C "$base/site" rev-parse HEAD        # equals $new
    tail -1 "$base/site/state.txt"            # v2

## Gotchas

- `site` must be empty or already a git repository on the first run. The
  scaffold creates it empty; if a previous drive left files there, `--check`
  will refuse it, which is the intended guard rather than a bug.
- `clean: true` deletes ignored files too. It also means the state and log
  directories cannot live inside the job directory, and `--check` says so.
- The directory ends up on the configured branch, not on a detached HEAD. This
  was the other way round once, and the reason it changed is worth keeping: a
  directory left at a fixed commit collects the operator's commits on no branch
  at all, where the next update makes them unreachable.
- A branch with a commit the remote does not have makes the update fail with
  "the remote does not have". That is the design, not a broken drive: check out
  the branch in the job directory and either push that commit or drop it.
- When a run copies a file out of the working directory (`cp state.txt snapshot.txt`),
  read the copy, not the source. A proof that reads `state.txt` is reading the
  checkout, which the checkout itself rewrote, and it proves nothing about the
  run. This is exactly the mistake a convenient assertion invites.
