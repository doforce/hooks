# Webhook hint

## Sub-features

- Serves an HTTP listener with `serve`, default `127.0.0.1:8931`.
- A webhook-mode job has no polling thread and is not probed at startup.
- `GET /hook/<job-id>` and `POST /hook/<job-id>` wake that webhook job;
  poll-mode jobs reject webhooks and other methods answer 405.
- Neither `GET` nor `POST` requires a content type. Every request presents the
  secret from `HOOKS_SECRET` as the `k` query parameter (for example
  `?k=<secret>`, percent-decoded with `+` kept literal), `X-Webhook-Secret`,
  `Authorization: Bearer`, or for a `POST` GitHub's `X-Hub-Signature-256`
  HMAC over the raw body.
- Answers 202 for a known webhook job, 401 for a missing/wrong credential, 405
  for an unsupported method, and 404 for an unknown id or a poll-mode job.
- Logs one console line per request with client, method, path without its query
  string, and status, so a webhook delivery can be seen without leaking `?k=`.
  Through a local reverse proxy the line reads `from <client> (peer <ip:port>)`,
  where the client comes from `X-Forwarded-For` then `X-Real-IP` because the
  peer is loopback; a peer outside `webhook_trusted_proxies` is logged as itself.
- Reads the body only to verify the GitHub signature. The payload never authorises
  work, only the commit comparison does.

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
    jobs:
      - id: site
        url: $base/origin.git
        branch: main
        dir: $base/site
        mode: webhook
        run: "printf '%s\n' \"$(git rev-parse HEAD)\" > state.txt"
    YAML
    export HOOKS_SECRET=verify-secret
    pid=$(.agents/skills/verify-hooksd/scripts/start-daemon.sh "$base" 127.0.0.1:8931)

    .agents/skills/verify-hooksd/scripts/push-change.sh "$base" v2 >/dev/null
    curl -s -o /dev/null -w '%{http_code}\n' "http://127.0.0.1:8931/hook/site?k=$HOOKS_SECRET"
    # 202 (GET with no content type)
    curl -s -o /dev/null -w '%{http_code}\n' -X POST http://127.0.0.1:8931/hook/site \
      -H 'X-Webhook-Secret: verify-secret' -d '{}'
    # 202
    grep 'webhook request' "$base/evidence/daemon.stderr"
    curl -s -o /dev/null -w '%{http_code}\n' -X POST http://127.0.0.1:8931/hook/nope \
      -H 'X-Webhook-Secret: verify-secret' -d '{}'
    # 404
    body='{}'
    signature=$(printf '%s' "$body" | openssl dgst -sha256 -hmac "$HOOKS_SECRET" -hex | sed 's/^.*= //')
    curl -s -o /dev/null -w '%{http_code}\n' -X POST http://127.0.0.1:8931/hook/site \
      -H "X-Hub-Signature-256: sha256=$signature" -d "$body"
    # 202
    sleep 2 && tail -1 "$base/site/state.txt"     # v2

    .agents/skills/verify-hooksd/scripts/stop-daemon.sh "$pid"

Use no poll setting on the webhook job. Because it has no polling thread, an
effect a few seconds later proves the webhook did it.

## Gotchas

- The listener binds an address, so two drives at once collide. Give each base
  dir its own port, or drive this feature alone.
- A forged request is supposed to do nothing, and an authenticated one can only
  make the daemon probe. Do not parse the payload to choose a branch or commit;
  the commit comparison is the only thing that authorises work. The body is read
  only to verify the GitHub HMAC signature.
- The daemon exits if the address is already taken, which `doctor.sh` reports as
  a failure rather than as a mysterious no-op.
