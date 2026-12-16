# Instruction webhooks

A runner you control can be told that a confirmed instruction waits for its
session, so it can claim the instruction and resume or restart the session.
Reef never starts an agent itself.

Endpoints are named in `config.toml` (`[[webhooks]]`). When an instruction
enters `pending` from creation or confirmation, the daemon selects the first
matching entry, records a delivery and posts a signed message to its URL.
The runner claims the instruction by id with `reef comment next --id …
--webhook`; the claim is the one gate, so nothing runs twice and pull never
stops.

## Configuration

Webhook endpoints live in `config.toml` only. No RPC, CLI command or remote
token adds, changes or lists a URL with its path. The daemon reads them at
start, so a change needs a restart (`reef daemon stop`, then `reef daemon
start`).

```toml
[[webhooks]]
name = "runner"                                  # required; [a-z0-9][a-z0-9-]{0,31}, unique
url = "http://127.0.0.1:8787/reef"               # required; https, or http to a loopback host
secret_file = "/Users/alice/.config/reef/runner.secret"   # required; absolute; 0600; whsec_ lines
repos = []                                       # repository ids (16 hex) or registered roots; empty: every repository
harnesses = []                                   # the target's declared harness, e.g. "claude-code"; empty: any, and none
quote = false                                    # ask this runner for a quote before confirmation
delay = "0s"                                     # wait before the first attempt: 0s to 1h
allow_private = false                            # admit private and carrier-grade NAT addresses (never link-local or metadata)
```

| Key | Meaning |
| --- | --- |
| `name` | The endpoint's name, 1 to 32 characters of `a-z`, `0-9` and `-`, starting with a letter or digit; unique among entries |
| `url` | Where the daemon posts. `https` to any host, or `http` only to `localhost` or a loopback IP literal. Any port from 1 to 65535. No user, password or fragment. `localhost` is used directly, never resolved |
| `secret_file` | An absolute path to the signing secret file, readable only by its owner (`0600` or `0400`). It holds one to four non-blank lines, each `whsec_` followed by standard base64 of 24 to 64 bytes; the first line is the current secret and further lines are kept for rotation. The daemon does not read it at config load |
| `repos` | Repository ids (16 hex characters) or registered roots this entry matches; empty matches every repository |
| `harnesses` | The target's declared harness names, each at most 64 bytes; empty matches any harness, and instructions whose target declared none |
| `quote` | Whether to ask this runner for a quote before confirmation |
| `delay` | How long to wait before the first attempt, from `0s` to `1h` |
| `allow_private` | Admit private and carrier-grade NAT addresses. Link-local and the cloud metadata addresses are never admitted |

There are at most eight entries. An invalid entry stops the daemon's start with
the key named, as `webhooks[0].url`. `reef config show` prints every entry with
every key and its defaults filled in; the URL is printed whole, and the secret
is never in the config file.

The first entry in file order whose `repos` and `harnesses` match wins. A
non-empty `harnesses` never matches an instruction whose target declared no
harness. Write a catch-all entry last. One delivery exists per instruction,
ever: a release back to `pending` does not notify again.

## Delivery and retries

The delivery row in `reef.sqlite3` is the only delivery state, recorded
before each attempt is sent. A 2xx records the row `sent`; the instruction
itself stays `pending` until a claim. A session's claim before or between
attempts marks a waiting row `skipped`. If the instruction leaves `pending`
without a 2xx (taken or cancelled), a waiting row is skipped too.

Attempts are at the entry's `delay` (0 by default), then after failures at
about 5 seconds, 5 minutes, 30 minutes, 2 hours, 5 hours and 10 hours, ±10 %:
seven attempts over about 17.6 hours. After the seventh failure, a 410
answer, or an endpoint removed from `config.toml`, the row is `gave_up`; the
instruction remains pending for pull. The `webhook-id` is the same on every
attempt and across daemon restarts, and the row's recorded next attempt
survives a restart.

Statuses:

| Answer | Result |
| --- | --- |
| 2xx | `sent` |
| 410 | `gave_up` after this attempt |
| 429 | retry, at least `Retry-After` (1 second to 1 hour) later |
| 404 and any other status, 3xx included | retry; redirects are never followed |
| Timeout (10 s) or no answer | retry |

