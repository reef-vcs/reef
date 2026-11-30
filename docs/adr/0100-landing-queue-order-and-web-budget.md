# 0100. The landing queue's order from the daemon, and the web budget for the rest of Phase 3

- Status: accepted
- Date: 2026-11-29
- Ticket: R3.34 ([brief](../dev-tickets/phase-3/R3.34-landing-pipeline-view.md))
- Builds on: [0064](0064-landing-service-local.md) (the queue and its listing), [0067](0067-batching-and-bisect.md) (one batch in flight), [0096](0096-landing-queue-priority.md) (the order and its aging), [0047](0047-web-ui-transport-and-local-listener.md) (the embedded web UI)

## Context

A person can see a landing's result in the activity feed and the inbox's digest, and `reef landing list` shows the records newest first. Neither shows what is in flight: which changes wait, in what order they land, which batch is testing, what its checks are doing, or which change a bisect is narrowing on. R3.21 left a queue order on `ListLandings` for R3.34, because the order lives in one private function, `priority::order`, that the worker uses.

The web UI's script was 503,440 bytes at `f533553c`, against a 512,000-byte limit: 8,560 bytes of headroom. A pipeline view of 16 to 22 KB of source is about 7 to 10 KB in the bundle, so it does not fit. Two views of the rest of Phase 3 need the room, and the user chose one raise for the phase over one raise per view or compressing first (2026-11-29).

## Decision

1. **The web bundle budget is 600 KiB of JavaScript and 700 KiB in all for the rest of Phase 3** (user, 2026-11-29). `crates/reef-web/tests/assets.rs` holds both limits, and Vite's `chunkSizeWarningLimit` follows the JavaScript one. The measured script at the raise was 503,440 bytes, its stylesheet 32,071, and the 29 embedded proto descriptors 132,020 of the script: this view adds a few descriptor bytes and about 7 to 10 KB of code. The raise is once, by whichever of R3.34 and R3.37 lands first; the other finds it on `main`. Serving compressed assets (gzip or brotli by `Accept-Encoding`, which would make the script 157,679 bytes gzipped) is a separate, later ticket and does not gate the raise.

2. **The queue's order comes from the daemon.** `ListLandingsRequest.queue_order` lists only QUEUED landings, in the order `priority::order` gives at the read: highest `effective(base, created_at, now)` first, then oldest, then id. `Landing.effective_priority` carries that number on a queued landing, with `priority` still the base as last judged. `destinations` and `changes` still filter; `outcomes` must be empty or exactly QUEUED, and `finished_after` unset, else `INVALID_ARGUMENT` with reason `INVALID_QUEUE_ORDER`. The first page fixes `now`, and its token's cursor carries it, so every page orders at one instant and pages neither overlap nor skip as the queue ages. One function, `priority::effective_of`, computes that number for the worker's key, the message and the cursor, so they cannot drift, and `priority::queue_key` orders by it. `reef landing list --queue` prints the same order with a `PRIORITY` column. No new RPC, stream or migration. API revision 54.

## Consequences

- The browser keeps the daemon's order and never sorts the queue, so a change to priority in R3.20 reaches the page and the CLI without an app change.
- A landing queued or finished between two pages appears or goes missing on the later page; the fixed instant keeps the rest's order stable. The field's comment says so.
- The pipeline page composes `ListLandings`, `ListBatches` and `ListChanges` and reads again on TRANSITION, LAND, BATCH and UNDO operations and on a job's claim or end, with a 10 s poll while something is queued or in flight. It adds no stream: the browser's three live streams per tab stay three, which a phone's 16-token budget counts (`docs/phone.md`).
- A queued landing's `effective_priority` is a function of the read's time, not stored state, so two readers a minute apart see different numbers. That is the number the worker orders by at each pass.

## Alternatives

- **The browser mirrors `priority::order`.** It would drift from the daemon silently the first time the rule changes, and the page would show an order nothing lands in.
- **A pipeline RPC composing the queue, the batches and their descriptions.** It couples the page's layout to the API and needs a new READ method on every listener; three existing reads answer the same question.
- **Raise the budget per view, or compress first.** Per-view raises keep the limit tied to a layout nobody remembers; compression is a serving change that deserves its own ticket and tests. The user chose one phase-long raise.
