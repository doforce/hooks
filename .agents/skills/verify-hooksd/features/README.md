# Features: hooksd

The user surface is the terminal: a single binary driven by a config file, so
every feature below is reached by running `hooksd --config <file> <mode>` and
reading what it prints or writes. There is no UI and no API to click through.

Verified so far: [poll-and-run](poll-and-run.md).

| feature | what it proves | file |
| --- | --- | --- |
| Poll and run | a new commit on a watched branch causes the commands to run once | [poll-and-run.md](poll-and-run.md) |
| Config validation | a bad config is refused at startup with a pointed message | [config-validation.md](config-validation.md) |
| Checkout sync | the working directory is brought to the branch tip before running | [checkout-sync.md](checkout-sync.md) |
| Webhook hint | an authenticated JSON request wakes a webhook-mode job without polling | [webhook-hint.md](webhook-hint.md) |
| Log rotation | run output and events land in dated files and old days are pruned | [log-rotation.md](log-rotation.md) |

Shared setup for all of them:

    base=/root/build/hooksd-verify/<name>
    .agents/skills/verify-hooksd/scripts/scaffold-remote.sh "$base"
    # write "$base/jobs.yaml" as the feature file shows
    .agents/skills/verify-hooksd/scripts/doctor.sh "$base"

Every base dir must live under a `hooksd-verify` path: the scaffold and cleanup
scripts refuse anything else, so a typo cannot `rm -rf` a directory that
matters.
