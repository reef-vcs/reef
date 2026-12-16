# 0119. Web Push from the raise ledger

- Status: accepted
- Date: 2026-12-13
- Ticket: R3.40, pull request 3 ([brief](../dev-tickets/phase-3/R3.40-phone-web-app.md))
- Builds on: [0093](0093-the-desktop-shell-and-raised-items.md) (the raise ledger), [0095](0095-paired-devices.md) (a paired device and its page), [0091](0091-watching-the-inbox.md) (one board for every viewer), [0049](0049-remote-listener.md) (the remote listener)
- Extended by [0120](0120-instruction-webhooks.md): the webhook policy of the guard.

## Context

The inbox numbers needs-you-now episodes (R3.39, ADR 0093), and the desktop app turns those numbers into banners by keeping the number it has shown. A paired phone could read the inbox but was told nothing: iOS closes a Home Screen app's connection, and a web page that is not open receives no stream.

Web Push is the browser's answer: the phone subscribes with its push service, and any HTTPS client may post an encrypted message to the endpoint. That makes the daemon an HTTP client of a URL a token holder chose, which is the SSRF surface R3.46 also needs a guard for.

## Decision

1. **The sender reads the board, not the streams.** One task per daemon runs while a subscription exists and holds `InboxWatch::watch`, so the board runs while a phone is subscribed. It waits a second after a change, reads the newest board, and sends in raise order. The board is consistent across repositories: a published board holds every raise up to its largest one that still waits, so one global number per subscription is enough.
2. **The database row is the only per-subscription state.** `push_subscriptions` holds the endpoint, the phone's `p256dh` and `auth`, the fingerprint of the VAPID key it was made for, and the cursor (`raise_epoch`, `raised_through`). The cursor moves only after an accepted message. There is no outbox: a failed send leaves the number, and the next pass works the news out again from the board. A crash between a send and the cursor write sends once more with the same `Topic`; duplicates are possible, losses are not.
3. **The plan is pure.** `plan(ready, epoch, cursor, through, items)` gives `Quiet`, `Items` or `Summary`: one to three news items are one message each, more are one summary that opens `/`. The first ready board after a subscription, and a board from another raise epoch (a restored database), are quiet and move the cursor past everything.
4. **One VAPID key, one body.** An ECDSA P-256 key in `<state>/remote/push.pem` (`0600`, not in backups) signs the ES256 JWT: `sub` is the project's URL, `aud` the endpoint's origin, `exp` 12 hours ahead, reused for 6. The body is RFC 8291 `aes128gcm`, padded to 1,024 bytes, with `TTL: 43200`, `Urgency: high`, and a `Topic` of 32 base64url characters of an HMAC keyed from the subscription's `auth`. After a restore the daemon has another key: the sender skips rows with another fingerprint, and the app re-subscribes at its next open.
5. **`outbound` is one guard.** A URL is `https`, port 443, a DNS name, at most 1,024 bytes, at `fcm.googleapis.com`, `updates.push.services.mozilla.com`, or a label under `push.apple.com` or `notify.windows.com`. Its name is resolved once, and every answer must be public unicast: loopback, private, carrier-grade NAT, link-local, unique-local, multicast, documentation, benchmarking, mapped and NAT64 forms are refused, as is a mixed answer. The connection goes to the checked address; no proxy variable is read; a redirect is an answer, not a follow. R3.46 widens the host table and may allow loopback and private addresses by its own policy. A `testing` hook replaces the resolver and roots, so tests never reach the network.
6. **A status is one table.** 2xx is done; 404 and 410 delete the subscription; 429 waits its `Retry-After`, at most an hour; every other status, redirects included, fails. A 5xx, a timeout or no route backs off from 30 seconds to an hour; a 400, a 403 or a 3xx is tried hourly; a failing row is deleted after 7 days. Nothing of an answer but its status is kept, and nothing of it reaches the phone's page as more than the daemon's words.
7. **Sixty messages an hour, then one summary.** A subscription gets at most 60 messages in an hour; after that one summary covers every raise, and nothing more until the hour turns.
8. **A subscription is a device's, and only a device's.** `GetPushStatus` is a READ open to any token but answers `available = false` to a caller that is not a device, so no VAPID key reaches a socket or web call. `SubscribePush` and `UnsubscribePush` are WRITE: `Rule::DeviceOnly` refuses every web session, `DeviceRule::Token` admits a device, and the handler refuses every other caller with `DEVICE_REQUIRED`. `SubscribePush` takes a `p256dh` only if the curve does: one ephemeral agreement, so 65 bytes starting `0x04` that are no P-256 point are `INVALID_PUSH_KEYS` and never a row. `[remote] push = false`, or no `[remote] origin`, answers `PUSH_OFF`, deletes the rows at start and never starts the sender.
9. **A revoke, an expiry and a pair replace the row.** The tokens' `end` tells a hook: the row goes and the sender wakes. When no row remains the task exits, dropping its board watcher. The database's foreign key deletes a row with a token row, and a start sweeps revoked and expired tokens' rows.
10. **The page registers one worker.** `/sw.js` is a second, fixed-name build entry. It caches nothing, answers a failed navigation with its own page, shows a push whose browser does not, and opens a message's same-origin page else `/`. The CSP splits: the local listener sends `worker-src 'none'`, the remote listener `'self'`. The app registers it only on https, paired and standalone, with `updateViaCache: "none"`.

API revision 75 adds `PushService`: `GetPushStatus` (READ), `SubscribePush` and `UnsubscribePush` (WRITE), and the delivery and subscription messages. The database becomes schema 43 (`0053_push`). Threat rows S-416 to S-421.

Rejected:

- **A subscription on the token row.** Fewer files, but the cursor must survive a restart or every restart re-announces every open need, and `remote_tokens` is read on every gate call.
- **An outbox table.** It keeps what was answered meanwhile and needs its own pruning; the board plus one number is enough.
- **A web-push crate.** About 47 lines over ring and base64, and one less dependency in every shipped binary.
- **`hyper` as a dependency.** `reef-client` already held the exchange; moving it to `reef_client::http` shares it with keyless signing.
- **Caching the app shell in the worker.** A second place an old page, or an attacker's, lives.
- **A `write` token on the phone.** It edits files and runs jobs, and still receives no push.

## Consequences

- The daemon opens its first outbound connection of its own, to four push services, only after a person turns notifications on, on a paired phone.
- A message carries the daemon's headline and the repository's name, so iOS may show agent-written words in a headline if a headline carries them (S-262, S-419). Previews are the phone's setting.
- With one subscription and no change, the sender reads no board, writes no row and holds no timer; a pending retry is the only timer.
- The service worker's fixed name means a `sw.js` is cached by the browser's worker update rules, not by the asset cache; a new build reaches it at the next update check.
- The app bundle and the worker stay inside the existing budgets; `assets.rs` prints both.
