# Issue #515: overlaps in the triage inbox

Phase 3 · Size M in all, two pull requests that each stand alone: PR 1 (S) overlap reads that scale past 100 workspaces and leave a landed change out, PR 2 (M) the Watching item · API revision 70 (PR 2), ADR 0116, threat rows S-396 to S-398 · No migration (schema 41 and `0049_*` are not used, nor S-399 and S-400) · Branch `issue-515-overlaps-inbox` · Follow-up named by R3.36 PR 2 (decision 7 (a), #514) · Builds on: #263 (ADR 0079: `Overlap`, `reef_lib::jj::overlap::find`, `PathCache`), R3.36 (ADR 0113: `GetWorkspaceMap`, `crate::map`, the map's pairs, `mapHref`), R3.33 (ADR 0088: the rule tables, keys, buckets), #372 (ADR 0091: the board, its triggers and pacing), R3.39 (ADR 0093: raises, which this item never gets) · Unblocks: none listed

## Decisions for the user

**Decided 2026-12-10: the user took the recommendation on all three.** The brief below is written for these answers only.

1. **A new pair does not notify.** The item is in Watching, so its raise is 0. The desktop app (`reef_client::inbox::News`, test `watching_items_are_never_news`), `reef inbox watch`'s `new`, and R3.40's Web Push (built from the raise ledger, needs-you-now only) never announce it. *Why*: an overlap is the agents' to resolve, and each agent's own `reef status` already names it. On a busy fleet, pairs come and go with ordinary writes, so a notification per pair would train a person to ignore notifications. It also keeps "no new WRITE": a Watching item writes no raise-ledger row. Not taken: needs-you-now with a raise per pair.
2. **A pair appears within about 5 seconds of the write that starts it.** A snapshot or an `EditFiles` marks the repository for a read 5 s later, and later snapshots in those 5 s join that read. *Why*: at 200 active workspaces, after PR 1, a read costs about 0.2 s, so one read per repository per 5 s is about 4% of a core while any inbox stream is open. The desktop app keeps one open all day. Not taken: a read on every snapshot, or every 30 s.
3. **At most 20 pairs per repository, the longest-standing.** A shown pair leaves only when it ends. A 21st pair waits until one ends. The map counts every pair. *Why*: rows stay put, so "No longer sharing files" on a dimmed row always means the overlap ended. Not taken: the 20 newest, or no cap.

## Context

The issue: "A Watching item when two active workspaces' changes change the same file, so a person is told without opening the map." Its acceptance list is this brief's scope:

- An open pair appears once in Watching, names both workspaces and at least one shared path, and links to the map at the pair.
- It clears when one change stops changing the shared file or lands. Stacked work and paths landed in substance do not appear (ADR 0079).
- A reload keeps it, and it is not re-raised while it stays open.
- No new WRITE. The inbox stays a READ.
- A workspace with more than 10 overlaps is not a Watching item by itself. The item is a pair.

The pair is ADR 0079's overlap at head, read from jj's commits, not from presence (S-384). R3.36's map computes it for every active workspace through `overlap::find` and lists a pair in "Same files" when either workspace's list names the other (`web/src/views/map-logic.ts:56`, `pairs`). This ticket puts the same pairs in the inbox. The map keeps its own list.

Two facts found while writing this brief change the plan:

1. **The overlap read falls off a cliff past 100 active workspaces.** Measured below. The fix is a per-read commit memo in `overlap::find` (PR 1). Without it, the inbox would spend 2 to 3 s per read at 200 workspaces. The map has the same cliff today.
2. **A landed change still names its old peer.** When A's change reaches trunk and A's workspace stays on it, A's `reef status` still names B, though B's no longer names A. The map's "Same files" uses "either side", so it shows the pair. The inbox would too. PR 1 fixes it at the root: a workspace whose own change trunk holds reads no overlap.

### What was verified while writing this ticket

Reef at `30f532fd` (main): API revision 67 (`crates/reef-api/src/lib.rs:49`, the last digest R3.36's at `:267` to `:268`). The last migration is `0046_evidence_link_base.sql`. ADR 0113 is the latest ADR. Threat rows run to S-384 (`docs/threat-model.md:464`). Slots reserved for this ticket: API revision 70, schema 41 with `0049_*`, ADR 0116, S-396 to S-400. Others in flight hold revisions 68 and 69, schemas 39 and 40, ADR 0114 and 0115, and S-386 to S-395. `API_DIGESTS` takes one entry per revision, so if 68 or 69 has not merged when PR 2 does, PR 2 takes the next free revision. The ADR and S-row numbers do not move. Paths are under `crates/` unless they start with `docs/` or `web/`.

**The inbox.**

- One rule table per object (`reef-daemon/src/inbox/rules.rs:23` to `:43`). `classify` places each record by the first row that admits it (`inbox/mod.rs:256` to `:324`). Keys are `<object>:<repo>:<id>` (`:96`). `Object` (`:37`) declares each object's triggers in `triggers()` (`:67` to `:92`). `refresh_operations()` (`:479`) is their union, and it is both `GetInboxResponse.refresh_operations` and the board's subscription filter (`service/inbox/watch.rs:325`).
- `service::inbox::buckets` (`service/inbox/mod.rs:177` to `:221`) reads every source through the per-source READ handlers. `GetInbox` (`:536` onward) and the board's `snapshot` (`watch.rs:560` onward) both call it. A source that fails is the section's `error`, and a failed board read keeps the last good items (`board.rs:98`).
- **Snapshots trigger nothing today.** No object lists `SNAPSHOT` or `EDIT`. The test `refresh_kinds_are_the_triggers_union` asserts it (`inbox/tests.rs:391` to `:402`), and so does `snapshots_alone_read_nothing_and_streams_share_a_read` (`tests/inbox_watch.rs:608`). R3.33's brief left #330 and overlaps out for this reason ("its hook runs after every snapshot").
- **The board's pacing** (ADR 0091 decision 4): batches start at most every 250 ms, and each read holds the next back for 4 × its CPU work, so a trigger storm costs at most a quarter of a core.
- **Raises are needs-you-now only.** `raises::episode` returns `None` for any other bucket (`inbox/raises.rs:25` to `:28`), so a Watching item writes no ledger row and carries `raised: 0`. `reef_client::inbox::News` announces only needs-you-now items raised above what it has seen (`reef-client/src/inbox.rs:58`, test `watching_items_are_never_news` at `:173`). The desktop shell's notices filter on `NeedsYouNow` (`reef-shell/src/notice.rs:204`). R3.40's Web Push is "for needs-you-now from the daemon's raise ledger" (`docs/dev-phases.md:261`) and is not built yet (no push code under `crates/`).
- The web inbox is a projection of the `WatchInbox` stream (`web/src/views/inbox-model.ts`). Rows are held in place by key: a later read replaces a shown row's item in place, and a row whose key left is dimmed with "No longer waiting" (`web/src/inbox/held.ts:39` to `:58`, `Inbox.tsx:52` to `:56`). An item opens at `targetOf` (`web/src/views/inbox-route.ts:16` to `:24`).
- Exhaustive matches on `InboxReason`: `reason_name` (`reef-vcs/src/cli/inbox.rs:175` to `:190`), `Reason::wire` (`inbox/mod.rs:156`), and `REASON_WORDS` (`web/src/views/Inbox.tsx:37` to `:50`). On `inbox_item::Record`: `targetOf` and `wordsOf` (web), `raises::episode` (it has a `_` arm), and `Item::from` in `reef-vcs/src/cli/inbox.rs:205` (it has `_` arms).

**Overlaps and the map.**

- `crate::map` (`reef-daemon/src/map.rs`): `compose` (`:326`) reads the active set once, `listed` (`:385`) keeps each active workspace whose working copy changes paths, `order_and_cap` (`:164`) keeps 200 (newest written first), and `overlap_messages` (`:428`) runs one `overlap::find_with` per listed workspace with a shared active set, then `messages_all` names them from one query.
- `overlap::find` (`reef-lib/src/jj/overlap.rs:419`) loads `@`, returns nothing for an empty change, then `candidates` (`:664`) evaluates two revsets and loads **every working-copy commit in the view** (`:698` to `:704`) and every candidate commit (`:706` to `:730`) through `store.get_commit_async`.
- **jj's store keeps 100 commits** (`jj-core-0.47.0/src/store.rs:49`, `COMMIT_CACHE_CAPACITY`). Past 100 working copies, each find reads every working copy from git again: open the loose object, inflate it. A `sample` of the probe at 200 workspaces shows the read thread in `__open` (3,668 samples), `inflate` (621), `mmap` and `stat`.
- **The cost, measured.** A probe test (since removed) in `reef-daemon/tests/` ran a `TestDaemon` on `Preset::Small` with `main` set two hours back, as in `tests/workspace_map.rs`'s `init_main`. It created N workspaces, each writing one file and snapshotting, then timed one cold and nine warm `GetWorkspaceMap` reads and nine `GetInbox` reads for the repository. "Shared" means every workspace wrote `shared.txt`, so every pair overlaps. "Apart" means each wrote its own file. Release build, M2 Max, `cargo test --release -p reef-daemon --features testing --test <probe> -- --test-threads 1 --nocapture`, two runs:

| Active workspaces | Pairs | `GetWorkspaceMap`, warm (median, range) | The same with a per-read commit memo (prototype) | `GetInbox` today |
| ---: | ---: | --- | --- | --- |
| 25, shared | 195 | 17.6 ms (10.7 to 53.5) | not run | 4.2 ms |
| 50, shared | 445 | 50.3 ms (23.2 to 92.4) | not run | 12.6 ms |
| 50, apart | 0 | 19.1 ms (18.2 to 20.4) | not run | 2.0 ms |
| 100, shared | 945 | 86 to 172 ms (two runs) | 56.8 ms (56.3 to 58.1) | 2.8 to 9.7 ms |
| 100, apart | 0 | not run | 46.5 ms (45.6 to 47.6) | 3.0 ms |
| 120, apart | 0 | 582 ms (550 to 606) | not run | 4.0 ms |
| 160, apart | 0 | 1.38 s (1.35 to 1.45) | not run | 3.9 ms |
| 200, shared | 1,945 | 3.13 s (2.89 to 3.44) | 188 ms (185 to 262) | 4.7 to 21 ms |
| 200, apart | 0 | 2.11 to 2.13 s (two runs) | 150 ms (148 to 156) | 4.5 ms |

  The prototype routed the two load loops in `candidates` through a memo keyed by commit id. It was removed after the run. The memo takes 200 workspaces from 2.1 to 3.1 s down to 150 to 190 ms, 14 to 16 times faster. What is left grows with N²: N finds, each evaluating two revsets and matching against N candidates, about 0.9 ms per find at 200. The inbox's own read without overlaps costs 2 to 21 ms on the same fleet. ADR 0113 estimated "about 70 to 330 ms at the 200-workspace cap". That estimate is wrong by a factor of ten until PR 1 lands.
- **A landed change.** A probe copy of `tests/overlaps.rs`'s `a_change_in_trunk_does_not_overlap_while_its_workspace_exists` (since removed) printed: `A names ["c999ee203649570e"] count 1; B names [] count 0`. The map showed `agent-a overlaps [(B, active true)]` and `agent-b overlaps []`. After A wrote again, A's new change named nothing. So until A's next write, the map's "Same files" shows a pair whose change already landed.

**The web bundle.** Measured on this commit with `npm ci && npm run build` under Node 24.2.0, in a copy of `web/` outside the workspace (the licenses step needs the Cargo tree and was skipped, and the licenses file is not counted): **630,673 bytes of JavaScript** in one script, and **676,737 bytes of assets** less the licenses. The budget is 716,800 bytes of JavaScript and 819,200 of assets (`reef-web/tests/assets.rs:132` to `:148`). Headroom: **86,127 bytes** of JavaScript and 142,463 of assets. R3.40's remaining pull requests and R3.29 still draw on it. This ticket may add at most **2 KiB (2,048 bytes)** of JavaScript. `Visible` and `mapHref` are already in the bundle.

## Data shape

### The pair (daemon)

```rust
// reef-daemon/src/map.rs

/// Pairs the inbox lists per repository at most (#515, decision 3).
pub(crate) const MAX_INBOX_PAIRS: usize = 20;

/// One side of a pair: an active workspace and its change in the view read.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Side {
    pub record: WorkspaceRecord,
    /// Its change, in hex, as the view holds its working copy.
    pub change_id: String,
}

/// Two active workspaces whose changes change the same files (#515): the
/// pair the map's "Same files" names, a listed workspace's active overlap
/// with another listed workspace, whichever side's list names the other.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Pair {
    /// The side with the smaller workspace id.
    pub first: Side,
    pub second: Side,
    /// The paths either side's overlap lists, in string order, at most
    /// `MAX_LISTED_PATHS` (10).
    pub paths: Vec<String>,
    /// At least the larger of the two overlaps' `path_count`, and at least
    /// the merged paths' number before the cut.
    pub path_count: u32,
}

impl Pair {
    /// `<first id>-<second id>`: the item key's object id.
    pub(crate) fn id(&self) -> String;
    /// When the newer of the two workspaces was created. The overlap began
    /// after it, and nothing records when (no write, #515). Stable while
    /// the pair stays open.
    pub(crate) fn since(&self) -> Timestamp;
    pub(crate) fn message(&self) -> v1::WorkspaceOverlap;
}
```

"String order" is Rust's `str` order. `map-logic.ts`'s `pairs` sorts with JavaScript's `<`. The two agree on every path that has no character above U+FFFF, so the inbox's first path is the map's first path.

### The wire (PR 2, `inbox.proto`, additions only)

```proto
// in enum InboxReason, after INBOX_REASON_BUDGET = 11:
  // Watching: two active workspaces whose changes change the same files
  // (#515, ADR 0116): the pair the map's "Same files" names.
  INBOX_REASON_OVERLAP = 12;

// in InboxItem's `oneof record`, after `Workspace workspace = 13;`:
    // Two active workspaces whose changes change the same files.
    WorkspaceOverlap overlap = 16;

// new messages, after InboxItem:

// Two active workspaces whose changes change the same files (#515, ADR
// 0116): a pair GetWorkspaceMap's workspaces form when either one's
// overlaps (ADR 0079) name the other.
message WorkspaceOverlap {
  // The workspace with the smaller id.
  OverlapWorkspace first = 1;
  // The other.
  OverlapWorkspace second = 2;
  // The paths either one's overlap lists, in string order, at most 10.
  repeated string paths = 3;
  // How many paths they share: at least the larger of the two overlaps'
  // `path_count`, and at least the merged paths' number.
  uint32 path_count = 4;
}

// One side of a WorkspaceOverlap.
message OverlapWorkspace {
  // 16 hex characters.
  string workspace_id = 1;
  // Who holds it.
  string owner = 2;
  // Its purpose; empty if not given.
  string purpose = 3;
  // Its change, in hex.
  string change_id = 4;
}
```

No commit id or write time is on the record. Each snapshot changes both, so the item would be sent as changed on every read. Without them it changes only when its paths or count change.

Comment edits on existing messages (each a sentence added; no field changes):

- `InboxItem.key`: the object list becomes "(`proposal`, `help`, `instruction`, `conflict`, `workspace`, `overlap`)".
- `InboxItem.since`: add ", and for a pair, when the newer of its two workspaces was created".
- `InboxItem.change_id`: "empty for a workspace with none, or a pair".
- `InboxItem.commit_id`: "empty for a help request, an instruction or a pair".
- `GetInboxResponse.refresh_operations`: add "SNAPSHOT and EDIT change only pairs: WatchInbox reads a repository on them at most every 5 seconds, and a client that reads on them should space its reads as much."
- The `InboxService.WatchInbox` comment's sentence "The daemon reads a repository again when an operation or a presence entry that can change its inbox is recorded" gains ", within 5 seconds for a snapshot or a file edit".

`reef-api/src/lib.rs`: `API_REVISION` 70 (or the next free), and one digest appended with `// #515: InboxReason.OVERLAP, InboxItem.overlap, WorkspaceOverlap, OverlapWorkspace.`

### The item

| Field | Value |
| --- | --- |
| `key` | `overlap:<repo>:<first id>-<second id>` |
| `reason`, `bucket` | `OVERLAP`, `WATCHING` |
| `headline` | `1a2b3c4d (agent-a@host) and 5e6f7a8b (agent-b@host) both change src/lib.rs (+1 more)`: each side's first 8 hex characters, then its owner in parentheses (left out when empty), then `paths[0]`, then ` (+N more)` with N = `path_count` − 1 when N > 0 |
| `since` | `Pair::since` |
| `change_id`, `commit_id` | empty |
| `next` | `["reef", "ws", "map", "--repo", <repo id>]` |
| `record` | `overlap`, `Pair::message` |
| `raised` | always 0 (Watching) |

## Decisions (made by this brief)

- **Size: M, two pull requests.** PR 1 (S) changes overlap reads for everyone who reads them: status, the map and the inbox. It has no API change and stands alone. PR 2 (M) is the item. PR 2 depends on PR 1, because without PR 1 a repository with 200 active workspaces makes every inbox read take 2 to 3 s.
- **A per-read commit memo, not a cache keyed by operation** (PR 1). A cache of pairs by head operation would miss on every trigger the board reads on, since each trigger is a new operation, and `GetInbox` is rare. The cost is in reloading commits, so the fix goes there. The memo lives for one read job and holds at most the view's working copies plus `MAX_CANDIDATES` (1,000) commits.
- **A workspace whose own change trunk holds reads no overlap** (PR 1, an amendment to ADR 0079). This applies when its `@` is an ancestor of `landed_trunk`, or when its line landed in substance (`candidate_landed` applied to `@`). Without it, the acceptance item "it clears when one change lands" fails until the landed workspace writes again (verified above). The rule goes in `overlap::find`, so `reef status`, the map and the inbox agree.
- **The pairs come from the daemon.** The issue requires the inbox to agree with the map, so `map::pairs` reuses the map's own read: the same active set, the same 200-workspace cap, the same finds, and the rule of `map-logic.ts`'s `pairs` ported to Rust (`pair_up`). A test checks that the two agree. The map page keeps computing its own list from `GetWorkspaceMap`.
- **No read when fewer than two workspaces are active.** `map::pairs` returns empty before it reads the head. A one-agent repository pays one database read per inbox read.
- **Triggers** (`Object::Overlap`): every operation kind that can move a working copy, trunk or the active set. That is `SNAPSHOT`, `EDIT`, `CREATE_WORKSPACE`, `RELEASE_WORKSPACE`, `MOVE_WORKSPACE`, `ABANDON`, `UNDO`, `IMPORT_REFS`, `EXTERNAL`, `OTHER`, `LAND`, `BATCH`, `REBASE`, `FETCH` and `REVERT`: the map's `asks` set (every kind but `DESCRIBE`, `COMMENT`, `CONFLICT_ASSIGNMENT`, `TRANSITION`, `PUBLISH`), with `UNSPECIFIED` left out. There are no presence triggers, because pairs are read from commits, not presence (S-384). `SNAPSHOT` and `EDIT` are **settled** (user decision 2).
- **"Not re-raised while it stays open"** maps to three facts, none of them a write:
  1. The key is the two workspace ids. It stays the same while the pair is open, through every snapshot, a move to a new change, and a daemon restart.
  2. The web holds rows by key. A read replaces a shown row in place. A reload's first read shows every item with no "new" count. Only a key the page has not shown goes behind the count.
  3. The item is Watching, so its raise is 0. Nothing that notifies (the desktop app, `reef inbox watch`'s `new`, Web Push) ever announces it.

  The forward-only mark (`inbox_marks`) is the landed digest's alone, and pairs do not use it. A pair that closes and opens again is a new arrival, behind the count.
- **No new WRITE.** No RPC is added. `MarkInboxSeen`, `web/rules.rs` and `remote/rules.rs` do not change. A Watching item writes no raise-ledger row.
- **The link** is `mapHref({ repo, sel: paths[0] })`: the map at the root with the first shared file selected, whose detail lists both workspaces. That is where the map's own "Same files" line links at the root focus (`WorkspaceMap.tsx:462` to `:469`). With no path, the link is `mapHref({ repo })`.
- **A departed pair's row** says "No longer sharing files" in place of "No longer waiting".

## PR 1: overlap reads that scale and leave a landed change out

### `crates/reef-lib/src/jj/overlap.rs`

```rust
/// Commits one read job loads, each once (#515). jj's store keeps 100
/// commits, so finds for more active workspaces than that, at one view,
/// each read every working copy from git again. A `Commits` lives for one
/// read job at one view and is never kept past it.
#[derive(Debug, Default)]
pub struct Commits {
    loaded: Mutex<HashMap<CommitId, Commit>>,
}

impl Commits {
    /// `id` from `store`, loaded at most once per `Commits`.
    pub async fn get(&self, store: &Arc<Store>, id: &CommitId) -> Result<Commit, BackendError>;
}
```

- The lock is never held across the `await`. A miss loads, then inserts. Two concurrent misses both load, as `PathCache` allows (ADR 0079 decision 5).
- `find` gains a parameter: `pub async fn find(repo, scope, policy, cache, commits: &Commits, should_stop)`. Every `store.get_commit_async` in `find` and `candidates` goes through `commits.get`: `mine` (`:428`), the trunk commit (`:452`), the working copies (`:699`) and the candidates (`:707`). `landed_heads` and `trunk_trees` keep the store, since their results are cached per operation already.
- **The landed `@` rule.** In `find`, after the empty check (`:431` to `:433`) and once `trunk` is resolved: when there is a trunk and `repo.index().is_ancestor(mine.id(), &trunk.commit_id.to_id())`, return `Found::default()`. After the candidate loop, when `found.count > 0` and there is a trunk, load the landed heads as the loop does (reusing `landed` when the loop loaded it), and when `candidate_landed(repo, cache, &mine, &my_paths, &heads)` is true, return `Found::default()`. Doc sentence on `find`: "A workspace whose own change trunk holds, by ancestry or in substance, has no overlap (#515): its work has landed."
- Update `find`'s callers in this file's tests to pass `&Commits::default()`.

### `crates/reef-daemon/src/overlap.rs`

- `find_with` gains `commits: &Commits` and passes it on. `find` passes `&Commits::default()`. `GetStatus` and `GetWorkspace` behave as before, except for the landed `@` rule.

### `crates/reef-daemon/src/map.rs`

- `overlap_messages` creates one `Commits` and passes it to every `find_with`. The module doc gains: "One read loads each commit once (#515)."

### The measurement

`crates/reef-daemon/tests/overlap_cost.rs` (new, `#[ignore]`d, in the pattern of `tests/inbox_cost.rs`). Run it with `REEF_OVERLAP_COST=50,100,200 cargo nextest run --release -p reef-daemon --features testing --test overlap_cost --run-ignored all --no-capture`. For each size and for the two scenes "shared" (every workspace writes `shared.txt`) and "apart" (each writes `own/<n>.txt`), it builds the fleet on `Preset::Small` with `main` written two hours back (copy `init_main`, `load` and `seconds_since_epoch` from `tests/workspace_map.rs`). It times one cold and nine warm `GetWorkspaceMap` reads and prints one JSON line: `{"scene","workspaces","pairs","map_cold_ms","map_median_ms","map_min_ms","map_max_ms"}`. Here `pairs` is the number of distinct `{W, P}` with P an active, listed overlap of W. PR 2 adds `inbox_median_ms`, `inbox_min_ms` and `inbox_max_ms` (nine `GetInbox` reads of the repository).

### Documents (PR 1)

- `docs/adr/0079-overlaps.md`: an amendment section, "Amendment, <date> (#515): a landed change, and one commit read per read". It says that a workspace whose `@` trunk holds, by ancestry or as a landed line, has no overlap, so a pair clears when either change lands. It also says that finds at one view share a per-read commit memo, because jj's store keeps 100 commits, and gives the numbers from `overlap_cost`.
- `docs/adr/0113-workspace-map.md`: correct the cost figure, in place and with a note. In Consequences, replace "about 70 to 330 ms at the 200-workspace cap" with the figure `overlap_cost` measures on PR 1's head at 200 workspaces. Mark that sentence "(corrected by #515)". Then append a section "Amendment, <date> (#515): the cost at the cap". It records that the cap cost was 2.1 to 3.1 s before PR 1, measured as this brief's table shows (M2 Max, `Preset::Small`, 200 active workspaces, warm). It names the cause, jj's store keeping 100 commits so each find reloaded every working copy from git. It gives the figure after PR 1, and says that a landed workspace now forms no pair on the map. In `docs/adr/README.md`, the 0113 row's status becomes "accepted (amended for #515)". PR 2 changes the row to "accepted (amended for #515; see 0116)".
- `docs/benchmarks.md`: after the "Workspace map (R3.36)" paragraph, a paragraph "Overlaps at fleet size (#515)" with a table of `overlap_cost`'s lines before (this brief's numbers) and after PR 1 (measured on the head), with the machine named. Correct the R3.36 paragraph's sentence "At the 200-workspace cap, 21 warm finds' few milliseconds become some tens" to point at the new table.
- `CHANGELOG.md` Unreleased: "A workspace whose change has landed no longer reports overlaps (#515)." and "Overlap reads (`reef status`, the map) stay fast past 100 active workspaces (#515)."

## PR 2: the Watching item

### `crates/reef-daemon/src/map.rs`

- Split `compose` (`:326`) so the part before areas and landed paths is a function both reads call:

```rust
/// The active workspaces whose change changes a path under `dir`, newest
/// written first and capped at `MAX_MAP_WORKSPACES`, with how many there
/// were and each listed one's overlaps: what the map and the inbox's pairs
/// share (#515).
async fn fleet(
    state: &AppState,
    head: &ReadonlyRepo,
    repo_id: RepoId,
    active: &[WorkspaceRecord],
    dir: Option<&str>,
    root: &Path,
    user_email: &str,
    stop: &Stop,
) -> (Vec<Listed>, usize, Vec<(Vec<v1::Overlap>, u32)>)
```

  `compose` calls it, then builds areas and landed paths as today. Its output is unchanged (tests 1 to 9b of `tests/workspace_map.rs` stay green).
- `Side`, `Pair`, `MAX_INBOX_PAIRS` (above), and:

```rust
/// The pairs among `listed`: for each listed workspace W and each overlap
/// O of W with `O.active` and `O.workspace_id` another listed workspace P,
/// one pair {W, P}, its paths both directions' merged in string order and
/// cut at `MAX_LISTED_PATHS`, its count as `Pair::path_count` says. Pure.
fn pair_up(listed: &[Listed], overlaps: &[(Vec<v1::Overlap>, u32)]) -> Vec<Pair>

/// The `max` longest-standing of `pairs`: oldest `since` first, ties by
/// `id` (decision 3).
fn longest_standing(pairs: Vec<Pair>, max: usize) -> Vec<Pair>

/// The pairs of `repo`'s active workspaces at its head, at most
/// `MAX_INBOX_PAIRS` (#515, ADR 0116): one read job, as the map reads them.
/// Nothing is read when fewer than two workspaces are active.
pub(crate) async fn pairs(state: &Arc<AppState>, repo: RepoId) -> Result<Vec<Pair>, Status>
```

  `pairs`: `overlap::active(state, repo)`, and an empty result when it holds fewer than two. Otherwise take the handle (`state.manager.handle(repo)`), the root (`state.db.repository(repo)?.root`) and `state.settings.user_email()`, then `state.reads.current(&handle)` once and one `state.reads.run` job: `fleet(…, dir: None, …)`, `pair_up`, `longest_standing(…, MAX_INBOX_PAIRS)`. A failure to resolve the repository, read the head or run the job is the `Status` (the section's error). A failed find is best effort inside, as on the map. Instrument it with `#[tracing::instrument(skip_all, fields(%repo))]`.

### `crates/reef-daemon/src/inbox/`

- `mod.rs`: `Object::Overlap` (prefix `"overlap"`, in `ALL`). Its `triggers()` arm lists the operation kinds in "Decisions", with no presence kinds. `Reason::Overlap` (in `ALL`, bucket Watching, wire `v1::InboxReason::Overlap`). `Sources` gains `pub overlaps: Vec<crate::map::Pair>` ("Pairs of active workspaces whose changes change the same files, at most `MAX_INBOX_PAIRS`."), and `Sources::empty` sets it empty. `classify` places each pair by `rules::OVERLAP` and builds `overlap_item(repo, reason, pair)` with the fields in "The item".
- Also in `mod.rs`:

```rust
/// Operation kinds that change only pairs and come with every write an
/// agent makes: the board reads a repository on them at most once per
/// [`SETTLE`] (#515, ADR 0116).
pub(crate) const SETTLED: [OperationKind; 2] = [OperationKind::Snapshot, OperationKind::Edit];
/// How long a settled trigger waits, collecting the ones after it.
pub(crate) const SETTLE: Duration = Duration::from_secs(5);
/// Whether `kind` is settled.
pub(crate) fn settles(kind: OperationKind) -> bool
```

- `rules.rs`: `pub(crate) const OVERLAP: Rules<v1::WorkspaceOverlap> = &[(Reason::Overlap, shares_files)];` with `fn shares_files(pair: &v1::WorkspaceOverlap) -> bool { pair.path_count > 0 }`. `tables()` returns six tables, the new one last. Its doc: "a pair that shares files (#515); `map::pairs` forms only such pairs, and the row says so in the table."
- `words.rs`: `pub(super) fn overlap(pair: &v1::WorkspaceOverlap) -> String`, as "The item" says. The module doc's exception "except names: agents and attestor sets" becomes "except names: agents, attestor sets, workspace owners and an overlap's first path".

### `crates/reef-daemon/src/service/inbox/`

- `mod.rs`, `buckets` (`:177`): after `assignments`, `let overlaps = crate::map::pairs(state, repo).await?;` passed in `Sources`. Both `GetInbox` and the board get it.
- `watch.rs`:
  - `Task` (`:159`) gains `settling: HashMap<RepoId, Instant>` ("Repositories a settled trigger marked: when to read them").
  - In `run`'s operation arm (`:260` to `:268`): for each operation with a parsable repository, when `crate::inbox::settles(operation.kind())` call `task.settle(repo, Instant::now())`, else `task.dirty.insert(repo)`.
  - `fn settle(&mut self, repo: RepoId, now: Instant)`: `self.settling.entry(repo).or_insert(now + SETTLE);`, so the first settled trigger sets the time and later ones join it.
  - `next_due` (`:429`): `settling` instants of idle repositories join `restale` and `retry` in the `min`.
  - `start` (`:462`): a repository whose `settling` instant is at or before `start` is due. Every repository a read starts for leaves `settling`, because the read covers what was recorded before it began. A snapshot recorded during a read sets a new entry, so it is read again 5 s later.
  - `reconcile` (`:412` to `:420`): a forgotten repository leaves `settling` too.
  - The module doc's trigger paragraph gains: "A snapshot or a file edit (`inbox::SETTLED`) changes only pairs and comes with every write an agent makes, so it marks its repository for a read 5 s on (`inbox::SETTLE`), and the ones in between join that read (#515)."

### `crates/reef-vcs/src/cli/inbox.rs`

- `reason_name`: `v1::InboxReason::Overlap => "overlap"`. No other change: the text prints the headline and `next`, and the JSON `Item` already has `reason`, `headline`, `since` and `next`. `change` is null for a pair.
- `reef schema`'s `OUTPUTS` row for `inbox` is unchanged (`reason` is a string). Run `tests/schema.rs` to confirm.

### SDKs

`just python-gen`, and commit what it writes. If `sdk/typescript` holds generated files, regenerate them as its README says.

### `web/`

- `src/views/inbox-route.ts`: in `targetOf`, before the `item.changeId` line: `if (record.case === "overlap") return mapHref({ repo, sel: record.value.paths[0] ?? "" });` (import `mapHref` from `./map-route`).
- `src/views/Inbox.tsx`:
  - `REASON_WORDS[InboxReason.OVERLAP] = "same files"`.
  - In `Row`, render the link's text through `<Visible text={title} />` when `item.record.case === "overlap"` (import `Visible` from `../ui/visible`). The headline holds agent-chosen owners and paths (S-397).
  - In `Row`, the departure words: when `departed === "done"` and `item.record.case === "overlap"`, say `No longer sharing files`. Otherwise use `DEPARTED_WORDS[departed]` as today.
  - The header comment's list of what opens where gains "a pair opens the map at its first shared file".
- No change to `inbox/needs.ts`, `inbox/held.ts`, the model, or the title count.

The row, as it renders in Watching (text mockup; the reason column on the left, as for other rows):

```
same files   1a2b3c4d (agent-a@host) and 5e6f7a8b (agent-b@host) both change src/lib.rs (+1 more)
             reef · 2 h ago
             Run reef ws map --repo 6f1e…
```

The first line links to `/repos/<repo>/map?sel=src%2Flib.rs`. When the pair ends, the row stays, dimmed: `reef · 2 h ago · No longer sharing files`.

## Deliverables

### PR 1

- `crates/reef-lib/src/jj/overlap.rs`: `Commits`, `find`'s parameter and the landed `@` rule, and the tests below.
- `crates/reef-daemon/src/overlap.rs`, `src/map.rs`: `find_with`'s parameter, one `Commits` per map read.
- `crates/reef-daemon/tests/overlaps.rs`, `tests/workspace_map.rs`: tests 1 to 3. `tests/overlap_cost.rs` (new).
- Documents: as "Documents (PR 1)" says.

### PR 2

- `crates/reef-api/`: `inbox.proto` additions and comments, `API_REVISION` 70 (or the next free), one digest.
- `crates/reef-daemon/`: `map.rs` (`fleet`, `Side`, `Pair`, `pair_up`, `longest_standing`, `pairs`), `daemon.rs` (`map_pair_reads`), `inbox/mod.rs`, `inbox/rules.rs`, `inbox/words.rs`, `inbox/tests.rs`, `service/inbox/mod.rs`, `service/inbox/watch.rs`, `tests/inbox_overlaps.rs` (new), `tests/inbox_watch.rs` (one test rewritten), `tests/overlap_cost.rs` (the inbox columns).
- `crates/reef-vcs/src/cli/inbox.rs`: `reason_name`.
- `sdk/`: regenerated.
- `web/`: `inbox-route.ts`, `Inbox.tsx`, `inbox-route.test.ts`, `inbox.test.tsx`, `e2e/inbox.spec.ts`.
- Documents: see "Documentation".

## Tests

PR 1:

1. `tests/overlaps.rs`, `a_change_in_trunk_does_not_overlap_while_its_workspace_exists` (`:546`): after `point_main`, also `assert!(status(client, &a).await.overlaps.is_empty())` and `overlap_count == 0` for A, and the same through `inspect`.
2. `tests/overlaps.rs`, `a_change_landed_in_substance_names_no_overlap` (new): A and B each write `shared.txt` (`"a\n"`, `"b\n"`). Then, outside the daemon, `commit_outside(&repo.root, &base(client, &a).await, &[("shared.txt", "a\n")], true)`, a trunk commit on A's base whose tree is A's. A's status has no overlaps and `overlap_count` 0. B's has none either, as before.
3. `tests/workspace_map.rs`, `a_landed_workspace_forms_no_pair` (new): A and B write one file, then `point_main` to A's commit (copy `point_main` from `tests/overlaps.rs:256`). The map lists both, and neither workspace's `overlaps` names the other. The existing `agrees_with_get_workspace` (test 2 of R3.36) stays green, which checks that the map's finds with one shared `Commits` equal `GetWorkspace`'s with a fresh one.
4. `reef-lib` unit test in `overlap.rs`, `one_commits_serves_many_finds`, on the temporary repository the file's tests already build: three working copies writing one path. For each one's `@`, `find` with one `Commits` shared across all three calls returns a `Found` equal to `find` with a fresh `Commits`.

PR 2, `crates/reef-daemon/src/map.rs` unit tests (pure, on hand-built `Listed` and `v1::Overlap` values; `Listed` needs a `WorkspaceRecord`, so build one with a helper):

5. `pair_up`:
   - A names B and B names A. One pair, `first` the smaller id, paths merged and sorted, `path_count` the larger count.
   - Only A names B. Still one pair.
   - A names B with paths `["x"]` and count 1, B names A with `["y"]` and count 1. Paths `["x", "y"]`, `path_count` 2.
   - An overlap with `active` false, or naming a workspace not listed, or naming W itself: no pair.
   - 12 paths merged: 10 listed, `path_count` 12.
   - Three workspaces overlapping pairwise: three pairs.
6. `longest_standing`: four pairs whose newer workspaces were created at t = 4, 1, 3, 1 (two tied at 1). With `max` 3, the two at t = 1 (by id), then t = 3.

PR 2, `crates/reef-daemon/src/inbox/tests.rs`:

7. `every_reason_is_in_exactly_one_table` and `needs_rows_come_before_watching_rows` pass with the sixth table.
8. `a_pair_is_a_watching_item` (new): `Sources` with one pair (ids `aaaa…`, `bbbb…` of 16 hex each; owners `agent-a@host` and empty; paths `["src/lib.rs", "src/x.rs"]`, `path_count` 2). One item, key `overlap:<repo>:aaaa…-bbbb…`, reason `Overlap`, bucket Watching, headline `aaaaaaaa (agent-a@host) and bbbbbbbb both change src/lib.rs (+1 more)`, `change_id` and `commit_id` empty, `next` `["reef", "ws", "map", "--repo", <repo hex>]`, `since` the later `created_at`.
9. `refresh_kinds_are_the_triggers_union` (`:391`): now asserts `Snapshot` and `Edit` **are** in `refresh_operations()`, and `refresh_presence()` is unchanged. A new assertion: `settles(Snapshot)`, `settles(Edit)`, `!settles(Comment)`, `!settles(Land)`.

PR 2, `crates/reef-daemon/tests/inbox_overlaps.rs` (new; a fixture as `tests/workspace_map.rs`'s, with `init_main`, `create`, `write`, `remove` copied; `no_automatic_snapshots`):

10. `a_pair_is_one_watching_item`: A writes `src/shared.rs` and `src/a.rs`, and B writes `src/shared.rs`. `GetInbox` for the repository has exactly one item whose reason is `OVERLAP`. Check its key, its headline (both short ids and owners, `src/shared.rs`, no "more"), its bucket (Watching), `raised` 0, and the record's two sides (ids, owners, change ids equal to `GetWorkspace`'s `change_id` for each), `paths == ["src/shared.rs"]` and `path_count` 1. `needs_you_now` is empty.
11. `it_agrees_with_the_map`: three workspaces, A and B on `x.rs`, B and C on `y.rs`, and A and C on nothing shared. The inbox's pair keys equal the pairs formed from `GetWorkspaceMap`'s response by the same rule, written out in the test as `map-logic.ts`'s `pairs` reads (active, listed, either direction). That is two pairs, `A-B` and `B-C`.
12. `stacked_and_landed_work_forms_no_pair`: B created `--new-on` A's change and writing A's file gives no item. Then A and C write one file, `point_main` to A's commit, and the `C-A` item is gone from the next `GetInbox`.
13. `it_clears_when_a_change_stops_changing_the_file_and_returns_with_its_key`: the pair from test 10. `remove(b, "src/shared.rs")` and no item. B writes it again and the item is back with the same key.
14. `a_workspace_with_many_overlaps_is_only_pairs`: W and 11 others each write `shared.txt`. No item's key names W alone (every `overlap:` key has two ids). At most `MAX_INBOX_PAIRS` items have reason `OVERLAP`. The listed ones are the 20 whose newer workspace was created first (by `created_at` from `ListWorkspaces`, ties by key).
15. `one_workspace_reads_no_pairs`: with one active workspace that wrote a file, `GetInbox` lists no `OVERLAP` item, and `map::pairs` never read the head. The read pool has no job counter (`read/mod.rs` counts only `at_loads`), so add `pub map_pair_reads: std::sync::atomic::AtomicU64` to `AppState` after `map_landed` (`daemon.rs:179`, built as 0 at `:495`; doc "Overlap reads `map::pairs` made, for tests"). `map::pairs` bumps it after the two-workspace check. The test asserts it is 0 here, and that it grows after a second workspace writes and `GetInbox` is read again.
16. `no_write`: with a `WatchInbox` stream open (the board writes the ledger, `GetInbox` never does), the scene of test 10 and then test 13's removal leave `SELECT count(*) FROM inbox_raises` unchanged. Open `reef.sqlite3` with `rusqlite` as `inbox_watch.rs`'s `refuse_ledger_writes` (`:917`) does.

PR 2, `crates/reef-daemon/tests/inbox_watch.rs`:

17. Rewrite `snapshots_alone_read_nothing_and_streams_share_a_read` (`:608`) as `snapshots_read_once_per_settle_and_streams_share_a_read`. After the create's read settles, take 20 snapshots of the one workspace in a tight loop. After 2 s, `state.inbox.reads()` is unchanged. After 7 s it is exactly one more. The help-request and attention halves stay as they are.
18. `a_pair_enters_and_leaves_the_stream` (new): with a stream open, A and B write one file. The pair's key arrives in an `items` frame within 8 s of B's snapshot, with bucket Watching and `raised` 0, and the section's `raised_through` does not move. B removes the file and snapshots, and the key arrives in `left` within 8 s.

PR 2, `web/` (Vitest):

19. `src/views/inbox-route.test.ts`: `targetOf` for an `overlap` record with paths `["src/lib.rs"]` is `/repos/<repo>/map?sel=src%2Flib.rs`. With no paths it is `/repos/<repo>/map`.
20. `src/views/inbox.test.tsx`, `lists a pair under watching, linking to the map, and says when it ended` (new; add an `overlap` item to the `InboxDaemon` fixture in `src/test/inbox-daemon.ts`): the Watching region has the row with "same files" and the headline. The link's `href` is the map's. A second frame without the key dims the row with "No longer sharing files". A headline holding U+202E and `<b>x</b>` shows the `⟨U+202E⟩` marker and the literal text.

PR 2, `web/e2e/inbox.spec.ts`:

21. `test("the inbox watches two workspaces on one file, and lets them go", …)`: with the fixture's two workspaces, `reef.edit(a, { "shared.txt": "a\n" })` and `reef.edit(b, { "shared.txt": "b\n" })`, then open the home page. The Watching region holds a row containing both short ids and `shared.txt` within 10 s, without a reload. Its link opens the map with "Same files" visible and `shared.txt` selected. Back on the inbox, `unlink` `shared.txt` in b and `reef.reef(["ws", "snapshot", b.id])`. Within 10 s the row reads "No longer sharing files". After a reload, no such row. Run in Chromium and WebKit.

## Order of work

Each step is one jj change ending with its tests green, `just doc` and `just preflight` clean.

PR 1:

1. **The landed `@` rule.** In `overlap.rs`, tests 1 to 3. Run `cargo nextest run -p reef-daemon --no-fail-fast --test overlaps --test workspace_map` and `cargo nextest run -p reef-lib -E 'test(overlap)'`.
2. **The commit memo.** `Commits`, the parameter, `find_with`, one per map read, and test 4. Run the same commands plus `cargo nextest run -p reef-daemon --test status`.
3. **The measurement and documents.** `tests/overlap_cost.rs`. Run it at 50, 100 and 200 in release before step 2's change (on `main`) and after, and record both in `docs/benchmarks.md`. Then the ADR 0079 amendment, the ADR 0113 correction and CHANGELOG. Run `just doc-links` and the full `reef-daemon` and `reef-lib` suites. Also run the status bench rows `index_clean_open_changes` and `map_open_changes` on `large` and check they stay inside their gates.

PR 2 (after PR 1 merged, on the new `main`):

0. **The measure.** `just web-build` and the `bundle_budget` line on `main`. Write the JavaScript bytes down.
1. **The pair.** `map.rs`'s `fleet` split (R3.36's tests unchanged), `Pair`, `pair_up`, `longest_standing`, `pairs`, and tests 5 and 6.
2. **The API and the item.** The proto, revision and digest, `Object::Overlap`, `Reason::Overlap`, the rule, the words, `classify`, `buckets`, `reason_name`, the SDKs, and tests 7 to 16. Run `cargo nextest run -p reef-daemon --no-fail-fast -E 'test(inbox) | test(api_v1)'`, `cargo nextest run -p reef-api` and `cargo nextest run -p reef-vcs -E 'test(schema) | test(inbox)'`.
3. **Settled triggers.** `SETTLED`, `SETTLE`, `settles`, the `Task` changes, tests 17 and 18. Run `cargo nextest run -p reef-daemon --test inbox_watch --no-fail-fast` three times, because its timings are tight.
4. **The web.** `inbox-route.ts`, `Inbox.tsx`, tests 19 to 21. Run `just web-check`, `just web-e2e --project=chromium --project=webkit -g inbox`, and the bundle line again: within 2 KiB of step 0.
5. **Documents.** See "Documentation". Run `just doc-links`, then the full `reef-daemon` and `reef-vcs` suites, and `REEF_OVERLAP_COST=50,100,200` with the inbox columns.

## Verification

```sh
cargo nextest run -p reef-lib -E 'test(overlap)'
cargo nextest run -p reef-daemon --no-fail-fast          # overlaps, workspace_map, inbox, inbox_overlaps, inbox_watch, the rest
cargo nextest run -p reef-vcs --no-fail-fast
REEF_OVERLAP_COST=50,100,200 cargo nextest run --release -p reef-daemon --features testing --test overlap_cost --run-ignored all --no-capture
REEF_BENCH_PRESET=large cargo bench -p reef-daemon --features testing --bench status -- open_changes
just web-check && just web-e2e --project=chromium --project=webkit
just web-build && REEF_WEB_EXPECT_BUILT=1 cargo nextest run -p reef-web --no-capture -E 'test(bundle_budget)'
just doc && just preflight
# By hand, on a scratch daemon (its own REEF_STATE_DIR and REEF_SOCKET in a `mktemp -d` directory)
# and a scratch repository, never the real ones: two workspaces write one file;
# `reef inbox --repo <scratch>` lists "overlap" under watching within 5 s of the second snapshot;
# `reef inbox watch --repo <scratch> --for 20` prints it with "raised": 0 and it is never in `new`;
# `reef ws map --repo <scratch>` names the same pair; remove the file in one workspace,
# `reef ws snapshot <id>`, and the item leaves.
```

No Linux-only code. CI's `ubuntu-24.04` and `overlayfs` jobs run the new tests.

## Performance expectations

- **One overlap read**, per inbox read of a repository with at least two active workspaces: about 20 ms at 50 workspaces, about 50 ms at 100, and about 150 to 190 ms at 200 after PR 1, measured on an M2 Max. A repository with fewer than two active workspaces pays one database read. `overlap_cost` records the real figures in `docs/benchmarks.md`.
- **The board**: a snapshot or file edit reads its repository at most once per 5 s. At 200 workspaces that is about 0.19 s of work per 5 s, about 4% of a core, while any `WatchInbox` stream is open, and nothing when none is. Other triggers are paced as before (ADR 0091), and the quarter-core bound holds. The inbox's own read without overlaps (2 to 21 ms measured) is unchanged.
- **`GetInbox`** over every repository: one overlap job per repository with at least two active workspaces, one after another as the sections are read today.
- **`reef status` and `GetWorkspace`**: unchanged for a workspace under 100 working copies, and faster past it (the memo inside one find). A landed workspace skips its candidates.
- **Memory**: one `Commits` per read job, dropped with it, at most the view's working copies plus 1,000 commits.

## Threat model rows

| ID | Threat | Actor | Severity | Description | Mitigation |
| --- | --- | --- | --- | --- | --- |
| S-396 | Inbox reads on every write | A busy fleet; any agent that writes often | Low | Pairs change with snapshots, so the inbox's board now reads a repository on snapshots and file edits, and every read of a repository with two or more active workspaces runs one overlap find per active workspace. | A snapshot or edit marks its repository for a read 5 s on, and later ones join it (`inbox::SETTLE`), so writes cost at most one read per repository per 5 s. The board's pacing keeps every trigger together under a quarter of a core (ADR 0091). One read job covers at most 200 workspaces (`MAX_MAP_WORKSPACES`), each commit loaded once (`overlap::Commits`). Nothing is read for a repository with fewer than two active workspaces. Tests: `inbox_watch::snapshots_read_once_per_settle_and_streams_share_a_read`, `inbox_overlaps::one_workspace_reads_no_pairs`; measured by `overlap_cost`. |
| S-397 | Agent-chosen names in an overlap row | An agent, any writer of the repository | Medium | A pair's headline names both workspaces' owners and a shared path, which agents choose. Direction overrides or markup could make a person act on the wrong workspace. | The row renders as text, never HTML (S-262), through `Visible`, which draws hidden and direction characters as `⟨U+XXXX⟩` markers (S-361). Test: `inbox.test.tsx` "lists a pair under watching…". |
| S-398 | A pair the inbox does not list | A person reading the inbox | Low | The inbox lists at most 20 pairs per repository, among the 200 most recently written active workspaces, from overlap lists of at most 10 each, and a find that fails is skipped. Watching items never notify. A person may read a quiet inbox as no overlap. | The inbox is a pointer to the warning, not the warning itself. Each agent's `reef status` and the map remain it (ADR 0079, 0113), and the map counts every pair. `docs/inbox.md` states the limits. A find that fails is logged as it is for status and the map. |

## Documentation

- `docs/adr/0116-overlaps-in-the-inbox.md` (new) and its row in `docs/adr/README.md`. Mark ADR 0088 and ADR 0091 "amended by 0116" in that index.
  - Context: #515; the map left the inbox out (R3.36 decision 7 (a)); a person should learn of a pair without opening the map.
  - Decision: the pair, its key and record; Watching, with no raise or notification (user decision 1); triggers, and snapshots settled to 5 s (user decision 2); at most 20 pairs, the longest-standing (user decision 3); pairs read by `map::pairs` from the map's own read; no new WRITE.
  - Consequences: the cost figures from `overlap_cost`; a pair shows within about 5 s; a reload or restart shows the same rows.
  - Alternatives: needs-you-now with raises, every-snapshot reads, a 30 s timer, presence as the source (S-384), a cache keyed by operation.
- `docs/inbox.md`:
  - Under "The buckets", the Watching paragraph gains: "and every pair of active workspaces whose changes change the same file, as the map's "Same files" names them, linking to the map at their first shared file; a pair is not announced". The word "map" links to `map.md`.
  - Key examples gain `overlap:<repo>:<id>-<id>`.
  - "Live, and held in place" gains: "a snapshot or file edit, which can start or end a pair, within 5 seconds".
  - "Limits" gains: "At most 20 pairs per repository, the longest-standing, among the 200 most recently written active workspaces; the map counts every pair."
- `docs/map.md`: one sentence under "Same files": "The inbox lists the same pairs under Watching (#515)."
- `docs/threat-model.md`: S-396 to S-398 after S-384, or after the last row when 0114 and 0115's rows merged first.
- `docs/dev-tickets/phase-3/README.md`: the table row and the departure entry, as this brief's own PR adds them; edit them in PR 2 only if the decisions as taken differ.
- `CHANGELOG.md` Unreleased: "The inbox watches pairs of active workspaces whose changes change the same file, linking each to the map (#515)." In Upgrading: "The daemon serves API revision 70 (#515): `InboxReason.OVERLAP`, `InboxItem.overlap`, `WorkspaceOverlap`. No migration."
- `README.md` "Phase 3 so far": one line per PR.

## Out of scope

- **Notifications for a pair** (decision 1), and an overlap event for agents (#330).
- **Symbol-level overlap** (#329).
- **Overlaps with released workspaces' or workspace-less changes**: they are in each workspace's status and the map's detail, not pairs (R3.36 decision 7).
- **Changing the map page**: it keeps its own list. Only its read gets faster and leaves landed work out.
- **A pair that starts from a declared edit** before the write (R3.36 decision 5).
- **Reducing the N² find cost below the memo's figure** (a batch find with one candidate evaluation per read). It is a follow-up if `overlap_cost` shows a fleet past 200 workspaces.

## Risks

- **The landed `@` rule changes `reef status`.** A workspace whose change landed stops naming others at once, instead of at its next write. That is the intended behavior and is covered by tests 1 to 3. The `status` bench gates must hold, and the ancestry check is one index lookup.
- **Flapping at the caps.** A pair can enter and leave when both sides overlap more than 10 changes, so the pair falls out of both lists, or when the repository has more than 200 active workspaces. Its row then dims and comes back behind the count. This is accepted and documented (S-398).
- **Test timing.** Tests 17, 18 and 21 wait on the 5 s settle. Keep the margins stated (7 s, 8 s, 10 s) and run `inbox_watch` three times before pushing.
- **Parallel work.** The tickets holding revisions 68 and 69 append to `API_DIGESTS`, and whoever merges later rebases the one-line entry. R3.40's remaining pull requests touch `Inbox.tsx`. Merge them by hand.

## Acceptance criteria

- [ ] An open pair appears once in Watching, names both workspaces and a shared path, and links to the map at that path (tests 10, 11, 19 to 21).
- [ ] It clears when one change stops changing the file or lands, and stacked or landed-in-substance work forms no pair (tests 1 to 3, 12, 13, 18, 21).
- [ ] A reload shows it again with no "new" count, its key is stable while it is open, and it is never raised or announced (tests 10, 13, 16, 18, 20, 21).
- [ ] No new RPC, web or remote rule, or ledger row (test 16; `web/rules.rs` and `remote/rules.rs` unchanged).
- [ ] Items are pairs only, at most 20 per repository (test 14).
- [ ] Snapshots read a repository at most once per 5 s (test 17), and `overlap_cost` at 200 workspaces is under 300 ms per map read after PR 1.
- [ ] API revision 70 (or the next free), ADR 0116, S-396 to S-398, no migration. The bundle grows by at most 2 KiB of JavaScript. `just preflight`, `just doc` and the full suites pass.

## Departures

- **From R3.33's brief** ("#330 (overlap start) stays out. Overlaps are not an inbox bucket" and "Snapshots alone do not trigger a read"): overlaps enter Watching, and snapshots and file edits trigger a read, settled to one per repository per 5 s. ADR 0091 decision 2's list of triggers is amended by ADR 0116.
- **From R3.36 and ADR 0079**: a workspace whose own change has landed reports no overlap, so the map's "Same files" and each agent's status stop naming a landed change at once. ADR 0113's cost estimate at 200 workspaces is corrected.
- `docs/dev-phases.md`: no row disagrees. R3.33's row ("Needs you now, watching, landed since you last looked") does not list what Watching holds, and #515 has no row.

## Implementer checklist

Read `AGENTS.md`, `CONTRIBUTING.md` and the `justfile` first. Where they and this list differ, they win.

- [ ] At the start of each pull request, run `just free-disk --delete` (AGENTS.md, Disk), and build with `CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=line-tables-only`.
- [ ] Work in a Reef workspace, never in the root checkout: `reef ws create --new-on main --purpose "#515 overlap reads"` for PR 1, and a new one on the new `main` for PR 2 (`"#515 overlaps in the inbox"`). Work in the path it prints. The jj CLI does not run inside a Reef workspace; `reef status` and `reef diff` do.
- [ ] Before you bump the revision, read `API_REVISION` and the last `API_DIGESTS` entry on `main`, take 70 (or the next free), and append exactly one entry.
- [ ] Make one jj change per step of "Order of work". Describe each with `reef describe -m "…"` and a `Signed-off-by: Your Name <email>` trailer, then start the next with `reef ws move <workspace> --new-on @`.
- [ ] PR 2's step 0, before any web code: record the JavaScript bytes on `main` and on the head in the PR, within 2 KiB.
- [ ] Before every push, run `just doc` and `just preflight` (and `buf format -w` if `buf` is installed). For PR 2 also run `just web-check` and the bundle line.
- [ ] After a push, start a new change before any further edit, so the pushed commit is never rewritten under its pull request.
- [ ] Publish with `reef publish`, which prints the pull-request command in `next`. Never push to `main`.
- [ ] Open each pull request with `.github/PULL_REQUEST_TEMPLATE.md`'s sections: Ticket (#515, PR n of 2, a link to this brief), What changed and why, the Checklist, and Authorship. PR 1: `overlap_cost` before and after. PR 2: the bundle bytes, and a screenshot of the inbox with a pair row at 1280 px, light and dark.
- [ ] Run the thermo-nuclear review round on each pushed head (AGENTS.md, Review) and answer its findings in the pull request.
- [ ] Do not touch: `overlap::find`'s candidate, landed-path and landed-line rules beyond the landed `@` rule; `GetWorkspaceMap`'s response shape; the map page; the raise ledger and `raises.rs`; `MarkInboxSeen`; `web/rules.rs`; `remote/rules.rs`; `inbox/held.ts`; the presence hub; the `tools/list` bound; the bundle budget.
- [ ] Never point a scratch daemon or scratch command at the real repository. Pass `--repo` to every scratch command, and kill only the daemons you started.
