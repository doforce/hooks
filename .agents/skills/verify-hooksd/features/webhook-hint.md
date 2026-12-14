# Webhook hint

## Sub-features

- Serves an HTTP listener with `serve`, default `127.0.0.1:8931`.
- A webhook-mode job has no polling thread and is not probed at startup.
- `POST /hook/<job-id>` wakes that webhook job; poll-mode jobs reject webhooks.
- Requires `Content-Type: application/json` and the configured `webhook_secret`
  in `X-Webhook-Secret` (or `Authorization: Bearer`).
- Answers 202 for a known webhook job, 401 for a missing/wrong secret, 415 for a
  non-JSON content type, and 404 for an unknown id or a poll-mode job.
- Ignores the body: the hint never authorises work, only the commit comparison does.

## How to get to it (user POV)

"I do not want to wait for the poll interval after I push."

## Driving it with the CLI

Start the daemon in the background with the script, which waits for the
"watching" line rather than just a pid:

    base=/root/build/hooksd-verify/webhook-hint
    .agents/skills/verify-hooksd/scripts/scaffold-remote.sh "$base" main
    cat >"$base/jobs.yaml" <<YAML
    state_dir: $base/state
    log_dir: $base/logs
    webhook_secret: verify-secret
    jobs:
      - id: site
        url: $base/origin.git
        branch: main
        dir: $base/site
        mode: webhook
        run: "printf '%s\n' \"$(git rev-parse HEAD)\" > state.txt"
    YAML
    pid=$(.agents/skills/verify-hooksd/scripts/start-daemon.sh "$base" 127.0.0.1:8931)

    .agents/skills/verify-hooksd/scripts/push-change.sh "$base" v2 >/dev/null
    curl -s -o /dev/null -w '%{http_code}\n' -X POST http://127.0.0.1:8931/hook/site \
      -H 'Content-Type: application/json' -H 'X-Webhook-Secret: verify-secret' -d '{}'
    # 202
    curl -s -o /dev/null -w '%{http_code}\n' -X POST http://127.0.0.1:8931/hook/nope \
      -H 'Content-Type: application/json' -H 'X-Webhook-Secret: verify-secret' -d '{}'
    # 404
    sleep 2 && tail -1 "$base/site/state.txt"     # v2

    .agents/skills/verify-hooksd/scripts/stop-daemon.sh "$pid"

Use no poll setting on the webhook job. Because it has no polling thread, an
effect a few seconds later proves the webhook did it.

## Gotchas

- The listener binds an address, so two drives at once collide. Give each base
  dir its own port, or drive this feature alone.
- A forged request is supposed to do nothing, and an authenticated one can only
  make the daemon probe. Do not add body parsing or signature checks to make a
  proof pass; the design is that the commit comparison is the only thing that
  authorises work.
- The daemon exits if the address is already taken, which `doctor.sh` reports as
  a failure rather than as a mysterious no-op.