Each endpoint's rows are posted in order, one group per endpoint at a time.
An attempt logs one line with the endpoint name, `scheme://host[:port]`, the
attempt number and its status or error, never the path, the query, the body
or a header's value.

## Payload reference

Every message is a JSON object of at most 16 KiB:

```json
{
  "type": "instruction.pending",
  "timestamp": "2026-12-14T09:30:12.345Z",
  "data": {
    "endpoint": "runner",
    "instruction": {
      "id": "cmt_8f3a0c2d91e4b675",
      "text_sha256": "5e8f…",
      "text_bytes": 27,
      "reply_to": null,
      "author": { "actor": "human", "identity": "alice" }
    },
    "repo": { "id": "a3dda866c7e8f343", "root": "/Users/alice/src/app" },
    "change": { "id": "7f0c…(32 hex)", "round": 2 },
    "target": {
      "source": "proposal",
      "client_session": "4f1c2b7e-…",
      "harness": "claude-code",
      "model": "…",
      "agent": "claude-code",
      "workspace": { "id": "…", "path": "/Users/alice/.reef/…/…" },
      "last_seen_at": "2026-12-14T09:01:44.000Z"
    },
    "claim": ["reef", "comment", "next", "--repo", "/Users/alice/src/app",
              "--id", "cmt_8f3a0c2d91e4b675", "--webhook", "--client-session", "4f1c2b7e-…"]
  }
}
```

- `timestamp` is when the instruction became pending (`confirmed_at`); it is
  the same on every attempt, while the `webhook-timestamp` header is the
  attempt's.
- `instruction.reply_to` is the help request an answer replies to, else
  `null`. `author.actor` is `human`, `agent` or `daemon`; `author.identity`
  is the recorded identity name.
- `target` fields are `null` when empty. `target.workspace` is `null` when
  the target named none, and its `path` is `null` when the workspace is no
  longer registered. `target.source` is `proposal`, `provenance`, `none` or
  `help_request`.
- `claim` is an argv array, never a shell string: pass it to `exec`, never to
  a shell, because `client_session` is a harness's own string. With an empty
  target client session it ends `--id <id> --webhook --take --change <change
  id>`.

**Never in the payload**: the instruction's text, the anchor, a summary, a
help request's text, what it tried or its question, the estimate's other
parts, a remote token, a web session, the daemon's socket path, or a secret.
The runner gets the text from its claim, through Reef's own access rules.

## Quotes

An entry with `quote = true` is asked for a quote before a person confirms
an instruction. Reef asks only for an instruction written awaiting
confirmation, immediately after the write and outside the comment lock, and
waits at most 5 seconds. A one-call confirmation within ceilings, an answer,
the daemon's own instructions and an entry with `quote = false` are never
asked.

The request is one signed `instruction.quote` message with the same headers
and signature as above, a fresh `webhook-id` that is not stored or retried,
and the `instruction.pending` payload without `claim` and with the creation
time as `timestamp`. Its `webhook-id` is a new one on each quote request.

A runner answers 2xx with a JSON object of at most 4 KiB:

```json
{"input_tokens": 52000, "output_tokens": 4000, "amount": "0.31", "currency": "USD"}
```

- `input_tokens` and `output_tokens` are integers from 0 to 1,000,000,000.
- `amount` is decimal text matching `^[0-9]{1,9}(\.[0-9]{1,6})?$`.
- `currency` is three upper-case ASCII letters and is required with `amount`.
- At least one token count or `amount` is present. Unknown fields are
  ignored. Anything else is no quote.

A quote fills the estimate's `reported` cost (`input_tokens`,
`output_tokens`, `amount`, `currency`, `source` `webhook:<name>`) and drops
"model tokens and price are not visible to Reef" from `unknown`. It is
stored only while the instruction still awaits confirmation, so a confirm
during the 5 seconds keeps the estimate it was confirmed with; the
`CreateComment` answer carries the re-read estimate. A failure adds
`the runner <name> gave no quote: <why>` to `unknown`, where `<why>` is
`no answer within 5 s`, `status <n>`, `the URL was refused (<check>)` or
`the answer is not a quote`. The quote is the runner's word: Reef checks its
type and range, and no confirmation ceiling reads it.

## Headers and verification

