# Webhook hint

## Sub-features

- Serves an HTTP listener while watching, default `127.0.0.1:8931`.
- `POST /hook/<job-id>` makes that job probe immediately instead of waiting.
- Answers 202 for a known job, 404 for an unknown one.
- Ignores the body and checks no signature: the hint never authorises anything.

## How to get to it (user POV)

"I do not want to wait for the poll interval after I push."

## Driving it with the CLI

Start the daemon in the background with the script, which waits for the
"watching" line rather than just a pid:

    base=/root/build/hooksd-verify/webhook-hint
    .agents/skills/verify-hooksd/scripts/scaffold-remote.sh "$base" main
    # jobs.yaml with serve address and poll: 600, so a poll cannot be the cause
    pid=$(.agents/skills/verify-hooksd/scripts/start-daemon.sh "$base" 127.0.0.1:8931)

    .agents/skills/verify-hooksd/scripts/push-change.sh "$base" v2 >/dev/null
    curl -s -o /dev/null -w '%{http_code}
' -X POST http://127.0.0.1:8931/hook/site
    # 202
    curl -s -o /dev/null -w '%{http_code}
' -X POST http://127.0.0.1:8931/hook/nope
    # 404
    sleep 2 && tail -1 "$base/site/state.txt"     # v2

    .agents/skills/verify-hooksd/scripts/stop-daemon.sh "$pid"

Use `poll: 600` in the config while proving this. If the poll interval is
short, an effect a few seconds later proves nothing about the webhook.

## Gotchas

- The listener binds an address, so two drives at once collide. Give each base
  dir its own port, or drive this feature alone.
- A forged request is supposed to do nothing but trigger a probe. Do not add
  body parsing or signature checks to make a proof pass; the design is that the
  commit comparison is the only thing that authorises work.
- The daemon exits if the address is already taken, which `doctor.sh` reports as
  a failure rather than as a mysterious no-op.
