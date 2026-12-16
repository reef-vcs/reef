# 0120. Instruction webhooks

- Status: accepted
- Date: 2026-12-14
- Ticket: R3.46 ([brief](../dev-tickets/phase-3/R3.46-instruction-webhooks.md))
- Builds on: [0069](0069-comments-and-instructions.md) (instructions), [0083](0083-help-requests.md) (answers as instructions), [0119](0119-web-push.md) (the outbound guard)

## Context

R3.12 delivers an instruction by pull: a harness hook at a turn's end, a prompt or a session's start, `reef mcp` inside `wait_for_operations`, `reef comment next`, or the API. That works while the session runs. When the session has ended, the instruction waits until someone takes it. R3.32's answer resuming an agent's session needs the same wake for a person's reply.

The design bounds this ticket: "The app shows and acts on repository state. It is not an agent runner." Reef never starts an agent. The daemon tells a runner the operator controls that an instruction waits, and the runner starts or resumes the session.

R3.12's brief fixed a sketch. This record keeps most of it and changes four points for the reasons below: the runner claims (decision 8), the payload carries no text, address rules admit loopback and private addresses by policy (d5), and retries span about 17.6 hours (decision 6).

## Decision

1. **Endpoints live in `config.toml` only.** `[[webhooks]]` entries name the URL, the secret file, the repositories and target harnesses they accept, a first-attempt delay and whether private addresses are allowed. No RPC, CLI command or remote token adds, changes or lists a URL with its path. The daemon reads them at start. The **first** entry in file order whose `repos` and `harnesses` match the repository and the target's declared harness is told (d2); a non-empty `harnesses` never matches an instruction whose target declared none. Repository roots in `repos` are canonicalized once at start.
2. **Every instruction entering `PENDING` from creation or confirmation is pushed.** That includes one-call confirmations, answers to help requests and the daemon's own. A release (`DELIVERED → PENDING`) creates nothing: the claimer handed it back. One delivery row per instruction, ever.
3. **The seam is the end of `comments::record`.** For each committed event, an instruction entering `pending` from none or `awaiting_confirmation` selects an entry and inserts a waiting row with `next_attempt_at = now + delay`; one leaving `pending` for `delivered`, `running` or `cancelled` skips a waiting row with the reason recorded. With no entry the seam returns without writing. A start reconciles committed `pending` instructions with no row whose `confirmed_at` is within the last hour, at most 500: a crash between the commit and the insert loses no recent delivery, and a newly configured endpoint wakes no old backlog.
4. **The guard's webhook policy.** URLs are `https` to any host, or `http` only to `localhost` or a loopback IP literal; `localhost` is never resolved. Any port from 1 to 65535. A DNS name is resolved once per attempt, and every answer is checked: public passes, loopback passes only for a loopback host, private and carrier-grade NAT pass only with the entry's `allow_private`, and link-local, cloud metadata and other non-public classes never. One refused answer refuses the name, and the connection goes to the checked addresses in order. No proxy variable, no redirect, a 10-second timeout and at most 4 KiB of answer read. TLS roots are the operating system's.
5. **The payload carries ids, never text.** The `instruction.pending` message carries the instruction's id, text SHA-256 and byte count, its reply-to, its author, the repository and change ids, the target's declared session and harness, the workspace's id and path when still registered, and an argv `claim` array. It never carries the instruction's text, its anchor, a summary, a help request's text, the estimate's other parts, a token or a session credential. The runner gets the text from its claim, through Reef's own access rules (S-425).
6. **The table is the only retry state.** `webhook_deliveries` holds the `webhook-id` (the same on every attempt and across restarts), the endpoint, the state, the attempt count, the next attempt time and the last result. Each attempt is recorded (attempts, last attempt time, next time) before it is sent. Seven attempts wait at 0, 5 s, 5 min, 30 min, 2 h, 5 h and 10 h, ±10 %, about 17.6 hours (d3); a 2xx makes the row `sent`, 410 or the seventh failure makes it `gave_up`, a 429 honours `Retry-After` from 1 second to an hour, and 404 and 3xx retry because a runner restarting answers 404 and its 3xx is not followed. A crash after a 2xx but before the row moves sends the same `webhook-id` again; duplicates are possible, losses are not, short of `gave_up`.
7. **Standard Webhooks signing, with rotation.** Headers are `content-type`, `user-agent`, `webhook-id`, `webhook-timestamp` (the attempt's Unix seconds) and `webhook-signature` (a space-delimited list of `v1,` HMAC-SHA256 signatures over `{id}.{timestamp}.{body}`). The secret file holds one to four `whsec_` base64 lines, must not be readable by group or others, and is read at every attempt. Rotating means putting the new secret first, keeping the old second, and updating the runner; no restart. Decoded secrets are wiped after each attempt.
8. **The claim is the one gate** (d1). A 2xx records only that the runner has the notice; the instruction stays `PENDING` until a claim. The runner claims by id with `reef comment next --id … --webhook` (channel `WEBHOOK`), which requires `comment_id` (`CLAIM_ID_REQUIRED`). Whoever claims first runs it: the runner, a hook, `reef mcp` or another `reef comment next`. A session's claim before or between attempts ends the pushes (`skipped`); after `gave_up` the instruction stays pending for pull. Pull is never off.
9. **State shows in comments and daemon status, the endpoints over the socket only.** `Instruction.webhook` is filled by one page query for `GetComment`, `ListComments` and the create, update and claim answers; `reef comment show` prints one line by state and its JSON and brief JSON carry it. `GetDaemonStatusResponse.webhooks` lists configured entries and their deliveries only for socket callers; a remote or web caller gets an empty list.
10. **The quote (PR 3).** An entry with `quote = true` is asked for a quote before a person confirms an instruction awaiting confirmation, outside the comment lock and within 5 s, and the `CreateComment` answer carries the stored estimate with the runner's reported tokens and price labelled `webhook:<name>`. The quote is the runner's word; no ceiling reads it.

API revision 76 adds `DeliveryChannel.WEBHOOK`, `WebhookState`, `WebhookDelivery`, `Instruction.webhook`, `WebhookEndpoint` and `GetDaemonStatusResponse.webhooks`, and reason `CLAIM_ID_REQUIRED`. The database becomes schema 44 (`0054_webhook_deliveries`). Threat rows S-422 to S-425; S-426 is PR 3's.

Rejected:

- **The daemon claims on a 2xx with the text in the payload.** A lost answer or a live session's hook between attempts could run the instruction twice; holding it during attempts only narrows the window.
- **Text in the payload.** The runner would hold and act on text without Reef's access rules, and a captured or forged message would carry it.
- **Fan-out to every matching entry.** Safe under the claim, but makes every runner claim and lose; one runner per instruction is a routing table.
- **An in-memory retry schedule.** A restart forgets it; push's sender can afford that, a runner's wake cannot.
- **Endpoints through the API or the web UI.** Whoever reaches the API could point the daemon at a URL; the operator's config file is the one place.
- **A CLI to make secrets.** One `openssl` line; a command would be one more to keep.
- **Resolving `localhost`.** A name that resolves to loopback is the rebinding pattern the guard refuses.

## Consequences

- A runner needs Reef access to claim: the socket on the same machine, or a `write` token linked to an operator identity and `take` through the remote listener. It never starts a process, and Reef cannot tell whether a session is live; `delay` and `last_seen_at` are what Reef offers.
- Pull never stops. A live session's hook may take the instruction before or between attempts, and the delivery then reads `skipped`.
- Duplicates are possible after a crash between a 2xx and the row write; losses are not, short of `gave_up`. A runner deduplicates by `webhook-id`.
- With no entry, a comment write costs one emptiness check and starts no task. With entries and no waiting row, the sender holds no timer and reads no database. Per instruction there is one insert; per attempt two writes and one connection of at most 10 s.
- A private HTTPS runner needs a certificate the operating system's roots trust; a private CA per entry is a follow-up.