Every attempt carries:

| Header | Value |
| --- | --- |
| `content-type` | `application/json` |
| `user-agent` | `reef/<version>` |
| `webhook-id` | The row's `webhook-id`, `msg_` and 32 lower-case hex digits |
| `webhook-timestamp` | The attempt's Unix time in whole seconds |
| `webhook-signature` | One `v1,` entry per secret in the file, joined by spaces |

Each signature is `v1,` followed by the base64 standard encoding of
HMAC-SHA256 over the UTF-8 bytes of `{webhook-id}.{webhook-timestamp}.{body}`
(Standard Webhooks). The key is the base64-decoded bytes after `whsec_`.
Verify against every secret you hold using a constant-time compare, over the
raw body, and refuse a `webhook-timestamp` more than 5 minutes from the clock.

## Rotation

The secret file is read at every attempt, so a rotation needs no daemon
restart. Put the new secret on the first line and keep the old on the second:
every message is then signed by both, as two space-separated `v1,` entries.
Update the runner to the new secret, then remove the old line.

Make a secret with:

```sh
printf 'whsec_%s\n' "$(openssl rand -base64 32)" > runner.secret && chmod 600 runner.secret
```

The secret lives only in its file, outside the state directory. Backups copy
the database and repositories' state, never a file the config names. It is
never in `config.toml`, a row, a log line, an error, an RPC or the payload.
A file group or others can read is refused at the attempt with the mode
named; a dropped trailing newline or an unreadable file is an attempt that
failed, scheduled again.

## The runner contract

1. Verify `webhook-signature` against every secret it holds, with a
   constant-time compare over the raw body. Refuse a `webhook-timestamp` more
   than 5 minutes from its clock.
2. Deduplicate by `webhook-id`: one id is one notice, whatever the attempt.
3. Answer 2xx within 10 seconds, before doing any work. Do the work after.
4. Run `data.claim` (exec, never a shell), with `-o json`. An empty `comment`
   means a session took it first: stop.
5. Resume the harness session `data.target.client_session` of
   `data.target.harness` (for Claude Code, `claude --resume <id>`) in
   `data.target.workspace.path`, else `data.repo.root`, with the claim's
   `frame` as the prompt. Where resuming is impossible, start a new session
   there with the frame: that is the restart. The session finishes as any
   does: `reef propose` marks it `done`; `reef comment fail <id> -m WHY`
   fails it.
6. If it claimed and cannot start anything, `reef comment release <id>` hands
   it back for a pull.
7. If it cannot tell whether a session is live, set `delay` (for example
   `"2m"`) so a live session's turn-end or prompt hook takes the instruction
   first, or read `target.last_seen_at`.

## Remote runner

A runner on another machine claims through the remote listener with a
`write` token linked to an operator identity (`reef remote token create
--identity NAME`) and the `--take --change` form of the claim argv:

```sh
reef --remote <profile> comment next --repo <root> --id <comment> --webhook \
    --take --change <change id> -o json
```

The claim records `taken: true`. A read token cannot claim. The daemon status
of a remote caller lists no webhook endpoints.

## Example runner

This standard-library Python runner verifies a message, answers 200 at once,
deduplicates by `webhook-id`, then runs the claim argv and prints the frame it
receives. A real runner resumes or restarts the harness session with that
frame, as the contract above says.

