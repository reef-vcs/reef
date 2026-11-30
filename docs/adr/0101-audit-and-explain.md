# 0101. Audit and explain

- Status: accepted
- Date: 2026-11-29
- Ticket: R3.37

## Context

The design asks for two human jobs in one line: "For a line or symbol: task, agent, instruction, evidence, landing. Two history views." Every fact is recorded, in five stores that no read joins: jj's annotator names the commit that wrote a line (and no Reef crate used it); R3.04's provenance records say which agent, model, task and instruction hash; R3.12's instruction comments hold the one instruction text Reef ever sees, by SHA-256; R3.13's landings and pins say what landed and what evidence it used; R2.16's history index says which changes touched a symbol.

An agent asking "why is line 5 here" needed six reads (provenance, history, comments, landing, evidence, and `jj file annotate` outside Reef), about 3.3 KB, one of them a command Reef does not serve. The two history views are a separate body of work: the raw operation log with a scrubber exists (R2.21), and a landed-history page and web revert need a web write allowlist (R3.43).

## Decision

**Annotate at read time with jj's annotator, never store it.** `reef-lib`'s `jj::annotate` runs `FileAnnotator` over every ancestor of the revision and compacts consecutive lines with one origin into spans. The answer is always for the revision asked, nothing needs GC or backfill, and the cost is bounded by a 1 MiB file cap (S-321).

**One explanation builder** joins, about a `(change, commit)` pair: the commit's subject and author; whether it landed; R3.04's newest 200 records re-verified; the instruction hashes those verified records declared with the newest instruction comment whose text matches, by the new partial index; the newest landing that landed the change, preferring the landed commit asked about; and the first 20 evidence objects that landing pinned.

**Two READ RPCs in `HistoryService`**, `ExplainLines` and `ExplainChanges`, not a new service: "who touched this" already lives there, and a new service would mean another registration and another SDK module for the same question. Neither reads the history index, so both work with `[history] enabled = false`.

**`QueryChangesRequest.models`** filters by a model a provenance record declared, resolved to change ids in `reef.sqlite3` before the history query because the index holds no models. One indexed query on the new `provenance_by_model` index and a `json_each` list of at most 10,000 ids.

**Reuse `ConflictSideProvenance`.** It is exactly "who produced this commit", its builder exists, and renaming it breaks `buf`'s `FILE` rules. Its comment now says it is shared.

**Caps:** 1 MiB per file, 1,000 spans, 50 changes explained per lines answer, 100 changes per `ExplainChanges` request, 10,000 changes a model filter may match. `ExplainLines` refuses a range outside the file with `INVALID_LINES` and a file over the cap with `FILE_TOO_LARGE`.

**The CLI's default revision** is `@` in a workspace and `trunk()` outside one, so the command works from the root checkout where `reef file read`'s `@` fails. `reef explain` answers in one brief-JSON call, 1,258 bytes for a line in the hand check (the six reads it replaces were about 3.3 KB).

**One MCP tool**, `explain`, for both modes: an agent cannot run `jj file annotate` at the root. `tools/list` rises from 25,900 to 27,200 bytes (the user's decision 3).

**An Audit page** at `/repos/<id>/audit`, read at the head and re-read when a new operation arrives, never at an operation. A selected change's files link to it, and R3.38's file browser links each file through `auditHref`.

**The two history views move to R3.47.** The operation log with its scrubber exists; the landed-history page and a web revert are new work under R3.43's presence.

**ADR 0080's guide numbers are amended**: the guide grows to 1,960 bytes and its long part to 1,940 for the one `reef explain` line.

**The web budget rises once, for the rest of Phase 3**, to 600 KiB of JavaScript and 700 KiB of assets (the user's decision 4), in `crates/reef-web/tests/assets.rs`. R3.34 carries the same raise; whichever lands first keeps it, and the other cites this decision.

## Consequences

- A `reef explain` line costs one annotation of the whole file and one explanation per change named. The spike measured 0.18 s for a file changed once in 20,000 commits and 1.69 s for a 3,000-line file every one of 3,000 commits changed. A long-history file still costs seconds, with no line-range shortcut inside jj-lib.
- The explanation says what a client declared. An instruction comment found by hash is a match of declared hashes, never verified (S-320). A commit written outside Reef has no record, and the answer says so.
- Annotation cannot see moves, restores, renames or a git host's squash merge; the answer names the commit jj attributes (S-322), and `docs/explain.md` lists the cases. Following `Reef-Change` trailers is a follow-up.
- The Audit page adds no writes and no listener rule: both RPCs are READ.
- Schema grows by one migration (`0036_explain_indexes`, indexes only), API revision by one, and the threat model by S-319 to S-322.

## Alternatives

- **Store annotations**: needs GC, backfill, and a cache key for every revision, and every answer would risk trailing the code.
- **A new `ExplainService`**: another registration, another allowlist review, another SDK module.
- **A new provenance message instead of `ConflictSideProvenance`**: a breaking rename under `buf`, for the same fields.
- **Match instruction comments on the change**: a client declares an instruction hash into every workspace of its session, which may be another change.
- **Copy the model into the history index**: the follower would read provenance and backfill it for a filter.
- **Two MCP tools**: twice the bytes against a budget already at its bound.
- **Fit the Audit page inside 512,000 bytes**: measured behavior, not code size, decided the page; the user chose to raise the budget once for Phase 3.
- **Everything in R3.37, including the two history views**: L, and the revert is a web write that needs R3.43's allowlist and presence (decision 1).
