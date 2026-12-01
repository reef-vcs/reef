# 0102. Per-target evidence

- Status: accepted
- Date: 2026-11-30
- Ticket: R3.19

## Context

The design says evidence kinds are fine-grained enough that "a passing test target on a tree is one object, so partial results compose instead of forcing full reruns", and the gate "asks the executor for only the targets the change can affect". The roadmap's row asks for "evidence kinds scoped to a test or build target".

Much of that already held. R3.01 gives an evidence object an optional `target`, in the executor's own naming, and indexes `evidence_by_tree` by it. `[[require]] targets` lists targets by hand, and the newest trusted verdict for each pair decides. R3.05 and R3.06 let a job name targets and add finer objects named `<target>#<check>`; R3.07 left open what a finer object means; R3.13 and R3.45 ask executors only for missing pairs, so per-target results already composed for targets a policy listed by hand. A spike on a scratch daemon confirmed that separate adds composed and that a proposal's job asked only for the missing target.

What was missing is where a kind's targets come from, and how a whole-check verdict relates to them. A policy had to list every target in every requirement, so nothing could compute a kind's targets on a tree; a whole-check verdict never stood for a target, so a CI system that ran the whole suite could not satisfy a per-target requirement; and the meaning of finer objects was undecided.

## Decision

**A `[targets]` table, keyed by evidence kind.** `test = ["crates/*/Cargo.toml"]` names marker-file patterns; each directory of the judged tree that holds a match is a target of that kind, named by its path from the root, or `.` for the root. Owners control the table, it needs no executor change, and the reference executor's `run_target` already takes a directory. Keys are evidence kinds, never sign-off kinds; values are 1 to 256 patterns that must name a file; at most 64 kinds, and a kind no `[[require]]` names warns.

**Targets are read from the tree the evidence is about.** The daemon walks only the patterns' leading directories, caches the result by repository, tree and policy SHA-256, and fills `Input.targets` with one `TargetSet` per kind: its patterns as written, its sorted unique targets (at most 1,000), and `cut` when the tree has more, names a directory no evidence target can name, holds more than 10,000 matching files, or cannot be read. A new crate is required at once and a deleted crate's marker removes its target (S-325); a read error is never cached.

**The evaluator matches a set by its kind and patterns.** A set computed for another policy, a stale input or a forged `--input` counts for nothing (S-327). A matching set, not `cut`, with targets, gives the pairs; a missing, cut or empty set falls back to the whole check, with a diagnostic. Fallback always requires something stronger, never nothing.

**A whole-check verdict stands for every target.** For each pair, the newest trusted `pass` or `fail` by witness time decides, a fail winning a tie, among objects of that target or the whole check; a newer per-target verdict overrides a whole one there, and a newer whole one overrides earlier per-target ones. This applies to `[targets]` kinds and to targets a requirement lists by hand, so a full CI run satisfies a per-target requirement and a later rerun narrows it. A whole-check fail is one failed need, not one per target, and a whole-check transfer is recorded once. Finer objects such as `crates/a#clippy` count for nothing: a summary is the executor's verdict on its pair.

**The gate and a batch ask only for what is missing.** `job_groups` already turns the missing pairs into one job per kind, so a batch's tested tree, R3.45's proposals and bisect request only the targets still missing, and a job cut short leaves its passed targets standing.

## Consequences

- A requirement naming a `[targets]` kind gets one job per kind with the targets still missing, on the submitted tree or the batch's tested tree. A crate's tests stop being required when its marker is deleted; the diff shows it.
- A whole-check object now satisfies a target a requirement lists by hand, which is a behavior change for existing policies; a newer object on that target still decides it. The CHANGELOG says so.
- Per-target objects count toward the evaluator's 10,000 trusted objects. A tree with 1,000 targets of each of three kinds holds 3,000 summaries, plus finer objects; past the cap every evaluation blocks with `builtin:input`'s error until R3.18 or a follow-up counts only the newest object per pair (S-328). The docs give the arithmetic.
- One walk per tree and policy, restricted to the patterns' leading directories and cached; a pattern starting with `**` reads the whole tree once. The spike measured 0.05 s for a 20,000-file listing through the CLI.
- No API revision and no migration: needs already carry targets, and the target sets live in memory.

## Alternatives

- **The executor declares a summary's parts.** A summary gains a `parts` field listing the targets it covers, and a whole check is met when each part passes. Executor-owned naming such as Bazel labels works, but Reef learns a tree's targets only after one whole run, the reference executor must enumerate targets, the evidence format gains a field, and the size becomes L.
- **Keep hand-written targets only.** Small, but every target is listed in every requirement and R3.18 has nothing to compute over.
- **Only a whole pass stands for each target.** Each target is then asked of the executor after a deterministic failure, which shows which target fails but reruns the whole suite.
- **Only per-target objects count for a target.** A plain CI system that signs a whole run never satisfies a scoped kind, and every repository adopting `[targets]` needs a per-target executor.
- **Count finer objects for their pair.** A failing check under a passing summary would contradict it; per-test outcomes belong in a report artifact (R3.22).