```python
#!/usr/bin/env python3
"""Minimal Reef webhook runner: verify, answer 200, claim, print the frame."""
import base64, hashlib, hmac, json, subprocess, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

port, secret_path = int(sys.argv[1]), sys.argv[2]
with open(secret_path, encoding="utf-8") as file:
    secrets = [base64.b64decode(line.strip()[6:]) for line in file if line.strip()]
seen, lock = set(), threading.Lock()

def verified(body, headers):
    ids, stamp = headers.get("webhook-id", ""), headers.get("webhook-timestamp", "")
    if not ids or not stamp or abs(time.time() - int(stamp)) > 300:
        return False
    signed = f"{ids}.{stamp}.{body.decode()}".encode()
    given = set(headers.get("webhook-signature", "").split())
    return any(
        hmac.compare_digest(
            "v1," + base64.b64encode(hmac.new(secret, signed, hashlib.sha256).digest()).decode(),
            entry,
        )
        for secret in secrets for entry in given
    )

def work(payload):
    claim = payload["data"]["claim"]
    argv = [claim[0], "-o", "json", *claim[1:]]
    out = subprocess.run(argv, capture_output=True, text=True, check=False)
    if out.returncode != 0:
        print(out.stderr, file=sys.stderr)
        return
    result = json.loads(out.stdout)
    if result.get("comment") is None:
        print(f"took nothing for {payload['data']['instruction']['id']}")
        return
    print(result["frame"])
    target = payload["data"]["target"]
    print(f"# resume {target['harness']} session {target['client_session']} in "
          f"{(target.get('workspace') or {}).get('path') or payload['data']['repo']['root']}")

class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("content-length", "0")))
        if not verified(body, self.headers):
            self.send_error(401)
            return
        payload = json.loads(body)
        if payload.get("type") == "instruction.quote":
            quote = json.dumps({"input_tokens": 52000, "output_tokens": 4000,
                                "amount": "0.31", "currency": "USD"}).encode()
            self.send_response(200)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(quote)))
            self.end_headers()
            self.wfile.write(quote)
            return
        self.send_response(200)
        self.send_header("content-length", "0")
        self.end_headers()
        ids = self.headers["webhook-id"]
        with lock:
            if ids in seen:
                return
            seen.add(ids)
        threading.Thread(target=work, args=(payload,), daemon=True).start()
    def log_message(self, *args):
        pass

ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
```

Run it with `python3 runner.py 8787 ~/.config/reef/runner.secret`, matching
the entry's `url = "http://127.0.0.1:8787/reef"` (the runner answers any
path).

## Where delivery state shows

- `reef comment show <id>` prints one line under the instruction's state:
  - `webhook: waiting for runner (first attempt at 10:02:11)` before any
    attempt;
  - `webhook: waiting for runner (attempt 3 answered 503; next at 10:35:05)`
    between attempts;
  - `webhook: sent to runner at 10:02:11`;
  - `webhook: gave up on runner after 7 attempts (no answer: connection
    refused); a session takes it with reef comment next`;
  - `webhook: skipped (taken (channel hook))`.
- Its JSON `instruction.webhook` has `endpoint`, `state` (`waiting`, `sent`,
  `gave_up` or `skipped`), `webhook_id`, `attempts`, `last_status`,
  `last_error`, `created_at`, `next_attempt_at` and `sent_at`, with nulls for
  empty. Brief JSON has `webhook`, the state alone, omitted when none.
- `reef daemon status` prints, per endpoint, `webhook: runner
  http://127.0.0.1:8787: 0 waiting, last 200 at 10:02:11`, and its JSON has
  `webhooks`. Only a socket caller sees them; a remote or web caller gets an
  empty list.

## Troubleshooting

- **`the URL was refused (private)`**: the host resolved to a private,
  carrier-grade NAT or loopback address the entry does not allow. Set
  `allow_private = true` for private and carrier-grade NAT addresses. A DNS
  name that resolves to loopback is always refused: use `localhost` or a
  loopback IP literal with `http`.
- **`the URL was refused (address)`**: the host resolved to link-local,
  cloud metadata or another class that is never admitted, or to nothing.
- **`the secret file … is readable by others (mode 0644)`**: `chmod 600` the
  file. The daemon reads it again at the next attempt; no restart is needed.
- **A 404 or a 3xx keeps retrying**: a runner that restarts answers 404, and
  a redirect is a failure that is never followed. Point the entry at the
  runner's final URL.
- **A 410 gave up after one attempt**: the runner said it is gone; configure
  it again or let pull deliver the instruction.
- **Nothing arrives**: check `reef daemon status` over the socket, check the
  entry's `repos` and `harnesses` match the instruction's repository and
  target harness, and remember `delay` postpones the first attempt. A config
  change needs `reef daemon stop` and `reef daemon start`.
- **The runner claimed nothing**: it prints `reef: instruction <id> was taken
  already, or is not pending; nothing to run` and exits 0 when a live session
  or another runner claimed first. Check `reef comment show <id>` for who
  took it and with which channel.
- **A session forked after an early resume**: Reef cannot tell whether a
  session is live; set `delay` or have the runner read `target.last_seen_at`.
