# 0096. Landing queue priority

- Status: accepted
- Date: 2026-11-28
- Ticket: R3.21 ([brief](../dev-tickets/phase-3/R3.21-landing-queue-priority.md))
- Builds on: [0061](0061-repository-policy-file.md) (a policy table), [0064](0064-landing-service-local.md) (the queue), [0067](0067-batching-and-bisect.md) (the chain and its jobs), [0081](0081-automatic-landing.md) (proposal jobs and the pass), [0059](0059-executor-protocol.md) (job priority)
- Amends: [0067](0067-batching-and-bisect.md) (the queue is priority order, not oldest first; the batch job's priority is derived), [0081](0081-automatic-landing.md) (`PROPOSAL_PRIORITY` is derived; the pass and a person's wait), [0027](0027-trust-boundaries-in-phase-1.md) (what a harness's environment declares)

## Context

Every queue in the landing path was first come, first served. A person who runs `reef land` and waits at a terminal waited behind every agent change queued before theirs, and behind every agent proposal's executor jobs. On a laptop running five agents, that is most of the wait.

The design names the case in its CI load section: "Proposals a human is waiting on are scheduled before proposals an agent is waiting on." The roadmap row adds that policy can add priority rules.

## Decision

1. **A person waits on a change for one of three reasons**, each recorded by name. `request`: a person asked to land it, declaring `human` on the socket or through the web UI, or a person's `reef land` is waiting for its evidence now. `proposal`: the change's latest transition other than a landing is to `proposed` with actor `human`. `signoff`: a passing sign-off from a bound person key on its tree, or on a change above it in its stack, of a kind the policy counts. No reason means only an agent waits. The daemon's own requests are never a `request`.
2. **The declared actor under a harness says `agent`.** The spike showed the first reasons wrong by default: an agent running in a harness that sets no `REEF_AGENT` was recorded as `human`. `reef land`, `reef propose` and `reef proposal` declare `agent` when `--actor` is not given, no agent name is set, and the environment names a coding agent (R3.44's harness table, `AI_AGENT`). MCP's `propose_change` and `land_change` always declare `agent`; MCP is the agent interface. The comment commands keep their default; changing them changes R3.12's and R3.33's routing and is a follow-up. *Amended 2026-11-30 (#458):* `reef conflict take`, `allow` and `assign`, `reef comment add` and `answer`, and `reef ask` declare the same way, and MCP's `ask_for_help` always declares `agent`, since a harness agent recorded as a person could take a conflict over or give itself the go-ahead. An unconfirmed instruction such an agent writes is an agent's, so R3.33's inbox no longer lists it as the person's. *Amended 2026-12 (#459):* `reef conflict release`, the `reef comment` instruction moves and `withdraw` declare the same way; an agent's release of a person's takeover is refused (`RELEASE_NEEDS_PERSON`).
3. **The number is additive.** A landing's base priority is `[priority] human` (100 by default, 0 to 1,000) when a person waits, plus the `add` of every matching `[[priority.rule]]`, clamped to ±1,000. A rule matches when its `paths` and `except` cover the change (or it names none) and its change-scope CEL `when` holds; every match adds, so "a person first" survives a "docs last" rule. A rule that errors adds nothing and is reported, because priority never admits or blocks anything. The effective priority adds one point per whole minute queued, at most 1,000. With no `[priority]` table and every change an agent's, the order is exactly the age order it was.
4. **Aging bounds starvation, and nothing preempts.** An agent behind a steady stream of a person's landings waits at most `human` minutes, and behind the strongest rule at most 1,000. A batch that is testing is never cancelled for a higher priority: one batch is in flight per repository, so a person's change waits at most one batch's checks, and cancelling would throw away executor work. A batch led by a person's change does not wait to fill.
5. **Priority is computed with each judgment and stored on the row.** The gate's own judgment builds the policy input already; it now also calls `Policy::priority` on the same blocking thread, and the gate and formation record the result on the landing row. The queue reads the stored columns plus the age, so ordering costs no extra judgment. A person's later `reef land` of a queued change updates the row's `waiting` with `request` and no judgment. A person's `reef land` that waits on evidence marks the change in the automatic service, so its next pass judges the change with `person_waits` and raises its open proposal jobs. The automatic status carries the same two fields.
6. **What it reaches.** The candidate order and the destination served next, the chain order inside a batch, the automatic pass's order, and the executor priority of both a batch's and a proposal's jobs: `4,000 + 2 × effective + stage`, where the stage is 1 for a batch and 0 for a proposal. At equal priority a batch's job is claimed first, one point outranks the stage, and every landing job stays above a `reef job submit` at its default 0. `BATCH_PRIORITY` and `PROPOSAL_PRIORITY` are deleted.
7. **The surface is fields.** `Landing` gains `priority`, `waiting` and `priority_rules`; `AutomaticStatus` gains `priority` and `waiting`; a `WaitingReason` enum names the reasons. `reef landing show` and `reef proposal show` print them. No new RPC, MCP tool or brief JSON change.

## Consequences

- A declared actor is not a verified one: an agent can pass `--actor human` and jump the queue (S-295). Priority admits nothing, the record names what was declared, and aging bounds what it costs everyone else.
- A shell that carries a harness's variables ranks its person's requests as an agent's (S-299). `--actor human` overrides.
- The stored priority lags a sign-off added while a change is queued: it counts from the next formation's judgment, one batch at most.
- A landing queued before the migration reads as an agent's at priority 0 until formation judges it again.
- The policy table is additive to format 1, so an older daemon reports a policy with `[priority]` as `invalid_policy`: upgrade daemons before policies.

## Alternatives

- **Only the verified signals** (a person-key sign-off and the web UI), which an agent cannot get by declaring, but which miss a person at a terminal; or only the landing's requester, which misses a person's own proposal under automatic landing and a reviewer's accept.
- **No actor change**, so every harness agent without `REEF_AGENT` ranks as a person (the spike); or every CLI command, comments included, which changes R3.12's and R3.33's routing here.
- **The first matching rule sets the priority**, as `[[conflicts.rule]]` does: simpler to read, but a "docs last" rule would also put a person's docs change last. Or named classes (`urgent`, `normal`, `low`) with no numbers.
- **Strict priority with no aging** (agents can wait for ever behind a busy person or a strong rule); a fairness slot (every fourth batch led by the oldest landing); or cancelling and re-forming a testing batch when a person's change arrives (faster for the person, wasted executor work for everyone).
- **Judging every queued change again at each formation** for an exact priority: one more judgment per queued change per batch.
- **The landing queue only**, leaving R3.45's two constants: a clean S, but a person's checks still wait behind every agent's jobs.
- **No API change**, so the order is visible only in which change lands first; or also a queue order on `ListLandings`, as `ListJobs` has, for R3.34 now.
