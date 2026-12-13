# Issues #478 and #480: one-use web touches for undo and revert, and the undo's dry run

Phase 3 · Size L, two pull requests, each mergeable alone: **PR 1** (#478), M at its top end, branch `issue-478-one-use-touches`; **PR 2** (#480), small M, branch `issue-480-undo-dry-run` · Slots: API revision 73 (and the next free one for the second PR to merge), migration `0052_web_touches.sql` (the challenge table and the landings index; schema 42 or the next free count), ADR 0118, threat rows S-412 to S-415 (S-416 unused) · Fixes: #478; #480's dry run, hand-reverted hint, doc example and two of its comment's items, with the rest filed as follow-ups · Builds on: R3.43 (passkeys, `verify_assertion`), #346 (the per-run origin, ADR 0094), R3.47 (web undo and revert, ADR 0107), R3.26 (undo scope, ADR 0110), R3.40 PR 2 (`PageOrigin`, the device table, ADR 0095) · Interacts with: the brief that holds API revision 72 and migration `0051` (slots only)

## Context

R3.47 PR 1 (#470) lets a person undo an operation from the web UI's activity pane with one passkey touch; PR 2 (#475) lets them make and propose a revert of a landing the same way. Both touches sign a challenge the page derives from the request: the repository and the operation for an undo, the repository, destination, head and commits for a revert. Nothing in the challenge comes from the daemon.

#478 says what that leaves open: a touch made but never sent stays valid until the passkey is next used, and for a synced passkey (sign count always 0) the daemon remembers spent approvals in memory only, so after a restart a captured touch can be used once more (S-349, S-355). Its direction: a short-lived, single-use, daemon-issued nonce covered by the challenge, its use recorded durably.

#480 lists follow-ups from the reviews of #470 and #475. The main one: the pane cannot know that an undo will be refused for taking a landing back until the person has touched, so a person spends a touch to learn it. It asks for an unsigned dry run so the pane can hide Undo first.

R3.40 PR 2 (#521, ADR 0095 decisions 8 to 13) lets a paired phone decide after a passkey verified it, and refuses undo and revert on a device "until #478" (`crates/reef-daemon/src/remote/rules.rs:161-170`). Decision 3 below says whether this ticket lifts that.

### What was verified while writing this ticket

Reef at `c44287b7` (API revision 71, `crates/reef-api/src/lib.rs:49`, its last digest R3.29's at `:277`; 40 migration files, the last `0050_remote_passkeys.sql`, `SCHEMA_VERSION = MIGRATIONS.len()` at `reef-daemon/src/db/mod.rs:275`; ADR 0116 the latest; threat rows to S-406). Paths are under `crates/` unless they start with `docs/` or `web/`.

**A spike, run and removed again** (the workspace has no changes). A test added to `reef-daemon/tests/passkeys.rs` with that file's helpers (`fixture`, `ui`, `register`, `described`, `assertion`, `web_undo`), a synced passkey (`set_sign_count(None)`), and `TestDaemon::stop_keeping` then `StoppedDaemon::start` for the restart:

```text
SPIKE same run, other session: ok=true
SPIKE origin before=http://776782f16a2562aa.reef.localhost:49769 after=http://0850d4b5060b3ea7.reef.localhost:49773
SPIKE after restart: reason=PASSKEY_ASSERTION_INVALID check=origin message=the passkey's origin check failed: the assertion ran at "http://776782f16a2562aa.reef.localhost:49769", not this page's "http://0850d4b5060b3ea7.reef.localhost:49773"
```

So, at `c44287b7`:

- **A touch made on one page and sent from another web session of the same run undoes.** Nothing binds a touch to the session or to a time.
- **The restart replay in S-349 and S-355 is already refused, by the origin.** Each run of the daemon serves the web UI at a name of its own, `http://<16 random hex>.reef.localhost:<port>`, drawn once at bind (`reef-daemon/src/web/mod.rs:453-457`, held in a `OnceLock` at `:243-246`), and `verify_assertion` compares the assertion's origin with the page's byte for byte (`identity/passkeys.rs:862-870`). ADR 0094 decision 2 did this for #346 after R3.47 was briefed. S-349's sentence "A daemon restart forgets them, and then a captured synced touch can undo its operation once more" and S-355's "After a restart a captured synced touch can make one more proposed change" are wrong for the local web UI. They would be true on a paired device, whose origin (`[remote] origin`) is stable across restarts; that is one more reason device undo stays refused until a nonce exists.

Read in the code:

- **How the page builds the touch.** `runUndo` (`web/src/views/undo-logic.ts:112-138`) reads `listPasskeys`, keeps this page's (`atThisPage`), and asserts over `undoChallenge(operation.repoId, operation.id)` (`web/src/sign/key.ts:88-91`); then calls `undoOperation({ repo, operationId, presence })`. `runRevert` (`web/src/views/revert-logic.ts:127-153`) does the same with `revertChallenge(repo, destination, head, commits)` (`sign/key.ts:93-111`). One round trip (`listPasskeys`) already happens before the prompt.
- **How the challenge binds.** `undo_challenge` is SHA-256 of the PAE of `application/vnd.reef-vcs.undo` and `undo\n<repo>\n<operation>\n`; `revert_challenge` of `application/vnd.reef-vcs.revert` and `revert\n<repo>\n<destination>\n<head>\n` then each commit and `\n` (`reef-evidence/src/webauthn/mod.rs:57-60`, `:581-615`). The shared fixture checks the page's copies against Rust's (`reef-evidence/tests/web_signer.rs:125-126`, `:232`; `web/src/sign/sign.test.ts:131-138`).
- **How the daemon checks it.** `UndoOperation` (`service/operations.rs:682-828`) resolves the operation to its full id, runs R3.26's scope check, then for a web channel calls `Identities::verify_undo` (`:737-751`). `RevertChange` (`service/revert.rs:129-240`) runs its whole read first (`read`, `:34-102`: every refusal but a race), then `verify_revert` (`:148-160`). Both go to `Identities::presence` (`identity/passkeys.rs:712-772`): the default person, the local page (`PageOrigin::local`), `verify_assertion` (`:832-891`: a live passkey at the page's RP ID, the pure checks, the exact origin, a sign count above the last unless both are 0).
- **Where spent approvals are remembered.** For a passkey whose stored count is 0, `presence` hashes the passkey id and the challenge and inserts it in `Spent` (`identity/passkeys.rs:91-93`, `:126-157`), in memory, the newest 4,096. `unspend` gives it back when the write is refused before it writes (`operations.rs:769-771`, `:793-795`; `revert.rs:189-195`). Because the challenge is derived, the same operation always has the same challenge: a synced passkey undoes an operation from the web once per run, and "undoing it again, after its undo was undone, is the terminal's" (ADR 0107; `docs/explain.md:105`).
- **The daemon's own one-use challenges, the pattern to reuse.** Registration: 32 random bytes in a map, single use, 5 minutes, bound to the session that started it, expired ones dropped at each start, at most 64 (`identity/passkeys.rs:199-258`, `Starter` at `:101-107`). Device verification: 32 random bytes per token, 2 minutes, "taken either way, so a guess spends it", the response carrying `assertion_challenge`, `rp_id` and `credential_ids` (`remote/tokens.rs:532-574`; `service/identity.rs:1319-1415`; `web/src/verify-device.ts:13-21`). Sign-off approvals: an approval drawn by the daemon, in memory, "a restart drops them" (`identity/approvals.rs:1-19`). Device verification and approvals already run a round trip before `navigator.credentials.get` on the real iPhone (R3.40's entry gate), so WebKit's user-activation rules allow it.
- **The page and RP ID.** `PageOrigin { origin, rp_id }` (`identity/passkeys.rs:44-79`); `page_of(channel, local_origin, method)` gives the starter and page for a web session or a device (`:304-325`); `Channel::Device` carries the token and its origin (`identity/issue.rs:141-174`).
- **The device refusal.** `DEVICE` rows `UndoOperation` and `RevertChange` are `DeviceRule::Refused` with the comment "until their touches have a daemon-issued nonce (#478)" (`remote/rules.rs:161-170`); the pages show `DEVICE_READS` (`web/src/views/UndoSection.tsx:140`, `RevertSection.tsx:81`). R3.40 PR 2's decision 2 refused them for three reasons: the activity and landed panes are not laid out for a phone, the touches had no nonce, and an undo can rebase other changes (R3.26).
- **Where the undo's refusals are made.** `UndoOperation` refuses comments (`operations.rs:251-258`), lifecycle undos in `lifecycle::undo_inner`'s per-row loop (`lifecycle/mod.rs:1686-1777`: observed and landing transitions, a later transition on the change, a restore to `queued`), and view undos in the write's plan (`workspace/rewrite.rs:806-826`, `undo::plan_revert`) and again in `Repo::revert_operation` (`reef-lib/src/jj/undo.rs:698-712`: `load_revertible` with `undoable` at `:234`, `refuse_landed` at `:564-630`, then `moved_since` at `:431`, which `plan_revert` does not call). `undo_landings` (`db/landings.rs:664-694`) is read twice per undo (`rewrite.rs:357`, `:1097`).
- **The pane today.** `undoRefusal` hides Undo for kinds the daemon never undoes (`undo-logic.ts:52-74`); a refusal for a landing is learned only from the undo's error (`landedRefusal`, `:76-86`, "Only the daemon knows the landing destinations"), after the touch; so is `OPERATION_SUPERSEDED` (`UndoSection.tsx:196-221`).
- **The hand-reverted case.** `refuse_landed` collects heads from every side of the protected bookmarks, then each recorded landed head (`undo.rs:519-552`); when only a recorded head holds the commit (the bookmark was moved back, or the commit abandoned, after it landed), the error still says "which landed on {bookmark}" and the advice is "Land a change that reverses what landed on {bookmark} instead." (`reef-daemon/src/error.rs:548-559`, `:1001-1003`), which is wrong: nothing on the bookmark is left to revert.
- **Revert's reads.** `read` calls `landed_landing_of` and `landed_by_operation` per commit (`revert.rs:75-92`, `db/landings.rs:587-624`); `landed_by_operation` filters `landings` by `operation_id`, which no index covers (`db/migrations/0013_landings.sql:22-23` index `(repo_id, created_at, id)` and queued rows only).
- **Files near the limit.** `identity/passkeys.rs` is 976 lines; new state goes in a new module.

## Root cause

The undo and revert challenges are functions of the request alone. The daemon cannot tell a touch made a minute ago for this page from one made an hour ago for another, so it cannot refuse a touch that was made and not sent, or sent by another session. For synced passkeys it patched replay with a memory of spent approvals, which cannot tell a replay from a person undoing the same operation again. The restart half of #478 was closed by #346's per-run origin. Separately, the pane learns most of the undo's refusals only from the undo itself, which runs after the touch.

## Decisions (taken 2026-12-12)

The user decided all three on 2026-12-12: decision 1 against the recommendation (the durable table, option (b)), decisions 2 and 3 as recommended. The options not taken stay as the record; the rest of the brief follows the decisions.

1. **Where does single use live?** *Decided (option (b), against the recommendation):* **a durable table of issued challenges**: each start writes a row (the challenge's digest, its starter, its page's origin and RP ID, the identity, what it approves, when it was issued, when it expires, when it was spent), and a write takes it with one `UPDATE … SET spent_at = ? WHERE digest = ? AND spent_at IS NULL AND expires_at > ?`; rows are swept an hour after they expire and capped per starter and in all ("The store" below). `Spent` and `unspend` are deleted. *What the record adds:* on the local page a touch made before a restart is still refused after it by the per-run origin (ADR 0094) and by its ended session, durable or not; the table matters for a stable origin (a paired device, once decision 3 is lifted) and as defence in depth, since what was issued and what was spent outlive the process. *Options not taken:* (a) **in memory**, the recommendation: the issued record in a map, as registrations, device verification and approvals keep theirs; no migration and no write per touch, and a restart drops every pending challenge, which only refuses; rejected because the record of what was issued and used dies with the process, which a stable origin would make matter, and the user wants it to outlive the process; (c) **derived challenges kept, `Spent` made durable**: closes nothing the origin does not already close, and leaves freshness and session binding open.
2. **When does the pane learn an undo's refusal?** *Decided (as recommended):* (a) **a dry run when the pane opens**: a READ RPC, `OperationService.PlanUndo`, runs every refusal `UndoOperation` makes before it writes and returns the refusal as data; the pane hides Undo and says why, before any click. `StartUndo` (PR 1) runs the same plan again at the click. *Why:* #480 asks to hide Undo first; the plan is the work an undo already does before writing, a few milliseconds at today's landing counts. *Options:* (b) **at the click only**: `StartUndo` runs the plan and refuses before issuing a challenge; no new READ, but Undo shows until clicked and a click can answer "not undone"; (c) **a `plan_undo` flag on `GetOperation`**: no new RPC, but the pane caches `GetOperation` answers (`OperationDetail.tsx:34`), so the plan would go stale with the cache.
3. **Does this ticket lift the device refusal for undo and revert?** *Decided (as recommended):* (a) **no**: both stay `DeviceRule::Refused`, the comment names ADR 0095's remaining reasons instead of #478, and the challenge store records the page (origin and RP ID) and the device token as a starter, so lifting later is two device rows, the handlers' `page_of`, and the phone layout. *Why:* the nonce removes one of the three reasons R3.40 PR 2 gave; the panes are still not laid out for a phone, and an undo still rebases others' changes. *Options:* (b) **lift both**: `DeviceRule::Assertion` rows, the device's person and page in `presence`, R3.26's scope reading a device as a person, the activity and landed panes at 375 px, and R3.40's test 28 changed: L, a third pull request; (c) **lift revert only**: a revert only proposes and lands only on a pinned touch on its own commit (S-354), so the risk is smaller; still needs the landed pane at phone width.

Every other call is in "Choices this brief made".

## PR 1: one-use touches (#478)

### The challenge (`reef-evidence/src/webauthn/mod.rs`)

The payload types stay. Each payload gains the daemon's challenge as its second line, base64url without padding, as `device_verification_payload` does (`:563-569`):

- `undo_payload(nonce: &[u8; 32], repo, operation)` = `undo\n<nonce>\n<repo>\n<operation>\n`; `undo_challenge(nonce, repo, operation)`.
- `revert_payload(nonce, repo, destination, head, commits)` = `revert\n<nonce>\n<repo>\n<destination>\n<head>\n` then each commit and `\n`; `revert_challenge(...)`.

A payload of the old form has one line fewer, so no old touch matches a new challenge. The origin and RP ID stay out of the payload: `clientDataJSON` signs the origin and `authenticatorData` the RP ID hash, and the daemon checks both against the page (ADR 0094's "the origin in the challenge … a copy that could disagree"). `web_signer.rs`'s fixture gains `inputs.nonce` and recomputes `undoChallenge` and `revertChallenge`; `challenges_are_the_derived_ones` checks them. The page no longer derives either (below), so `web/src/sign/key.ts` loses `undoChallenge` and `revertChallenge`, and `sign.test.ts` loses their two checks.

### The store (`reef-daemon/src/db/touches.rs` and `identity/touches.rs`, new; decision 1)

The challenges live in the daemon's database, table `web_touches` (migration 0052, below). The challenge itself is never stored, only its SHA-256, so a reader of `reef.sqlite3` or a backup cannot send one.

```rust
// identity/touches.rs
/// How long a web undo's or revert's challenge is accepted (#478).
pub const TOUCH_LIFETIME: Duration = Duration::from_mins(2);
/// Unspent, unexpired challenges per starter; a start past it deletes that starter's oldest.
pub const MAX_PENDING_PER_STARTER: usize = 8;
/// Unspent, unexpired challenges in all; a start past it deletes the oldest of them.
pub const MAX_PENDING: usize = 256;
/// Rows in all, spent and expired ones included; a start past it deletes the oldest rows.
pub const MAX_ROWS: usize = 1_024;
/// How long a row is kept after it expires, so a late try reads "expired", not "unknown".
pub const KEEP_EXPIRED: Duration = Duration::from_hours(1);

/// What a touch approves, as the daemon resolved it when it issued the challenge;
/// stored as JSON (`{"undo":{…}}`, `{"revert":{…}}`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Approves {
    Undo { repo: String, operation: String },
    Revert { repo: String, destination: String, head: String, commits: Vec<String> },
}

/// A challenge taken for a write: what `presence` checks the assertion against.
pub(crate) struct Taken { pub nonce: [u8; 32], pub page: PageOrigin, pub identity_id: String, pub approves: Approves }

pub(crate) enum StaleTouch { Unknown, Spent, Expired, OtherPage }

// db/touches.rs
pub struct TouchRow { pub digest: [u8; 32], pub repo_id: RepoId, pub starter: String, pub origin: String,
    pub rp_id: String, pub identity_id: String, pub approves: String,
    pub issued_at: Timestamp, pub expires_at: Timestamp, pub spent_at: Option<Timestamp> }
pub enum Took { Taken(TouchRow), Spent, Expired, Unknown }
impl Db {
    /// One transaction: the sweep, the caps, then the insert.
    pub fn start_touch(&self, row: &TouchRow, now: Timestamp) -> Result<(), DbError>;
    /// The one UPDATE that may use a challenge, then, when it matched nothing, a read of why.
    pub fn take_touch(&self, digest: &[u8; 32], now: Timestamp) -> Result<Took, DbError>;
    /// Deletes rows `KEEP_EXPIRED` past their expiry; at the daemon's start and in each start_touch.
    pub fn sweep_touches(&self, now: Timestamp) -> Result<usize, DbError>;
}
```

- **Start.** `Identities` draws 32 bytes with `rand::rng().fill`, and `start_touch` runs, in one transaction: the sweep (`DELETE … WHERE expires_at < now − KEEP_EXPIRED`); delete the starter's oldest unspent, unexpired rows until 7 remain; delete the oldest unspent, unexpired rows until 255 remain; delete the oldest rows (spent or expired first, then by `issued_at`) until 1,023 remain; insert. `starter` is `web:<session>` or `device:<token id>`; `origin` and `rp_id` are the page's `PageOrigin`; `repo_id` keys the row by repository (ADR 0003).
- **Take.** `take_touch` runs `UPDATE web_touches SET spent_at = ?now WHERE digest = ?d AND spent_at IS NULL AND expires_at > ?now RETURNING …`. That statement alone decides single use: two concurrent takes of one challenge cannot both match. When it matches nothing, one `SELECT spent_at, expires_at` says why (`Spent`, `Expired`, or `Unknown` for no row). `Identities` then compares the row's starter and page with the caller's; a mismatch is `OtherPage`, and the row stays spent: a challenge is taken by the first try, right or wrong, as `take_verification` does (`remote/tokens.rs:547-574`).
- **The caps.** At most 8 unspent, unexpired challenges per starter, 256 in all, and 1,024 rows in all. A start at a cap never fails: it deletes the oldest, and a touch over a deleted challenge reads `Unknown`, so the page starts again and the person touches again. Deleting a row can only refuse a touch, never admit one, because the take needs the row unspent. With the sweep, the table never holds more than 1,024 rows.
- **A restart.** Rows survive it. A challenge issued before a restart and unspent is still taken at most once after it, and a spent one stays spent. On the local page no pre-restart challenge can approve anything after a restart: its web session ended, so the take is `OtherPage`, and the page's origin changed (ADR 0094), so the assertion would fail `origin` too. The record matters for a stable origin, a paired device once decision 3 is lifted, and as defence in depth.
- **The clock.** `issued_at`, `expires_at` and `spent_at` are the daemon's wall clock (`Timestamp::now()`), as every other row's. A clock stepped back lengthens a pending challenge's life by the step; it still needs its own session and page.
- **Repository forget and backups.** `Db::delete_repository` (`db/repositories.rs:174-230`) deletes the repository's rows with the others; backups copy the table whole (ADR 0020).
- `Starter` moves from `passkeys.rs` (`:101-107`) to `identity/touches.rs` as `pub(crate)`, with `as_column()`; registration keeps using it.
- `Passkeys` (`passkeys.rs:117-124`) loses `spent: Mutex<Spent>`; delete `MAX_SPENT_TOUCHES`, `Spent`, `unspend` and `Write::terminal`.
- The test hook `Identities::set_touch_lifetime(Duration)` (`#[doc(hidden)]`, as `set_approval_wait` at `approvals.rs:316`) lets an integration test expire a challenge.

`StaleTouch` maps to `IdentityError::PasskeyInvalid { check: "challenge", … }`: `Unknown` "no undo (revert) was started with this challenge, or a newer start replaced it"; `Spent` "this challenge was used already"; `Expired` "the challenge expired; start again"; `OtherPage` "this challenge was started by another page". A taken challenge whose `approves` differs from what the write resolved is the same check: "this challenge was started for another operation" (or "another revert").

### `Identities` (`identity/passkeys.rs`)

- `start_undo(channel, local_origin, repo, operation) -> Result<StartedTouch, IdentityError>` and `start_revert(channel, local_origin, repo, (destination, head), commits)`: `web_only` (PASSKEY_NEEDS_WEB, PASSKEY_OVER_REMOTE), the default person, the local page, `passkeys_at`; no live passkey there is `PresenceRequired { has_passkey: false, what }`; then `db.start_touch`. `StartedTouch { nonce, expires, assertion_challenge, rp_id, credential_ids }`.
- `verify_undo(channel, local_origin, nonce, repo, operation, assertion)` and `verify_revert(...)`: `presence` takes the challenge (`db.take_touch` over its digest, then the starter and page), compares `approves`, then `verify_assertion` over `undo_challenge(&taken.nonce, …)` at `taken.page` for `taken.identity_id`, and writes the audit line. No `spent` branch, and the return type becomes `Result<PasskeyRow, IdentityError>`.

### API (revision 73, or the next free one)

```proto
// operations.proto, OperationService
// Starts a web undo (#478): a challenge, single use, 2 minutes, for this
// web UI session's page, approving the undo of one operation. Through the
// web UI's listener only. ... Errors: as for GetOperation; FAILED_PRECONDITION
// with reason PASSKEY_REQUIRED (`has_passkey` `false`); PASSKEY_NEEDS_WEB on
// the socket and PASSKEY_OVER_REMOTE through the remote listener.
rpc StartUndo(StartUndoRequest) returns (StartUndoResponse) { option (reef.api.v1.access) = ACCESS_WRITE; }

message StartUndoRequest { string repo = 1; string operation_id = 2; }
message StartUndoResponse {
  bytes challenge = 1;                         // 32 random bytes, single use
  google.protobuf.Timestamp expires_at = 2;    // 2 minutes from now
  bytes assertion_challenge = 3;               // what the passkey signs
  string rp_id = 4;
  repeated bytes credential_ids = 5;           // the person's live passkeys at rp_id
  string operation_id = 6;                     // the full id the challenge approves
}

// UndoOperationRequest
  // The challenge StartUndo returned; required with `presence`, refused without it.
  bytes challenge = 6;

// changes.proto, ChangeService
rpc StartRevert(StartRevertRequest) returns (StartRevertResponse) { option (reef.api.v1.access) = ACCESS_WRITE; }
message StartRevertRequest { string repo = 1; string destination = 2; string expected_destination_commit = 3; repeated string commits = 4; }
message StartRevertResponse { bytes challenge = 1; google.protobuf.Timestamp expires_at = 2; bytes assertion_challenge = 3; string rp_id = 4; repeated bytes credential_ids = 5; string destination = 6; }

// RevertChangeRequest
  bytes challenge = 9;
```

Update the `presence` comments to the new payloads, and `UndoOperation`'s and `RevertChange`'s Errors to `check` `challenge`. `StartRevert`'s errors are every refusal `RevertChange`'s `read` makes, listed as on `RevertChange` (`changes.proto:273-…`, the Errors paragraph). Bump `API_REVISION` and append one `API_DIGESTS` entry: `// #478: StartUndo, StartRevert, UndoOperationRequest.challenge, RevertChangeRequest.challenge.` `just web-gen`.

### Handlers

- **`StartUndo`** (`service/operations.rs`, beside `undo_operation`): `channel_of`, `target(repo, "")`, `operation_entry` (the full id), then `start_undo`. If PR 2 merged first, also run PR 2's plan and return its refusal as the error before issuing.
- **`UndoOperation`**: `check_undo` also refuses a `challenge` that is not 32 bytes. `verify_undo` gets `request.challenge`. Delete `spent` and both `unspend` calls; `refused_before_writing` stays for `records::abandon`.
- **`StartRevert`** (`service/revert.rs`): `channel_of`, `target`, `read(state, &target, &request)` (every refusal but a race, before any challenge), then `start_revert` with `read.destination`, the request's head and commits. A conflicted, empty, stale or off-destination revert is answered here, before the prompt.
- **`RevertChange`**: `check_revert` refuses a challenge that is not 32 bytes; `verify_revert` gets it; delete `spent` and the `unspend` branch.

### Rules

- `web/rules.rs`: `Rule::TouchStart` (`as_str` `"touch_start"`), "a person's one-use challenge for an undo or a revert, for this page; `crate::identity::touches`". `TABLE` gains `StartUndo` and `StartRevert` with it. `check_undo` and `check_revert` add `request.challenge.len() != 32`.
- `web/mod.rs` hints (`:206-211`): `undo`'s and `revert`'s add "over the challenge StartUndo (StartRevert) gave this page"; `touch_start` has none of its own (the handler refuses other channels). `AccessDenied`'s list is unchanged.
- `remote/rules.rs`: `DEVICE` gains both as `Refused`, and the comment at `:161-162` becomes "R3.47: undo and revert stay on the computer (ADR 0095 decision 13): the activity and landed panes are not laid out for a phone, and an undo can rebase other people's changes (R3.26). Their touches are one-use since #478 (ADR 0118), so that reason is gone." `TABLE` gains both as `Rule::WebOnly`.
- `reef-vcs/src/mcp/tools.rs` `NOT_TOOLS`: both, "a web page's one-use passkey challenge; an agent undoes and reverts without a touch". `tools/list` does not change.

### Migration 0052: the challenge table and the landings index

`reef-daemon/src/db/migrations/0052_web_touches.sql` holds both. Both are PR 1's, a slot is one file, and the schema version moves once; splitting them would take a second slot for no gain.

```sql
-- #478: the one-use challenges the daemon issues for a web undo or revert. Only the
-- challenge's SHA-256 is stored. A row is used by the one UPDATE that sets spent_at
-- while it is unspent and unexpired; rows are deleted an hour after they expire, past
-- the caps, or with their repository. Released migrations are never edited.
CREATE TABLE web_touches(digest BLOB NOT NULL PRIMARY KEY,
             repo_id TEXT NOT NULL,
             starter TEXT NOT NULL,          -- web:<session> device:<token id>
             origin TEXT NOT NULL, rp_id TEXT NOT NULL,
             identity_id TEXT NOT NULL,
             approves TEXT NOT NULL,         -- JSON
             issued_at INTEGER NOT NULL, expires_at INTEGER NOT NULL,
             spent_at INTEGER) WITHOUT ROWID;
CREATE INDEX web_touches_pending ON web_touches(starter, issued_at) WHERE spent_at IS NULL;
CREATE INDEX web_touches_by_expiry ON web_touches(expires_at);
-- #480: revert's read counts a landing's group by operation (R3.47), and StartRevert
-- runs that read a second time before the touch.
CREATE INDEX landings_by_operation ON landings(repo_id, operation_id) WHERE operation_id IS NOT NULL;
```

Add it to `MIGRATIONS` after `0050_remote_passkeys`, the doc comment's slot sentence ("`0052_web_touches` (#478; `0051` is another ticket's slot)"), and both name lists in `db/mod.rs`'s migration tests. `delete_repository` gains `DELETE FROM web_touches WHERE repo_id = ?1`. The daemon's start calls `sweep_touches` once.

### The page

- `runUndo(connection, { operation }, step)`: `step("touching")`; `startUndo({ repo: operation.repoId, operationId: operation.id })`; `assert({ challenge: started.assertionChallenge, rpId: started.rpId, credentialIds: started.credentialIds, timeout })`, with `timeout` the milliseconds until `started.expiresAt`; `step("sending")`; `undoOperation({ repo, operationId: started.operationId, challenge: started.challenge, presence })`. The `listPasskeys` call goes, so the round trip before the prompt stays one. `identity` leaves the facts.
- `runRevert` the same with `startRevert(revertRequest's repo, destination, head, commits)`, then `revertChange(revertRequest(facts, presence, started.challenge))`. A refusal from `StartRevert` (`REVERT_CONFLICTED`, `REVERT_EMPTY`, `EXPECTED_COMMIT_MISMATCH`) reaches the section's existing cases with no prompt shown.
- `sign/passkey.ts` `assert` takes an optional `timeout` and passes it to `publicKey.timeout`.
- `useSigner` still decides "Add a passkey" before the click. A `PASSKEY_REQUIRED` from a start shows the same.
- Test doubles: `web/src/test/oplog-daemon.ts` and `landed-daemon.ts` gain `startUndo` and `startRevert`, each returning a fixed `assertionChallenge` and recording the request.

### Doc fixes from #480's comment (R2-2)

ADR 0107's "the row is never deleted" (Reverting a landing, first bullet) gains "except with its repository (`reef repo forget`)"; the migration comment in `0041_reverts.sql` stays as released.

### What does not change

Sign-off approvals and their challenge; device verification; the web landing's touch (R3.31, #477); `UndoOperation` and `RevertChange` over the socket and the remote listener (no touch, no challenge); R3.26's scope; the revert gate (S-354); the passkey records and sign counts; `verify_assertion`.

## PR 2: the undo's dry run (#480)

### The plan

- **`reef-lib/src/jj/undo.rs`**: `pub async fn check_revert(head: &Arc<ReadonlyRepo>, op_id, with_transitions, landings) -> Result<RevertPlan, UndoError>`: `plan_revert`, then `moved_since` (`Superseded`). It writes nothing. `Repo::revert_operation` keeps its own checks.
- **`UndoError::Landed`** gains `moved_off: bool`: true when only a recorded landed head holds the commit (`landed_heads` returns the index where recorded heads start; the holder's index is at or after it). The reason stays `OPERATION_NOT_UNDOABLE`; metadata gains `moved_off` (`"true"`/`"false"`). The advice for `moved_off`: "{bookmark} no longer holds commit {12 hex}: it was moved back, or the commit abandoned, after it landed, and Reef never undoes a landed commit. Make the change again in a workspace, or revert the operation with jj outside Reef." The message: "…it would take back commit {commit}, which landed on {bookmark} and was later taken off it by hand…".
- **`lifecycle`**: move `undo_inner`'s per-row loop (`lifecycle/mod.rs:1686-1777`) into `fn plan_rows(state, repo, op_id, caller, actor) -> Result<Vec<Planned>, LifecycleError>`, called by `undo_inner` and by the plan. No behavior change.
- **`service/operations.rs`**: `async fn plan_undo(state, target, entry, caller) -> Result<(), Status>` runs, in the undo's order, the comment refusal, R3.26's scope, `plan_rows` for a lifecycle operation, and `check_revert` with `undo_landings` for a view undo (both for a lifecycle operation that changed the view). `UndoOperation` keeps its own path; `StartUndo` calls `plan_undo` if PR 1 merged first (whichever merges second wires it).

Not in the plan: a failed snapshot (`SNAPSHOT_FAILED`) and more than 256 dependents (`OPERATION_NOT_UNDOABLE` after the merge). The undo still makes those.

### API (the next free revision after PR 1's, or 73 if PR 2 merges first)

```proto
// OperationService
// What UndoOperation would refuse for this caller before it writes (#480),
// as data: the dry run the web UI's activity pane reads before it offers
// Undo. Writes nothing and takes no touch. Not judged: a workspace snapshot
// failing, and more than 256 dependents. Errors: as for GetOperation.
rpc PlanUndo(PlanUndoRequest) returns (PlanUndoResponse) {
  option (reef.api.v1.access) = ACCESS_READ;
  option idempotency_level = NO_SIDE_EFFECTS;
}
message PlanUndoRequest { string repo = 1; string operation_id = 2; }
message PlanUndoResponse {
  string operation_id = 1;   // the full id
  // Unset when the undo would be tried. Otherwise the refusal UndoOperation
  // returns: reason OPERATION_NOT_UNDOABLE (with `bookmark`, `commit_id`,
  // `moved_off` for a landing), OPERATION_SUPERSEDED, OPERATION_NOT_IN_HISTORY
  // or OPERATION_NOT_OWNED, with its metadata, message chain and hint.
  ErrorDetail refusal = 2;
}
```

`operations.proto` imports `error.proto`. Append one digest: `// #480: PlanUndo, PlanUndoRequest, PlanUndoResponse.` `NOT_TOOLS` gains it ("the web UI's dry run; an agent's undo returns the same refusal").

### The pane

`UndoSection.tsx` reads `planUndo({ repo: operation.repoId, operationId: operation.id })` on mount, after the cases that need no read (`undoRefusal`, device, no passkey support, no passkey), one call, aborted on unmount (the pane is keyed by the operation).

| Plan | Shows |
| --- | --- |
| reading | the idle sentence, no button |
| `refusal` unset | as today: the sentence and **Undo with a passkey** |
| `OPERATION_NOT_UNDOABLE` with `bookmark` | `Not undone from here: ` and `landedRefusal`'s words, no button |
| the same, `moved_off` `"true"` | `Not undone from here: {bookmark} no longer holds what this operation made: it was moved back or abandoned by hand after it landed, and a landing is never undone. Make the change again in a workspace.` |
| `OPERATION_SUPERSEDED` | `Later operations changed what it did. Undo them first, newest first:` and `<Later>`, no button |
| any other refusal | `Not undone from here: ` and its hint (else its message) |
| the read failed | as `refusal` unset: the undo is still judged when sent |

`landedRefusal` and the superseded branch take a `ReefError` built from `refusal` (`reason`, `metadata`, `hint`), so the same words serve the plan and the undo's own answer.

### Doc example (#480, R3-1)

`jj bookmark set main` outside Reef is refused earlier in a colocated repository, as a git refs change. `docs/landing.md:316`, ADR 0107 (the refusals paragraph), S-348 and `docs/explain.md` say instead "such as `jj bookmark set main` in a repository that is not colocated with git".

## Triage of #480

| Item | Where | Why |
| --- | --- | --- |
| Dry run before the touch (R3-3) | PR 2 | The issue's main ask; decision 2 |
| Hint for a hand-reverted landing | PR 2 | One field on an existing error, its advice and the pane's words |
| Doc example (R3-1) | PR 2 | Prose |
| No index on `landings(repo_id, operation_id)` (R4-5, comment) | PR 1, migration 0052 (with the challenge table) | `StartRevert` doubles revert's read |
| `reverts` rows deleted with their repository (R2-2, comment) | PR 1, ADR 0107 text | Prose; the migration stays as released |
| Failed rebuild leaves the revert button after a dismissed prompt (comment) | Partly PR 1 | A stale head is now refused by `StartRevert` before any prompt; the stale button itself is a model refresh issue, filed |
| Over-refusals accepted in 10-L2 (`main@origin` tracked, a fresh `main`, a sideways move) | Follow-up | Narrowing `refuse_landed` loosens a security check (S-348) and needs its own review; the dry run makes these refusals cost no touch |
| Cost of `undo_landings` (R3-2) | Follow-up, measured in PR 2 | About 60 ms per read at 80,000 landed rows; sub-millisecond at hundreds. PR 2 records PlanUndo's time |
| READY revert sits under "watching" (comment) | Follow-up | The inbox's rules (R3.33), not the touch |
| `reef policy eval` omits the revert gate (comment) | Follow-up | `EvaluatePolicy`'s output |
| Non-revert changes below a revert are held (comment) | Follow-up | The automatic service's stack rule |
| `reef revert`'s ambiguity check misses reverse-hex prefixes (R2-3, comment) | Follow-up | CLI resolution, unrelated to the web |

## Choices this brief made

- **One start RPC per write** (`StartUndo`, `StartRevert`), as `StartPasskeyRegistration` and `StartDeviceVerification` are, not one `IdentityService.StartTouch` with a `oneof`: each start runs its own write's read (the operation's full id; revert's `read`), which lives in its own service.
- **The daemon returns `assertion_challenge`; the page signs it.** As device verification does. The page's derived copies and their fixture checks go.
- **2 minutes**, as approvals and device verification. The page's `timeout` ends the prompt when the challenge expires.
- **Taken at the first try.** A wrong assertion spends the challenge; the person starts again. A refused write (superseded, conflicted) also spends it, so no `unspend`: the next try is a new challenge and a new touch.
- **Bound to the starter and the page.** For a web session today; the device token and the device's `PageOrigin` are recorded the same way for decision 3's later lift.
- **One migration file** for the challenge table and the landings index: both are PR 1's, and a slot is one file.
- **No new error reason.** `PASSKEY_ASSERTION_INVALID` with `check` `challenge`, as `VerifyDevice` answers.

## Deliverables

| PR 1 part | Files | Size |
| --- | --- | --- |
| Payloads with the nonce; fixture | `reef-evidence/src/webauthn/mod.rs`, `tests/web_signer.rs`, `tests/fixtures/web-signer.json` | about 20 + 30 |
| The store: rows, take, sweep and caps; types and mapping; unit tests | `reef-daemon/src/db/touches.rs`, `db/mod.rs`, `identity/touches.rs`, `identity/mod.rs` | about 140 + 110 + 220 |
| `start_undo`, `start_revert`, `presence` with a taken challenge; `Spent` deleted | `identity/passkeys.rs` | about +90, −90 |
| `StartUndo`, `StartRevert`, the writes take `challenge` | `service/operations.rs`, `service/revert.rs` | about 160 |
| API: two RPCs, four messages, two fields, revision, digest | `reef-api` | about 110 |
| Rules, hints, device and remote rows, `NOT_TOOLS` | `web/rules.rs`, `web/mod.rs`, `remote/rules.rs`, `reef-vcs/src/mcp/tools.rs` | about 50 + 40 tests |
| Migration 0052, `delete_repository`, the start's sweep | `db/migrations/`, `db/mod.rs`, `db/repositories.rs`, `daemon.rs` | about 35 + 40 |
| `challenge: Vec::new()` in every `UndoOperationRequest` and `RevertChangeRequest` literal (42 and 18) | tests, `reef-vcs/src/cli/op.rs:266`, `cli/revert.rs:111`, `mcp/tools.rs:1799` | about 60, mechanical |
| Daemon tests | `tests/passkeys.rs`, `tests/devices.rs`, `tests/remote.rs`, `tests/web_ui.rs`, `tests/revert.rs` | about 450 |
| Web: `runUndo`, `runRevert`, `assert`'s timeout, doubles, Vitest | `web/src/` | about 60 − 30 + 220 |
| Playwright | `web/e2e/history.spec.ts` | about 50 |
| ADR 0118, threat rows, docs, CHANGELOG | `docs/`, `CHANGELOG.md` | prose, about 150 |

| PR 2 part | Files | Size |
| --- | --- | --- |
| `check_revert`, `Landed.moved_off`; tests | `reef-lib/src/jj/undo.rs`, `reef-lib/tests/jj_writes.rs` | about 50 + 120 |
| `plan_rows` extracted | `reef-daemon/src/lifecycle/mod.rs` | about 40 moved |
| `plan_undo`, `PlanUndo`, the advice and metadata | `service/operations.rs`, `error.rs` | about 140 |
| API: one RPC, two messages, revision, digest; `NOT_TOOLS` | `reef-api`, `mcp/tools.rs` | about 40 |
| Daemon tests | `tests/landed_history.rs`, `tests/undo_scope.rs` | about 250 |
| The pane, words, doubles, Vitest | `web/src/views/` | about 90 + 200 |
| Playwright | `web/e2e/history.spec.ts` | about 30 |
| ADR 0107 section, threat row, docs, CHANGELOG | `docs/`, `CHANGELOG.md` | prose, about 60 |

About 1,950 lines with tests for PR 1 and 950 for PR 2. Neither imports the other's code: PR 2's plan does not need the challenge, and PR 1's start does not need the plan. Both edit `service/operations.rs`, `undo-logic.ts`, `UndoSection.tsx`, `operations.proto` and `API_DIGESTS`; the second to merge rebases, takes the next revision and wires `plan_undo` into `StartUndo`.

## Order of work

PR 1, each step one jj change, green:

1. `test(daemon)`: tests 1 to 4 below, which fail to compile on `main` (no `StartUndo`). Commit them with step 5, not alone.
2. `feat(evidence)`: payloads with the nonce; fixture; test 13.
3. `feat(db)`: migration 0052 (the table and the index), `db/touches.rs`, `delete_repository`, the start's sweep; tests 11 and 14.
4. `feat(api)`: RPCs, fields, revision, digest; `just web-gen`; literals.
5. `feat(daemon)`: `identity/touches.rs`, `Identities`, handlers, rules, rows, `NOT_TOOLS`; `Spent` deleted; tests 1 to 12.
6. `feat(web)`: `runUndo`, `runRevert`, `assert`'s timeout; key.ts; tests 15 to 18. Measure the bundle.
7. `test(web)`: test 19.
8. `docs`: ADR 0118, threat rows, docs, CHANGELOG.

PR 2:

1. `feat(lib)`: `check_revert`, `moved_off`; tests 20, 21.
2. `refactor(daemon)`: `plan_rows`; the full `lifecycle` and `undo_scope` suites pass unchanged.
3. `feat(api)` and `feat(daemon)`: `PlanUndo`, advice; tests 22 to 25.
4. `feat(web)`: the pane; tests 26 to 28.
5. `test(web)`: test 29.
6. `docs`.

## Tests

### PR 1, Rust

In `reef-daemon/tests/passkeys.rs` unless named otherwise; `web_undo` and `web_revert` gain `challenge`, and a helper `start_undo(page, repo, op) -> StartUndoResponse` (and `start_revert`) replaces the derived `revert_challenge` helper at `:3826`.

1. **`a_touch_replayed_after_a_restart_is_refused`**: a synced passkey; operation X undone with start A (sent), operation Y started with B and touched (not sent); `stop_keeping` and `start`. The `web_touches` rows survive (read through `daemon.handle.state().db`): A spent, B unspent. A new session sends A's challenge and touch: `check` `challenge`, "used already". It sends B's: `check` `challenge`, "started by another page" (the take runs before the assertion is read, so not `origin`), and B's row is now spent. The operation log's head is unchanged. Then a new start and touch undo Y.
2. **`a_touch_is_good_once_for_its_own_start`**: start A for operation X, touch, then: the touch with A's challenge for operation Y is `challenge` ("another operation") and spends A; A again for X is `challenge` ("used already"). Start B for X, touch, send: undone. B again: `challenge`. With `set_touch_lifetime(Duration::ZERO)`, a fresh start's touch is `challenge` ("expired").
3. **`a_challenge_is_used_by_the_page_that_started_it`**: session P starts and touches; session Q sends P's challenge and touch: `challenge` ("another page"), nothing written; P's challenge is spent too.
4. **`a_phone_passkeys_touch_does_not_undo_on_the_computer`** (with `remote_on` and the phone helpers at `:4661`): the person has a local and a phone passkey; a local `StartUndo` lists only the local credential and `rp_id` `reef.localhost`; an assertion by the phone's passkey at the phone's origin over the local `assertion_challenge` is `check` `rp`; a device's `StartUndo` and `StartRevert` are `REMOTE_ACCESS_DENIED` at the gate.
5. **`two_sends_of_one_touch_undo_once`**: the same request sent twice concurrently: one `Ok`, one `challenge`.
6. **`a_synced_passkey_undoes_an_operation_again`** (replaces `a_synced_passkeys_touch_undoes_once`): undo, redo on the socket, a new start and touch undo it again; the first touch with its challenge is `challenge`.
7. **`a_refused_undo_spends_its_challenge`** (replaces `a_refused_undo_leaves_a_synced_passkeys_approval`): a superseded undo is `OPERATION_SUPERSEDED`; its challenge again is `challenge`; after the later work is undone, a new start undoes it.
8. **`a_web_undo_takes_a_passkey_touch`** (existing, updated): no challenge and a 31-byte one are `WEB_ACCESS_DENIED` rule `undo`; `presence` and `challenge` on the socket are `PASSKEY_NEEDS_WEB`; `StartUndo` on the socket is `PASSKEY_NEEDS_WEB`, through a write token `PASSKEY_OVER_REMOTE`; by an identity with no passkey `PASSKEY_REQUIRED`.
9. **`a_web_revert_takes_a_touch`** (existing, updated) and **`a_revert_touch_is_spent_once`** (replaces `a_synced_passkeys_revert_touch_reverts_once`): a challenge for one head is `challenge` for another head's request; the one-use and restart cases as tests 1 and 2.
10. **`revert::start_revert_refuses_before_the_touch`** (`tests/revert.rs`): `StartRevert` through the page answers `REVERT_CONFLICTED` (paths), `REVERT_EMPTY` and `EXPECTED_COMMIT_MISMATCH` exactly as `RevertChange` does, and issues no challenge.
11. **The store, unit.** In `db/touches.rs`, on a database file reopened with `Db::open` where a test says so: `a_challenge_issued_before_a_reopen_is_taken_once_after_it` (start, reopen, take: `Taken`; take again: `Spent`); `a_spent_challenge_stays_spent_after_a_reopen`; `an_expired_challenge_is_refused` (`expires_at` at `now`: `Expired`, and the row unspent); `two_takes_of_one_challenge_spend_it_once` (two threads on two connections: one `Taken`, one `Spent`); `the_caps_bound_the_table` (a ninth start of one starter deletes its oldest pending row and keeps others'; a 257th pending start deletes the oldest pending; 1,100 starts with takes leave at most 1,024 rows; a deleted challenge's take is `Unknown`); `the_sweep_deletes_an_hour_past_expiry` (rows expired 61 minutes ago go, 59 minutes ago stay, at a start and at `sweep_touches`); `a_forgotten_repository_keeps_no_touches`. In `identity/touches.rs`: `a_touch_is_taken_only_at_its_own_page` (a challenge started at `PageOrigin::local(…)` is `OtherPage` when taken at `PageOrigin::device("https://phone.example.net")`, and one started by `Starter::Web("a")` when taken by `Starter::Web("b")`; both rows are spent after); `approves_round_trips_as_json`.
12. **Rules**: `web::rules::tests::web_undos_carry_a_touch_and_no_workspace` and `web_reverts_are_a_persons_proposed_with_a_touch_at_a_head` add the challenge's length; `tests/web_ui.rs` `WEB_WRITES` has 18 rows; `remote::rules::tests` lists `StartUndo` and `StartRevert` as refused to a device; `remote::a_device_reads` passes; the `NOT_TOOLS` test passes.
13. **`web_signer::challenges_are_the_derived_ones`** (`reef-evidence/tests/web_signer.rs`): the fixture's `undoChallenge` and `revertChallenge` with `inputs.nonce`; an old-form payload's challenge differs.
14. **`db::tests::migrations_are_recorded_by_name`** and `a_version_one_database_gains_the_base_cache` name `0052_web_touches`; **`db::landings::tests::a_group_count_uses_its_index`**: `EXPLAIN QUERY PLAN` of `landed_by_operation`'s query names `landings_by_operation`.

### PR 1, web

15. `views/undo-logic.test.ts`, "an undo starts, then signs the daemon's challenge": `runUndo` calls `startUndo` once, asserts over its `assertionChallenge` at its `rpId` with its `credentialIds`, then `undoOperation` with its `challenge` and `operationId`; no `listPasskeys`.
16. `views/undo.test.tsx`, "undo with a touch" (updated): the authenticator's challenge equals the double's `assertionChallenge`; "no passkey at the start": a `PASSKEY_REQUIRED` from `startUndo` shows "Add a passkey" and the authenticator is not called.
17. `views/revert.test.tsx`: "a conflicted revert is answered before the touch": `startRevert` answers `REVERT_CONFLICTED`; the paths show and the authenticator is not called; "a touch and one call" (updated) sends `challenge`.
18. `sign/sign.test.ts`: the undo and revert checks are removed with their functions; the rest pass.

### PR 1, Playwright

19. `web/e2e/history.spec.ts`, Chromium (`Authenticator` from `e2e/passkey.ts`): in "undo from the activity feed with a passkey", read the credential's `signCount` with `WebAuthn.getCredentials` before and after each undo: one assertion per undo. Undo `d1`, redo it with `reef undo` from the CLI, undo `d1` again from the page: both succeed (a new challenge each time). In "land a revert from the landed history", the conflicting revert of `One` shows `It no longer reverts cleanly` and `signCount` does not move.

### PR 2, Rust

20. **`jj_writes::check_revert_refuses_what_revert_refuses`** (`reef-lib/tests/jj_writes.rs`, beside `revert_never_moves_a_landed_history`): over the scenes of the existing `revert_*` tests, `check_revert` and `revert_operation` give the same error kind; `check_revert` writes no operation.
21. **`jj_writes::a_landing_taken_back_by_hand_is_moved_off`**: a commit lands (recorded head), `main` is moved back; undoing the operation that made it is `Landed { moved_off: true }`; with `main` still on it, `moved_off: false`.
22. **`landed_history::plan_undo_says_what_undo_refuses`** (`tests/landed_history.rs`): for an operation under a landing (`OPERATION_NOT_UNDOABLE`, `bookmark` `main`), a superseded one, a lifecycle transition with cause `landing`, a comment and an undoable describe, `PlanUndo`'s `refusal.reason` equals the reason `UndoOperation` returns, and the undoable one has none.
23. **`landed_history::plan_undo_writes_nothing`**: the operation heads, `undo_records` and transitions are unchanged after each plan.
24. **`undo_scope::plan_undo_judges_the_caller`** (`tests/undo_scope.rs`): an agent's plan of another workspace's operation is `OPERATION_NOT_OWNED`; a person's and the web page's are not.
25. **`error::tests::a_moved_off_landing_says_so`**: the advice names the bookmark and says it moved; the metadata has `moved_off` `true`.

### PR 2, web and Playwright

26. `views/undo.test.tsx`, "the plan hides Undo for a landing": `planUndo` answers `OPERATION_NOT_UNDOABLE` with `bookmark` `main`; the pane says `Not undone from here: It would take back what landed on main…`, has no button, and the authenticator is never called. "moved off" shows its sentence.
27. `views/undo.test.tsx`, "later work is listed before any touch": `OPERATION_SUPERSEDED` from the plan lists the later operations and shows no button; "a failed plan offers Undo": the button shows.
28. `views/undo-logic.test.ts`: `planWords` per row of the pane's table.
29. `web/e2e/history.spec.ts`, Chromium: land `Parse the config` with `land`; find its workspace's `describe` operation with `reef op log --repo <repo> -o json`; open it in the feed: `Not undone from here` with `main`, no Undo button, and the credential's `signCount` unchanged.

Mutations, each must fail a committed test: drop `spent_at IS NULL` from the take's UPDATE (tests 1, 11); drop `expires_at > ?` (test 11); leave a row unspent on a starter mismatch (tests 3, 11); skip the starter comparison (test 3); compare only `repo`, not the operation (test 2); keep `Spent` and drop the challenge from the payload (test 13); return `refusal` unset when `check_revert` refuses (test 22); drop `moved_off` (test 21).

## Threat model rows

New rows, after S-406 (in number order with the parallel ticket's rows):

| ID | Threat | Actor | Severity | Description | Mitigation |
| --- | --- | --- | --- | --- | --- |
| S-412 | A touch made and not sent is used later | A page or process that captured an assertion | Medium | A person's undo or revert touch that never reached the daemon (a dismissed request, a page that kept it) is sent later, when the person no longer means it. | Fixed in #478: the challenge holds 32 bytes the daemon issued for that write (`StartUndo`, `StartRevert`), accepted for 2 minutes, recorded in the daemon's database by its digest (`web_touches`), and taken by one UPDATE that needs it unspent and unexpired, by the first try right or wrong; a restart neither forgets nor revives it. Tests: `passkeys::a_touch_is_good_once_for_its_own_start`, `passkeys::a_touch_replayed_after_a_restart_is_refused`, `passkeys::two_sends_of_one_touch_undo_once`, `db::touches::tests::a_spent_challenge_stays_spent_after_a_reopen`, `db::touches::tests::an_expired_challenge_is_refused`, `db::touches::tests::two_takes_of_one_challenge_spend_it_once` |
| S-413 | A touch sent by another page | A leaked session in the same run, a script that read an assertion | Medium | A touch a person made on one page is sent by another session of the same daemon run, which the origin check does not tell apart. | Fixed in #478: an issued challenge records its web session (or device token) and page (origin and RP ID), and is refused, and spent, when another sends it. Tests: `passkeys::a_challenge_is_used_by_the_page_that_started_it`, `identity::touches::tests::a_touch_is_taken_only_at_its_own_page`, `passkeys::a_phone_passkeys_touch_does_not_undo_on_the_computer`. The page is recorded so that a stable origin (a paired device, once undo is allowed there) is bound too |
| S-414 | The challenge table filled | A leaked session, a page in a loop | Low | Starts in a loop grow `web_touches`, write to the database, and push out a person's pending challenge. | Bounded: 8 unspent challenges per session, 256 in all, and 1,024 rows in all, the oldest deleted by the start that passes a cap; rows go an hour after they expire; every start goes through the web listener's allowlist and a session. A deleted challenge only refuses (the take needs the row unspent); the cost is one refused touch the person makes again. Tests: `db::touches::tests::the_caps_bound_the_table`, `db::touches::tests::the_sweep_deletes_an_hour_past_expiry` |
| S-415 | The undo plan's read cost | Many open panes, a READ token in a loop | Low | Each `PlanUndo` loads the operation's view and its parent's, reads every landed row's destination head, and evaluates a revset over them. | Bounded (#480): one plan per selected operation, aborted when the selection moves, no poll; the same work an undo's own plan does, open to the same READ callers as `GetOperation`. About 60 ms per landings read at 80,000 landed rows (#480, R3-2), a follow-up. Tests: `views/undo.test.tsx` "the plan hides Undo for a landing" (one call) |

S-416 is unused.

Rows to change (keep each row's other text):

- **S-349**: replace the mitigation from "A replay with a counting authenticator…" to the end of "Residual: …a nonce is a follow-up candidate." with: "Since #478 the challenge also holds 32 bytes the daemon issued to this page's session for this operation (`StartUndo`), recorded in its database and used once within 2 minutes, so a touch sent again, sent by another session, or made and not sent is refused (`challenge`) whatever its sign count, and a synced passkey undoes the same operation again with a new touch. A spent challenge stays spent across a restart. On the local page a restart also refuses a captured touch by the page's origin, which changes at every run (ADR 0094), as it did before #478." Tests: add 1, 2, 6; remove `a_synced_passkeys_touch_undoes_once` and `a_refused_undo_leaves_a_synced_passkeys_approval`.
- **S-355**: replace "with a synced passkey the daemon remembers … never a landing." with "a replay is refused as an undo's (S-349): the challenge is one `StartRevert` issued for that destination, head and commits, used once; `StartRevert` also refuses a moved head before the prompt." Tests: add 9, 10.
- **S-348**: after "carrying `presence`", add "over a challenge the daemon issued to that session for that operation (S-349, S-412)"; replace "such as `jj bookmark set main`" with "such as `jj bookmark set main` in a repository not colocated with git" (PR 2).
- **S-350**: add "and the challenge is one the daemon issued to a session of its own page (S-413)".
- **S-353**: after "each commit", add ", and 32 bytes `StartRevert` issued to that session, used once (S-412)".
- **S-403**: replace "R3.47's undo and revert touches ask for and count only local passkeys." with "R3.47's undo and revert touches ask for and count only local passkeys, and their one-use challenge records the page it was issued to (#478, S-413)."

## Documentation

PR 1:

- **ADR 0118 "One-use touches for web undo and revert"** (`docs/adr/0118-one-use-web-touches.md`, a README index row). Amends 0107 (the presence sections: the challenge holds a daemon-issued nonce; the `spent` memory and "the terminal's" consequence are gone; the "a server nonce is a follow-up candidate" consequence is done). Context: #478 and the spike. Decision: decision 1 as taken (the `web_touches` table, its single-use UPDATE, the caps and the sweep), `StartUndo` and `StartRevert`, the binding, decision 3 as taken. Consequences: one start per touch in place of `listPasskeys`; one database write per start and one per take; a refused write costs a new touch; a revert's refusals come before the prompt; on the local page the per-run origin already refused a touch across a restart, so the table's restart guarantee matters for a stable origin and as defence in depth. Alternatives: the options not taken. Add "Amended by [0118](../../adr/0118-one-use-web-touches.md)." to 0107, and its README row "(amended for #478; see 0118)".
- `docs/identity.md:146`: "over a challenge naming the repository and the operation" becomes "over a challenge the daemon issues for that undo, used once within 2 minutes"; `:166` adds revert.
- `docs/explain.md:105`: replace "A touch approves one undo and is refused if sent again. A passkey that keeps no sign count, as synced passkeys do, undoes an operation from the web UI once; to undo it again after its undo was undone, run `reef undo` in a terminal." with "Each touch is over a challenge the daemon issues when you click, good for that one undo, from this page, for 2 minutes." The Revert paragraph: a revert that no longer applies, is empty, or whose destination moved is answered before the prompt.
- `docs/landing.md:337`: "One touch of one of your passkeys, over a challenge the daemon issues when you click, approves making and proposing that revert…".
- ADR 0107 R2-2 sentence (above); threat rows; `remote/rules.rs`'s comment.
- `CHANGELOG.md`, Unreleased. Upgrading: "API revision N (#478): `OperationService.StartUndo`, `ChangeService.StartRevert`, `UndoOperationRequest.challenge`, `RevertChangeRequest.challenge`. Schema M (`0052_web_touches`: the `web_touches` table and an index on `landings(repo_id, operation_id)`)." Security: "A web UI undo or revert touch is over a challenge the daemon issues for it, used once, from the page that asked, within 2 minutes (#478)." Changed: "A synced passkey can undo the same operation from the web UI again after its undo was undone."
- `docs/dev-tickets/phase-3/README.md`: a row for this brief (`#478, #480 | … (two pull requests) | L | R3.47, R3.40 | none listed`).

PR 2:

- ADR 0107 gains a section "The undo's plan (#480)": `PlanUndo`, what it judges and what it does not, the pane hides Undo first, `moved_off`, the doc example. Replace in its refusals paragraph "When it is refused because undoing it would take a landing back, the pane names the destination and drops the button: only the daemon knows the destinations, so this costs a touch, whose approval comes back." with "The pane asks the daemon's plan (`PlanUndo`) before it offers Undo, so a refusal costs no touch."
- `docs/explain.md:105`: the pane says why before any touch; the sentence "The daemon refuses some other operations only when it looks … the touch is then spent" becomes "…the pane asks the daemon first and says why".
- `docs/landing.md:316`: the example (above), and "a landing someone took back by hand still blocks the undo; the error says the bookmark moved".
- S-415; S-348's example.
- `CHANGELOG.md`: Upgrading, "API revision N (#480): `OperationService.PlanUndo`; `OPERATION_NOT_UNDOABLE` for a landing carries `moved_off`." Changed: "The web UI's activity pane hides Undo for an operation the daemon would refuse, before any touch."

## Performance expectations

- The round trip before the prompt is unchanged in count: `StartUndo` and `StartRevert` replace `listPasskeys`. `StartUndo` resolves one operation; record its p50 on the test fixture in the PR (expected under 10 ms).
- `StartRevert` repeats revert's read. With 0052 the per-commit group count is an index lookup; record `StartRevert`'s time for 32 commits on a repository with 1,000 landings.
- One write per touch: a start is one transaction (the sweep and the caps, indexed deletes, then one insert), a take one UPDATE; each is one WAL commit. Record the p50 of each on the test fixture (expected under 5 ms). The table holds at most 1,024 rows of about 400 bytes.
- `PlanUndo`: record p50 for an undoable describe and for a refused one on a repository with 1,000 landed rows (expected under 30 ms). One call per pane mount. If it exceeds 100 ms at 1,000 rows, stop and report before shipping the pane read.
- Bundle: both PRs together under 2 KiB of JavaScript; record the `bundle_budget` line.

## Acceptance criteria

PR 1:

- A web undo or revert touch made and not sent, sent again, sent by another session, sent after a restart, or sent after 2 minutes changes nothing and answers `check` `challenge` (tests 1 to 3, 5, 9).
- A synced passkey undoes an operation from the web again after its undo was undone (test 6).
- A revert that would conflict, be empty, or meet a moved head is answered before any prompt (tests 10, 17, 19).
- S-349 and S-355 carry no residual about freshness or restarts; S-412 to S-414 are in the threat model.
- A challenge's row outlives a restart: one issued before it is taken at most once after it, and a spent one stays spent; the table never holds more than 1,024 rows (tests 1, 11).
- Devices are still refused both writes and both starts (tests 4, 12).

PR 2:

- The pane offers no Undo for an operation under a landing, a superseded one or one a lifecycle landing recorded, before any touch (tests 22, 26, 27, 29).
- `PlanUndo`'s refusal equals the undo's for every scene in test 22, and writes nothing (test 23).
- A landing taken back by hand is named as moved, in the error, its advice and the pane (tests 21, 25, 26).

Both: `just preflight`, `just doc`, `just web-check`, the full `reef-daemon` suite, the named Playwright specs, and the docs and CHANGELOG in the PR.

## Verification

```sh
CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=line-tables-only cargo nextest run -p reef-daemon -E 'binary(passkeys) | binary(revert) | binary(devices) | binary(remote) | binary(web_ui)'
CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=line-tables-only cargo nextest run -p reef-daemon -E 'test(touches) | test(migrations) | test(rules)'
CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=line-tables-only cargo nextest run -p reef-evidence -p reef-api -p reef-vcs
# PR 2
CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=line-tables-only cargo nextest run -p reef-lib --test jj_writes
CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=line-tables-only cargo nextest run -p reef-daemon -E 'binary(landed_history) | binary(undo_scope) | binary(lifecycle)'
# Both
CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=line-tables-only cargo nextest run -p reef-daemon --no-fail-fast
cd web && npm run lint && npm run typecheck && npm test
just web-e2e --project=chromium history.spec.ts passkeys.spec.ts phone.spec.ts
just web-check && just doc && just preflight
# By hand, on a scratch daemon (REEF_STATE_DIR, REEF_SOCKET and REEF_CONFIG under a `mktemp -d`
# directory) and a scratch repository: add a passkey, undo a describe from the feed; copy the
# UndoOperation request from the browser's network panel and send it again: `challenge`.
```

## Risks

- **A tab open across the upgrade** sends an undo with no `challenge` and gets `WEB_ACCESS_DENIED` rule `undo`. The upgrade restarts the daemon, which ends the session anyway (`WEB_SESSION_INVALID`), so the page reloads first.
- **Test churn.** 42 `UndoOperationRequest` and 18 `RevertChangeRequest` literals gain a field; the web undo tests that build challenges by hand move to the start helpers. Change nothing else in them; a test that fails for another reason is a finding.
- **The plan and the undo drifting apart.** `plan_undo` must call the same functions the undo calls, not copies; test 22 compares them scene by scene.
- **Collisions with the ticket holding revision 72 and `0051`.** The second to merge takes the next revision; migration file numbers do not move.
- **WebKit's user activation.** The start's round trip sits where `listPasskeys` sat; if a WebKit run refuses the prompt, stop and report before changing the flow.

## Out of scope

- Undo and revert on a paired phone (decision 3).
- An in-memory challenge store (decision 1 (a), not taken).
- `reef undo --dry-run` on the CLI, and an MCP tool for the plan.
- A dry run for revert at pane open (its conflict check costs a tree merge).
- Fixing the 10-L2 over-refusals.

## Follow-ups to file

- Lift the device refusal for undo and revert once the panes have a phone layout (decision 3 (b) or (c)).
- 10-L2 over-refusals: tracking `main@origin`, creating a fresh `main`, a sideways move.
- `undo_landings`' cost (R3-2): keep only recorded heads not under their destination's current head, if landing history grows; the measured numbers from PR 2.
- From #480's comment: a READY revert sits under "watching"; `reef policy eval` omits the revert gate; non-revert changes below a revert are held; `reef revert`'s reverse-hex prefix check (R2-3); the revert button left after a failed rebuild.

## Implementer checklist

Read `AGENTS.md`, `CONTRIBUTING.md` and the `justfile` first; where they and this list differ, they win. The list is PR 1's; PR 2 repeats it on its own branch from `main`.

- [ ] Run `just free-disk --delete` at the start, and build with `CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=line-tables-only`. The web build needs Node 24.
- [ ] Work in a Reef workspace: `reef ws create --new-on main --purpose "#478 one-use web touches"` (PR 2: `"#480 undo dry run"`), and work in the path it prints.
- [ ] Before step 4: read `API_REVISION`, the last `API_DIGESTS` entry and `MIGRATIONS` on `main`; take the next free revision (73 if revision 72 merged), append exactly one digest (`cargo nextest run -p reef-api -E 'test(digest)'` prints it); the migration file stays `0052_web_touches.sql`.
- [ ] One jj change per step of "Order of work", each described with a `Signed-off-by: Your Name <email>` trailer in the same trailer block as any other; then `reef ws move <workspace> --new-on @`.
- [ ] Before every push: `just doc`, `just preflight`, `just web-check`; the full `reef-daemon` suite before the last push.
- [ ] After a push, start a new change before any further edit.
- [ ] Publish with `reef publish`; the branch names above are the labels. Never push to `main`.
- [ ] Open the pull request with `.github/PULL_REQUEST_TEMPLATE.md`'s sections: Ticket (#478 or #480, a link to this brief), What changed and why (the decisions as taken, any departure), the Checklist (ADR 0029's API checklist), and Authorship.
- [ ] Run the thermo-nuclear review round on the pushed head (AGENTS.md, Review), attacking the challenge as a replay, another session and a look-alike page would (S-349, S-412, S-413, S-350), and PR 2's plan as a disagreement with the undo; answer its findings in the pull request.
- [ ] List in the pull request the friction from using Reef, and file the follow-ups above.
- [ ] Do not touch: the sign-off approval challenge and `approvals.rs`, device verification, `verify_assertion`'s checks, the revert gate (`landing/revert.rs`), `undoable` and `refuse_landed`'s rules (PR 2 adds `moved_off` only), the bundle budget, `tools/list`'s bound, released migrations.
- [ ] Never point a scratch daemon or command at the real daemon, its passkeys, a phone or its tokens; pass the scratch `REEF_*` variables and `--repo` to every command, and kill only the daemons you started.
