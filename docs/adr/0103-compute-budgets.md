# 0103. Compute budgets

- Status: accepted
- Date: 2026-11-30
- Ticket: R3.20

## Context

The design's CI load section says policy sets compute budgets per proposal, per agent and per repository, and that a proposal which exhausts its budget surfaces in the triage inbox rather than running up a bill. Its request names "a budget" beside the tree hash, the targets and the evidence kinds.

Nothing capped what Reef asks executors for. Two places ask, both as `reef-landing`: R3.45 asks for the `[[require]]` pairs an open proposal lacks on its own tree, and R3.14 asks for the pairs a batch lacks on a trial commit. The only bound was R3.45's 32 open proposal jobs per repository. An agent that re-proposes a failing change ten times got ten rounds of checks, and a flood of proposals kept the executors busy all day.

A spike on a scratch daemon found what the ledger has to record. A proposal job's spec names the proposal's change; a batch trial's spec names only the trial's change, and its members are a JSON list on the trial row. What "agent" can be read from is `lifecycle.proposed_by_agent`, which holds an agent's label; a proposal made under a harness without one records only a session; a person's records no agent. Observed `elapsed_ms` and the executor's reported `usage.wall_time_ms` agreed within a few milliseconds, but only the first is the daemon's to vouch for. A landing-service job asks for the default 30-minute wall time, so one job can overrun a small cap.

## Decision

**A ledger written when a job is asked for.** `compute_charges` records one row per job and proposal it was asked for: a proposal's own job its change, a trial job each member of the prefix it tests, with the proposal's round and the agent key at asking time. A batch job's members are only in a JSON list otherwise, the agent key must be the one at asking time, and one table makes every sum one indexed query. The time stays in `jobs`, so nothing is updated when a job ends.

**The daemon's own measure.** A job's time is `elapsed_ms`, the sum over its attempts from each claim to its end, plus a running attempt's time so far, on the queue's clock. Queued time is not charged, and the executor's reported `usage` is never read: it is the executor's word (S-332).

**Equal shares.** A trial job's time is shared equally among the members it tested, so their shares add up to the repository's total and no member pays for the whole batch.

**A proposal is a round.** The proposal cap counts every revision of the change's current round and its share of every batch that tested it; proposing a withdrawn or declined change again starts at zero.

**An agent is a declared label, else its proposing session.** The agent cap counts the proposal's `proposed_by_agent`; without one, `session:<id>` when the proposing transition's actor is an agent; a person's proposal has none. R3.45's `judge::Budget`, a count of open job slots, is renamed `Slots` so two types named for budgets do not sit in one module.

**Per day is the last 24 hours, rolling.** A job counts while it is open or finished less than 24 hours ago, so a held proposal reopens as old jobs age out, not at a midnight that means different hours to different people and releases every held proposal at once.

**Gate new work, through the policy's own evaluation.** A `budget` input carries the change's round, its agent and the repository, measured by the daemon at the gate and by `EvaluatePolicy`, and empty in a batch's tested evaluation and in simulation. A built-in rule, `builtin:budget`, is unsatisfied when a cap is spent, so R3.45 asks for nothing more, the change does not queue, `reef land` reports the rule and `reef policy eval` explains it before an agent asks. Every policy without `[budgets]` evaluates byte for byte as before, since the rule is reported only with the table and `BUILTIN_RULES` stays six.

**No cap on jobs by hand.** `reef job submit` and `SubmitJob` are someone's explicit request and the escape hatch when a cap is wrong; they are never charged and never refused (S-331).

**A person's raise is evidence on one tree.** Kind `budget`, result `pass`, a bound key with actor `human`, a `person` identity, and the table's `presence`. It lifts every cap for that tree, for its own jobs and its queue entry, and a new revision needs a new one. It reuses sign-off checking, presence and pinned passkeys, needs no RPC or schema beyond the ledger, and is bounded because jobs on one tree are. It is not a sign-off: R3.21's `signoff_kinds` does not include it.

**A spent proposal cap is needs-you-now; the others are watching.** Only a person can lift the proposal cap. Agent and repository caps reopen with time, and a spent repository cap would otherwise put every open proposal in front of the person at once, so those held proposals are watching (S-333). The raise ledger is unchanged: a proposal's cause is its commit, so a new revision held again is news and the same commit held again is not.

**No instruction to the agent.** A raise is a person's, as a sign-off is. `reef land`, the status's `next` and `reef policy eval` tell an agent why it is held.

## Consequences

An agent that re-proposes a failing change now gets one round of checks per cap rather than one per attempt, and a flood of proposals is bounded per agent and for the repository. The overrun past a cap is bounded by the jobs already open (R3.45's 32, each at most its wall time) and the batch in flight (R3.14's trial bound).

A spent repository cap holds every proposal in the repository, a person's included, until jobs leave the window; an agent cap below it bounds one agent, a person's raise lifts any tree at once, and a person can still run checks by hand (S-333). An agent can change its label or propose from a new session to escape its cap; the repository cap still binds, and every charge row records the key it counted against (S-329). On the socket an agent running as the user can sign a raise as a person, as it can sign off; `presence = "user_verified"` closes that (S-330).

An operator reading the database sees a repository's spend as long as its jobs live: 30 days by default. Forgetting a repository deletes its charges with its jobs, and GC deletes a job's rows with the job.

A read is three statements over the repository's charges joined with its jobs, plus one for the owners. At 20,000 charged jobs and 200 open proposals it measured about 63 ms in release, over this ticket's 50 ms bar; a summary table is filed as a follow-up.

## Alternatives

- **Join at read time instead of a ledger.** A batch job's members are a JSON list on its trial, the agent key must be the one at asking time, and one table makes every sum one indexed query.
- **Charge the executor's reported `usage`.** It is the executor's word; the daemon can vouch only for claim-to-end time, and not every executor reports CPU time.
- **The UTC or the daemon's local day instead of a rolling window.** A calendar day has a cliff at which every held proposal is released at once, and the local day is ambiguous for a remote daemon and across DST.
- **Stop batches in flight too.** Cancelling mid-batch wastes what is spent and strands changes others wait on; the overrun of finishing is bounded.
- **A raise with an amount, kept by the daemon.** A new RPC on the web listener's allowlist, a CLI command and another table make this ticket L; evidence on one tree needs none of that.
- **A raise button in the web UI now.** It keeps the ticket at M, and `reef evidence add … --verified` from the inbox item's `next` already opens the passkey approval page. It is a follow-up issue.
- **Only the agent label, every unlabeled agent sharing one cap.** One runaway would hold every unlabeled agent at once, so a proposal without a label counts against its proposing session.
