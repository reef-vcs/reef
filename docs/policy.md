# Repository policy

A repository's policy is `reef-policy.toml` at the root of its tree: which signers' evidence counts, which evidence a change needs, how large a change may be, which paths no change may touch, which areas need a person's sign-off, and how conflicts are resolved. Reef evaluates it over one change and answers with a decision and a result per rule: what is satisfied, what is missing, and who must sign. This page is the format, version 1 ([ADR 0061](adr/0061-repository-policy-file.md)).

Evaluation decides; it never refuses anything. The [landing service](landing.md) (R3.13) refuses to land a change the policy at its destination does not allow. `reef policy eval` tells you, or an agent, beforehand whether a change would land and what it lacks.

```sh
reef policy init                      # a starter reef-policy.toml in this directory
reef policy check                     # its keys, references, patterns and CEL, with no daemon
reef policy eval                      # the policy on trunk() over @: allow, block, or why not
reef policy eval -r @- --require-allow    # exit 5 unless allowed
reef policy simulate --limit 50       # what this file would have blocked of the last 50 landings
```

## Where the policy comes from

A change is never judged by its own policy.

- **The policy in force is the one on the destination's tree**: `trunk()` by default (`main`, `origin/HEAD`'s branch, `master` or `trunk`), the branch `reef land` lands it onto ([landing](landing.md)). `reef policy eval --policy-revision REV` reads another revision's, and `--policy-file FILE` evaluates a file's text, for trying a policy out; `reef policy simulate` tries one over recent landings ([Simulating a policy](#simulating-a-policy)).
- **A change to `reef-policy.toml` or `reef-checks.toml` needs the owners' sign-off.** The built-in rule `builtin:owners` applies whenever a change touches either file, at the tree's root, and needs `[owners]`' sign-off, as a `[[signoff]]` area would. It cannot be removed: a policy that a change could switch off for itself would be no policy. `reef-checks.toml` is included because it declares what the reference executor runs for a check ([executor.md](executor.md)), so a change to it changes how a tree is judged.
- **A change's own new policy must load.** `builtin:policy-file` applies when a change touches `reef-policy.toml` and keeps it: the new file must parse and pass the static check, so the destination never receives a policy that blocks everything. Deleting the file is allowed, with the owners' sign-off.
- **No file is `no_policy`**, and a file that does not load is `invalid_policy`, with every problem it has. Neither lets anything land automatically.
- **The first policy reaches the destination outside the gate**: there is nothing to judge it by. Commit it by hand after `reef policy check`.

Every evaluation names the bytes it evaluated: the policy revision, its commit, the file's blob id and the SHA-256 of its bytes. A landing records them and keeps the bytes (`reef landing show --policy`).

## The file

Strict TOML: an unknown key or table is an error with its line and column, as `reef.toml`'s are. Every table but `version` and `[owners]` is optional.

```toml policy
version = 1                                # required: the format version this file is written for

[owners]                                   # required: who signs off a change to the policy files
groups = ["maintainers"]                   # groups and identities; at least one between them
identities = []
count = 1                                  # distinct identities needed; default 1
presence = "user_verified"                 # none | user_verified (a pinned passkey); default none

[groups]                                   # named sets of identities, by name or by id (idn_...)
maintainers = ["alice", "idn_8f3a0c2d91e4b675"]

[passkeys]                                 # pinned passkeys, by identity name or id
alice = [                                  # each passkey's fingerprint (SHA-256 of its public key) and the origin its touch must run at
  { fingerprint = "3c9e0d5f6a7b8c9d0e1f2a3b4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f", origin = "http://reef.localhost:17333" },
]

[attestors.ci]                             # a named set of signers whose evidence counts
identities = ["ci-main"]                   # names or ids; with `groups`, at least one entry
groups = []
identity_kinds = ["ci"]                    # person | ci; default either
actors = ["executor"]                      # human | agent | executor; default ["executor"]
authorities = []                           # authority key ids; empty: any authority this daemon verifies
issuer_kinds = []                          # reef-daemon | sigstore (keyless, R3.42); default either
presence = "none"                          # the least effective presence accepted; default none
self = "exclude"                           # exclude | allow: evidence from the change's own session or agent
when = 'e.fresh && e.artifacts.exists(a, a.state == "stored")'   # optional CEL over `e`

[[require]]                                # evidence the change needs
name = "tests"                             # unique in the file: [a-z0-9][a-z0-9_-]{0,63}
paths = ["crates/**"]                      # applies when a touched path matches; absent: every change
except = ["crates/**/*.md"]
kinds = ["test", "lint"]                   # each needs a passing object from one of `attestors`
targets = []                               # each kind needs these targets; empty: the kind's [targets] on the tree, else the whole check
attestors = ["ci"]
when = 'change.lines_added > 0'            # optional CEL over the input
message = "crate changes need CI's tests and lint"   # optional; one is generated otherwise

[[transfer]]                               # evidence a batch takes from the submitted tree (R3.15)
name = "format"                            # unique among the named tables
kinds = ["lint"]                           # never a sign-off kind
unchanged = ["rustfmt.toml", ".config/lint/**"]   # the check's configuration, also unchanged
when = '!change.paths.exists(p, p.endsWith(".lock"))'   # optional CEL over the input

[[transfer]]                               # a change's earlier versions, where its own tree is judged (R3.48)
name = "reviewed"
from = "earlier"                           # "submitted" (the default) is the rule above
kinds = ["signoff", "lint"]                # sign-off kinds too; they follow only an unchanged diff
unchanged = ["CODEOWNERS"]                 # optional: paths that must also be the same in both trees
when = '!change.paths.exists(p, p.startsWith("src/auth/"))'   # optional CEL over the input

[targets]                                  # evidence kinds checked per target (R3.19)
test = ["crates/*/Cargo.toml"]             # kind = marker-file patterns; each match's directory is a target
build = ["crates/*/Cargo.toml", "tools/*/Cargo.toml"]

[limits]                                   # each key optional
max_files = 400                            # touched paths
max_lines = 4000                           # lines added plus removed
max_file_size = "5MiB"                     # the new side of any added or modified file
except = ["Cargo.lock", "web/package-lock.json"]   # not counted

[[forbid]]                                 # paths no change may touch
name = "secrets"
paths = ["**/*.pem", "secrets/**"]
except = []
message = "no keys in the tree"

[[signoff]]                                # areas that need a person's sign-off
name = "ci-config"
paths = [".github/**", "scripts/release*"]
groups = ["maintainers"]
count = 1
presence = "none"
kinds = ["signoff"]                        # evidence kinds that count as a sign-off; default ["signoff"]

[[independent_tests]]                      # code and its tests must come from changes with no author in common (R3.24)
name = "core-tests"                        # unique across [[require]], [[forbid]], [[signoff]], [[independent_tests]] and [[rule]]
code = ["crates/**"]                       # required: the code paths
tests = ["crates/*/tests/**", "crates/*/benches/**"]   # required: the test paths; a path in both is a test path
except = ["crates/**/*.md"]                # left out of both
by = "session"                             # workspace | session | agent; default session
signoff = true                             # a person's sign-off satisfies it; default true
groups = ["maintainers"]                   # who may sign, as [[signoff]]; with no groups and no identities, any person
identities = []
count = 1
presence = "none"                          # none | user_verified
kinds = ["signoff"]                        # evidence kinds that satisfy it; default ["signoff"]
when = 'change.state != "draft"'           # optional CEL over the input, `stack` included
message = "write the tests in a change by another agent"   # optional; one is generated otherwise

[conflicts]                                # tiers and attempt caps for conflicts (conflicts.md)
tier = "approve"                           # land | approve | ask; default approve
attempts = 3                               # 1 to 20; default 3
ancestors = 1                              # 0 to 32; default 1 (R3.30)

[[conflicts.rule]]
paths = ["docs/**"]
tier = "land"
attempts = 5

[landing]                                  # how landings onto this branch are batched and checked (R3.14)
checks = "batch"                           # batch | proposal; default batch
batch_max = 8                              # 1 to 32; default 8
batch_wait = "0s"                          # "0s" to "10m"; default "0s"
alone = ["migrations/**"]                  # changes touching these land in a batch of their own (a stack: with its stack)
push = "origin"                            # push each landing to this git remote's branch of the same name (R3.17); no default

[history]                                  # how landed changes are written on this branch (R3.16)
message = "summary"                        # summary | keep; "summary" when the table is there, "keep" without it
trailers = ["change", "landing"]           # change | landing | agents | signoffs; default change, landing

[priority]                                 # the landing queue's priority (R3.21, landing.md#priority)
human = 100                                # 0 to 1000: what a person's wait adds; default 100

[[priority.rule]]                          # every matching rule adds, clamped to ±1000
paths = ["hotfix/**"]                      # optional; with except, as [[conflicts.rule]]
when = '!change.description.startsWith("wip")'   # optional: a change condition
add = 50                                   # -1000 to 1000

[budgets]                                  # executor time the landing service may ask for (R3.20, landing.md#compute-budgets)
proposal = "2h"                            # one proposal, over its round: every revision, and its share of each batch that tested it
agent = "8h"                               # one agent's proposals, over the last 24 hours
repository = "24h"                         # the repository's proposals, over the last 24 hours
presence = "none"                          # none | user_verified: what a person's raise (kind `budget`) needs; default none

[[rule]]                                   # anything else, in CEL
name = "provenance"
when = 'change.files.size() > 0'           # optional: false makes it not apply
expr = 'provenance.all(r, r.signature == "valid" && r.key.status == "bound")'
message = "every commit of the change has a signed, bound provenance record"
```

- **References are checked at load.** Every group an entry names exists in `[groups]`, every attestor set a `[[require]]` names exists, and every identity entry, `[passkeys]`' keys included, is an identity name (`[a-z0-9][a-z0-9._-]{0,62}`) or an id (`idn_` and 16 hex digits). Names are unique across `[[require]]`, `[[forbid]]`, `[[signoff]]`, `[[independent_tests]]` and `[[rule]]`; `limits` is the `[limits]` table's.
- **Sizes** are `"5MiB"`, `"512KiB"`, `"1GiB"` or a number of bytes.
- **Every problem is reported**, each with its rule, key, line and column, except that a TOML syntax or schema error stops loading at the first.

### Path patterns

Globs over repository-relative paths with `/` separators: `*` and `?` never cross `/`, `**` does, `{a,b}` alternates, and a pattern that names a directory (`docs`) matches only that path, not its contents (`docs/**` does). A pattern that does not compile is a load error, and so is one starting with `/`.

Matching is **ASCII case-insensitive** everywhere, so `Secrets/key.pem` is caught by `secrets/**`: a macOS checkout writes both to one directory. Unicode is not folded (APFS treats the NFC and NFD forms of a name as one); a repository that must not be fooled that way restricts paths to ASCII with a rule (the recipe below).

A table applies to a change when some touched path is matched by its `paths` (any path when it has none) and not by its `except`; a table with neither applies to every change. A rename touches its old and new paths.

## Trusted attestors

An `[attestors.<name>]` set decides whose evidence counts, per evidence object, in this order:

1. The key is `bound`: certified by an authority this daemon verifies, witnessed within the key's window and before every revocation that applies ([identity.md](identity.md)). Unbound, expired, revoked and invalid keys never count.
2. The key's identity is one of `identities`, or a member of one of `groups`: matched by id for `idn_...` entries and by the certificate's name otherwise.
3. `identity_kinds`, `actors` (default `["executor"]`), `authorities` (64-hex authority key ids, a daemon's or a Fulcio CA's; empty for any authority this daemon verifies) and `issuer_kinds` (`reef-daemon`, or `sigstore` for keyless keys), when given.
4. The key's effective presence is at least the set's (`none` < `user_verified`). A key's presence is `user_verified` only when its certificate says so and `[passkeys]` pins its passkey, at the origin its touch ran at, for its identity ([Pinned passkeys](#pinned-passkeys)); otherwise it is `none`.
5. Unless `self = "allow"`, the object did not come from the change itself (below).
6. `when`, a CEL expression over `e` (the object) and `groups`, holds. One that errors on an object (or costs too much) leaves that object out and makes `builtin:input` an error, which blocks: the object could be the newest verdict, and leaving it out must not let an older one decide. The diagnostics name the set and the object.

The names of the sets an object satisfies are `e.attestors`, which free rules can use.

**What `self` excludes.** An object is the change's own when its key was certified for a session that also recorded one of the change's provenance records ([provenance.md](provenance.md)), when its key's agent label, with the same identity, is the agent of one of those records, or when the `reef-agent` that added it is. That implements the design's "excludes the submitting agent signing its own test run" as far as Reef can know it. On one uid it is a speed bump, not a wall: an agent that wants to can obtain a key for its user's person identity with any declared actor, from another session, and add evidence under another agent label ([threat model](threat-model.md), S-59, S-92). What keeps an agent from attesting its own work is trusting an identity whose keys it cannot get: a `ci` identity, whose keys need its remote token or, keyless, its job's OIDC token (`issuer_kinds = ["sigstore"]`), and, for sign-offs, `presence = "user_verified"` with each person's passkeys pinned in `[passkeys]`.

**Names and ids.** Identity names are never reused within one daemon's database, but restoring an old backup can bring a name back with a new id. A policy that must not be fooled pins ids, and authorities, rather than names (S-93).

**Annotations** are the attestor's own claims, unverified: `e.annotations.sandbox.kind == "bubblewrap"` trusts what a trusted executor says about itself (S-97).

## Pinned passkeys

A person's sign-off can carry a passkey's approval: one touch, with a fingerprint, a face or a PIN, that approved exactly that sign-off ([identity.md](identity.md#passkeys-and-verified-presence)). Its key's certificate says `presence: user_verified` and names the passkey. A policy counts it only for the passkeys it pins, since an agent running as the person can register a software passkey of its own, and only for a touch on the page each pin names, since an agent can show a look-alike page on another port:

```toml
[passkeys]
alice = [
  { fingerprint = "3c9e0d5f6a7b8c9d0e1f2a3b4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f", origin = "http://reef.localhost:17333" },
]
idn_41c9e07ab2d35f18 = [
  { fingerprint = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef", origin = "http://reef.localhost:17333" },
  { fingerprint = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210", origin = "http://reef.localhost:17333" },
]
```

- **Keys** are identities, by name or by id (`idn_` and 16 hex digits); a key matches a key's certificate by either. **Values** are lists of pins, each with both a `fingerprint` (the SHA-256 of the passkey's DER public key, 64 lowercase hex digits) and an `origin`. A malformed fingerprint or origin, a bare fingerprint, an unknown key in a pin, a key that is neither a name nor an id, and an empty list are load errors with their line and column.
- **The origin** is where the touch must run: `http://reef.localhost:<port>` for the local web UI, or `https://<dns name>[:<port>]`. It has no path and no trailing slash, and leaves out the scheme's own port. Each run of the daemon serves at a name of its own, such as `http://5f3a9c0e1b7d2468.reef.localhost:17333`, and the local form covers every run's name at its port and nothing else; an `https` one is that address alone. The port is 17333 unless `[ui] listen` moves it. One passkey used at two origins has two pins. The browser signs the origin into every touch, so a certificate carries it.
- **The effective presence.** A key's presence is `user_verified` only when its certificate says `user_verified` and one pin under its identity's id or name has its passkey's fingerprint and covers the origin its touch ran at. Otherwise, for this policy, it is `none`: a passkey nobody pinned, one pinned for another identity or at another origin, and every `presence: none` key. Every rule that compares presence uses it: attestor sets, `[[signoff]]` and `[owners]`. CEL reads it too: `e.key.presence` is the effective presence, `e.key.passkey` is the fingerprint, and `e.key.passkey_origin` is the origin.
- **A warning for a requirement no pin can meet.** When `presence = "user_verified"` appears in an attestor set, a `[[signoff]]` or `[owners]` and `[passkeys]` pins none of its identities, the policy loads with a warning ("no passkey pinned for alice: no key of theirs will meet presence user_verified; pin one in [passkeys]"), which `reef policy check` prints, and every evaluation reports among its diagnostics. A pin under an identity's id counts for a requirement that names it by name, and the other way round, since only the daemon maps one to the other.
- **Pins change only with the owners.** `[passkeys]` is in `reef-policy.toml`, so changing it needs `[owners]`' sign-off (`builtin:owners`). Pins are only as strong as what may change them. With `presence = "user_verified"` in `[owners]`, a change to the policy file needs an owner's pinned passkey, so an agent cannot pin a passkey of its own. Without it, any owner's sign-off changes the pins, an agent's `--actor human` included, and the policy loads with a warning that says so. The change that first adds the pins and the owners' presence is judged by the policy before it, so a person checks that one change, as they check the first policy.
- **Getting the line.** Anyone who can use the web UI can add a passkey, an agent included, so pin only a passkey you hold. On the web UI's Passkeys page, **Confirm a passkey to pin** asks your authenticator for a touch, and the snippet it shows (**Copy policy snippet**) names only the passkeys it confirmed. This holds only on the daemon's own page: open it yourself, with `reef ui` or `reef identity passkey add` from your own terminal, and check that the address bar ends in `.reef.localhost` and the port you pin. A page on another port can look the same, name the right origin in its snippet and show an agent's fingerprint. Nothing exists before the first pin that could judge it, so compare the fingerprint with `reef identity passkey list`, which prints each identity's line with every live passkey, and check each is yours (S-250).
- **What the origin stops.** Code that runs as you can read the authority's key and make a certificate from a touch at any address. With the origin pinned, a touch at any other address counts as `none`. It does not stop code that takes the pinned port while the daemon is down, or that controls your browser or replaces the daemon: on one uid nothing does ([threat model](threat-model.md), S-274). If `reef ui` or `reef daemon status` says that another process holds the port, do not touch a passkey on any page there, and close the pages it opened.
- **Landing from the web UI needs a pin.** Through the web UI, a landing counts only a sign-off approved by a live passkey the destination's `[passkeys]` pins for its signer, whatever else the policy asks, since the web UI lets a leaked session add an identity's first passkey ([proposals](proposals.md#reviewing-in-the-web-ui)). To land from the web UI, pin your passkey on the destination: add the line, land that change from a terminal, and Accept lands from then on. On a destination with no policy, or one that does not load, commit the policy with the line by hand, as the first policy is. A passkey removed or reset is never registered again, key and credential, so its pin counts for nothing after: pin the new passkey's line in its place.
- **Pin more than one.** A lost passkey stops counting until a new one is pinned, and pinning it is a policy change that needs the owners' sign-off. Pin each person's passkeys on two authenticators, or name more than one owner, so a lost passkey does not leave nobody able to approve the change that pins its replacement.

`EvaluatePolicy` reports presence, origin and pinning per signer, and for one that is not pinned whether the passkey or the origin is why (`unpinned`: `passkey` or `origin`).

## Required evidence, limits, forbidden paths and sign-offs

These tables are evaluated by Reef itself, not compiled to CEL, so their results carry data: a landing's refusal lists the missing evidence and, for each pair, the objects on the tree that did not count and why (`rejected`); the daemon asks executors for the missing pairs of an open proposal (R3.45, by kind and target: the attestor set decides whether what comes back counts, not who is asked), and the proposal view shows who must sign. Under `[landing] checks = "batch"` (the default), the landing service judges each change's `[[require]]` rules a second time over the evidence on its batch's tested tree, and asks an executor for the pairs missing there ([landing](landing.md#batches)).

- **`[[require]]`**: for each kind, and each of `targets` (or the whole check, no target, when empty), the objects of that kind and target from a named set decide, and **the newest verdict by witness time wins**: the latest `pass` or `fail` among them is the requirement's outcome. `error` objects never count: R3.01 defines `error` as no verdict. So a flaky run that failed and then passed on the same tree is satisfied, and a pass followed by a fail is not. No object is **missing**; a newest `fail` is **failed**, with its id. A whole-check object stands for every target of its kind, and a newer object on one target overrides it there; a per-target object satisfies only its own target's pair, so for a kind not in [`[targets]`](#targets) per-target objects never make a whole check. `kinds` cannot name `budget`, a person's raise of a spending budget and not a check's evidence ([Compute budgets](#compute-budgets)): it is a load error.
- **`[limits]`**: `max_files` over the touched paths, `max_lines` over lines added plus removed, `max_file_size` over each added or modified file's new side, all after `except`. A binary file, or one too large to count (over 16 MiB), counts no lines. One rule, `limits`, reports every limit passed and the files over the size limit.
- **`[[forbid]]`**: unsatisfied when a touched path matches, listing up to 20 and the total.
- **`[history]`** (R3.16): how the landed history projection writes each landed change's description ([landing](landing.md#what-lands-on-the-destination)). `summary` keeps the change's description, normalized, removes `Reef-*` trailers from it (and `Reviewed-by` with `signoffs`), and appends the trailer sets `trailers` names; `keep`, or no table, lands commits as written. `trailers` with `keep` is an error, as is an unknown or repeated set. **`builtin:description`** applies under `summary`, and on a branch with `[landing] push` (R3.17): a change with no description is `unsatisfied`, since its description is its summary in the landed history, or reaches the git host as its commit message.

- **`[landing] automatic`** (R3.45): `true` lands a proposal onto this branch as soon as the gate allows it, with nobody running `reef land` ([landing](landing.md#automatic-landing)). It is read at the destination's head, so the owners' sign-off on a policy change is what turns it on. A policy whose rules read `landing` or `batch` makes the daemon judge open proposals again each time the branch moves; one that does not, only when the policy itself changes.
- **`[landing] push`** (R3.17): the git remote, by name (letters, digits, `.`, `_`, `-`; never a URL, never `git`), that each landing onto this branch is pushed to, fast forward onto the branch of the same name ([landing](landing.md#pushing-landed-history)). It is read at the head being pushed, so the landing that adds it is pushed, and the landing that removes it is the last.
- **`[[signoff]]`** and **`builtin:owners`**: a sign-off is evidence on the change's tree of one of `kinds` (default `signoff`), `pass`, from a bound key with actor `human` certified for a `person` identity in `groups` or `identities`, with at least `presence`; `count` distinct identities are needed. `kinds` cannot name `budget`, a person's raise of a spending budget and not a sign-off ([Compute budgets](#compute-budgets)): it is a load error. Self-exclusion does not apply: a person signs off their own agents' work. Sign with `reef evidence add --kind signoff --result pass --actor human`, adding `--verified` for a sign-off your passkey approves ([identity.md](identity.md#approving-a-sign-off)), or with **Sign off** on a change in the web UI's smartlog or **Accept** on its proposal page ([proposals](proposals.md#reviewing-in-the-web-ui)), which always ask for your passkey. A sign-off counts for the commit it was given on, and for any commit of the change with the same tree and the same parents' tree (the same diff); one added by tree alone counts for none ([Sign-offs bind to a diff](#sign-offs-bind-to-a-diff)). It never transfers to a batch's tree, and counts on a later version of the change only when a `[[transfer]]` rule with `from = "earlier"` names its kind, the sign-off names the recorded commit it was given on, and the change's diff is unchanged since that commit ([Across an edit](#across-an-edit)).

### Sign-offs on a stack

When a stack lands (R3.10, [landing](landing.md#stacks)), the sign-offs given on the exact commit of a change being landed count for every change below it in the stack: the kinds `[owners]` and each `[[signoff]]` name, verified as any evidence is, are added to the lower change's `evidence`, and only when the add that first stored them linked them to that change at that commit (#477). A reviewer reads a stack as one diff from the destination to its top, so signing off the top accepts the stack, and signing off a change in the middle accepts the prefix up to it: the gate lands that prefix and blocks the rest. Only sign-offs reach down. A `[[require]]` rule's evidence stays on each change's own tree (and a batch's tested tree), since a stack whose top passes says nothing about a prefix that does not build. A change below that is amended rebases the changes above it, which takes their sign-offs away unless a `from = "earlier"` rule carries them ([Across an edit](#across-an-edit)).

### Sign-offs bind to a diff

A person's sign-off is about a diff, not a tree (#477, [ADR 0112](adr/0112-signoff-binds-reviewed-diff.md)). A `pass` whose key's actor is `human` on the judged tree counts only when it was given on the change's own diff: the add that first stored it linked it to this change at the judged commit, or at a commit of this change whose parents' tree, recorded at the add, is the judged commit's parents' tree. That is the diff the person read, and it survives a describe, or any rewrite that keeps both trees. It refuses a commit at the reviewed tree on another base, whose own diff reverts the destination's edit, and a sign-off that reached down a stack from a commit the stack no longer lands. `reef evidence add` and the web UI's **Sign off** and **Accept** link the commit they sign; `reef evidence add -r @` is enough.

A person's pass that does not count is left out of the evaluation's input, so no rule, CEL expression, attestor set or priority rule sees it, and the evaluation lists it as `unbound` with why:

- `diff`: linked to this change at a commit whose own diff differs, such as a rebase that set a file back.
- `base_unknown`: linked to this change at another commit with no recorded base, such as a link from before this Reef, or a commit whose parents merge with a conflict.
- `no_link`: stored with no change, or linked to this change only by a later add. A pass stored by tree alone (`reef evidence add --envelope` without `-r`) counts for none.

What does not change: a check's verdict still binds to the tree, so a passing lint on the reviewed tree still counts for a commit there; a fail still takes approval away wherever it is; and an agent's or executor's pass is not bound. A rule with a sign-off need says in its message why a person's pass did not count and names the commit to sign; `reef policy eval` prints `not counted: …` beside the earlier versions, and the proposal view says on each one why a sign-off on the tree does not count here.

## Independent tests

An `[[independent_tests]]` entry (R3.24, [ADR 0097](adr/0097-independent-test-authorship.md)) blocks a change whose code and tests were written by one author. An agent that writes both the code and the tests produces circular evidence, and a second change by the same agent is no better, so the rule compares **authors**, not change ids.

- **The paths.** `code` and `tests` are globs. A path is a **test path** when `tests` covers it and a **code path** when `code` covers it and `tests` does not, so `code = ["crates/**"]` with `tests = ["crates/*/tests/**"]` reads naturally. `except` removes a path from both. A rename touches its old and new path, as everywhere in policy.
- **The rule.** It does not apply when the judged change touches neither kind, or when `when` is false. It is **satisfied** when no conflict is found. A **conflict** is a pair of one code path and one test path written by one author anywhere in the stack being judged, where one side is the judged change: the judged change touches both kinds (one change is never independent of itself), or the judged change touches one and another change touches the other. Both members of a conflict are blocked, whichever is lower. A change with no provenance record is never independent, since Reef cannot say who wrote it. A member whose paths were cut at 10,000 is treated as touching both kinds, so it conflicts whenever it shares an author; the judged change is judged on its own paths, never on its cut copy.
- **Authors** (`by`). Two changes share an author when a workspace provenance session matches (`by = "workspace"`), or a workspace session or a declared client session matches (`by = "session"`, the default), or one of those or an agent label matches (`by = "agent"`). Each level includes the one above it, so a stricter `by` never lets more through, and every provenance record counts, signature valid or not. `session` is the default because a workspace session alone lets one agent pass by writing its tests in a second workspace, while the reference harness hooks declare the same client session for every workspace of a harness session ([provenance](provenance.md)); an agent label alone blocks every fleet that keeps the default `<user>@<host>` label. The cost: the subagents of one orchestrating harness session share its client session, so a tests subagent and a code subagent of one session are one author. A repository that runs that pattern on purpose writes `by = "workspace"`.
- **How far it looks.** The whole stack being judged, below and above the judged change: at the gate and in `reef policy eval --stack`, the stack from the destination to the head named; in a batch, the change's stack group. Above matters under `[landing] checks = "batch"` (the default), where the batch's tested tree carries the members above, and for sign-offs from above.
- **Sign-offs.** `signoff = true` (the default) lets a person's sign-off satisfy the rule when a conflict is found: `groups`, `identities`, `count`, `presence` and `kinds` are read as `[[signoff]]` reads them (`budget` is refused too), and with neither `groups` nor `identities` any person may sign. `signoff = false` requires independence, and a sign-off key beside it is a load error. A sign-off on a change above counts for the members below it ([Sign-offs on a stack](#sign-offs-on-a-stack)); so `reef land` on a stack whose top is signed lands the whole stack.
- **The proposal view.** The `tests` globs also name test paths in the proposal view's Tests section and in `reef diff --tests`, beside Reef's conventions, read from the destination's policy ([ADR 0108](adr/0108-test-changes.md)).
- **What it does not see.** Changes already on the destination: tests landed first by the same author, then the code, are two stacks. Tests inside code files (Rust's `#[cfg(test)]` modules) are code to this rule; so are test helpers outside the `tests` globs. The Tests section reads them (`#[cfg(test)]` to the end of the file). `reef policy eval` without `--stack` and `reef policy simulate` judge one change, so only the single-change conflict shows there: use `reef policy eval --stack` to see a stack. Reading the destination's recent landings' authors is a follow-up.

`reef policy eval -r <change> --stack` prints each member's evaluation, with `independent_tests` unsatisfied and the conflicting change in the message. The rule's result carries the code and test paths (`paths`), the sign-off it needs and has, and the evidence that satisfied it.

## Evidence transfer

A `[[transfer]]` entry (R3.15, [ADR 0099](adr/0099-evidence-transfer-rules.md)) lets a batch take a named kind's verdict from a change's submitted tree instead of running the check again on its tested tree. Name a check whose verdict on a file depends only on that file and its configuration: formatting, a per-file linter, a spell checker. The entry names `kinds`, optional `unchanged` path patterns for the check's configuration, and an optional `when`. It applies only in a landing's tested evaluation under `[landing] checks = "batch"`, never at the gate, in `EvaluatePolicy` or in simulation, and never under `checks = "proposal"`.

A rule applies when all of these hold:

1. The tested tree differs from the change's submitted tree.
2. No path the change touches has a different entry on the two trees. An entry is the file's content id, its executable bit, a symlink's target, or its absence.
3. No path matching the rule's `unchanged` patterns differs between the trees.
4. The daemon compared both trees whole: a tree it could not read, a diff past 100,000 paths, or more than 1,000 relevant changed paths means nothing transfers.
5. The rule's `when` holds.

Paths compare ASCII case-insensitively, as every policy path does. The comparison is against the tested tree itself, so a later member that edits a path the rule's `unchanged` matches stops the transfer, and a clean merge of two edits to one file is not enough: neither change's check saw the merged file. A path no rule watches and the change does not touch stops nothing, so name every file the check reads in `unchanged`.

For each `[[require]]` pair of kind and target:

| On the tested tree | On the submitted tree | A rule applies | Result |
| --- | --- | --- | --- |
| a trusted verdict | anything | any | the tested tree decides |
| none | newest trusted verdict `pass` | yes | satisfied by transfer |
| none | newest trusted verdict `fail` | yes | missing, asked for on the tested tree |
| none | none trusted | yes | missing |
| none | anything | no | missing |

Trusted means the requirement's own attestor sets, read as they are on the tested tree: key status at witness time, effective presence, self exclusion, and each set's `when`. A transfer rule names kinds, not signers. A failure never transfers, so the executor checks the tested tree and the batch blames by its verdict. Sign-off kinds cannot be named: `[owners]`, a `[[signoff]]`, an `[[independent_tests]]` sign-off and `builtin:resolution` count a sign-off, and a sign-off is a person's reading of one tree. Nor can `budget`, whatever the rule's `from`: it is a person's raise, not a check's evidence ([Compute budgets](#compute-budgets)). Nothing is copied or re-signed: the object stays on the submitted tree, and the record names it.

Each satisfied pair records its evidence, tree and rule in the evaluation's `transferred`, and `reef landing show` prints `transferred` for a landed change. The evaluation's `input.evidence` counts only the objects on the judged tree: a transferred object is in the rule's `evidence_ids` and `transferred`, not in that count. Several rules may name one kind; the first that applies, in file order, is recorded. A kind no `[[require]]` names, and a `[[transfer]]` under `checks = "proposal"`, load with a warning.

Do not name a type check, a build or a test suite. Their verdicts depend on other files, which the tested tree may have moved, and the change's files can be unchanged while what they depend on is not (S-309). For a build or a test suite, use `from = "unaffected"` instead ([Unaffected targets](#unaffected-targets)). To try a rule offline, run `reef policy check --input FILE` with a `transfer` object in the input, as `reef schema policy input` describes.

### Across an edit

A `[[transfer]]` rule with `from = "earlier"` (R3.48, [ADR 0106](adr/0106-evidence-across-edits.md)) lets a person's sign-off, or a check's pass, on an earlier version of a proposed change count after the change is rebased onto a moved destination, or carried when a change below it moved ([proposals](proposals.md#dependents), R3.11). Without it, every edit gives the change a new tree, and everything on the old tree stops counting. With `ignore`, it can also keep a check across an edit the check cannot depend on, such as a test suite and an edit to Markdown.

```toml
[[transfer]]
name = "reviewed"
from = "earlier"
kinds = ["signoff", "lint"]                # sign-off kinds and evidence kinds
unchanged = ["CODEOWNERS"]                 # optional: also the same in both trees
when = '!change.paths.exists(p, p.startsWith("src/auth/"))'   # optional

[[transfer]]
name = "docs-only"
from = "earlier"
kinds = ["test"]
ignore = ["**/*.md"]                       # optional, never with a sign-off kind
```

**The versions.** A change judged at a commit is offered the other commits Reef recorded for it in its current proposal round, toward the same destination, after the round's last decline, withdrawal, supersede or return to draft: each `reef propose` and each R3.11 carry records one, and a `reef rebase` or an amend records none until the next `reef propose`. The newest 8, one per commit, each compared directly with the judged commit, never through the versions between. A draft, a landed or a declined change has none, and a version a person declined is never carried past.

**What each version offers.** Two versions can share a tree and differ in their diffs, for example when a rebase sets a file back to its old content and so reverts the destination's edit there, so what a version offers is bound to that version, and the record names it.

- **A person's sign-off** (a pass of a kind `[owners]`, a `[[signoff]]` or an `[[independent_tests]]` sign-off counts) is offered only by the version whose commit it names: the commit the add that first stored it linked it to, for this change. It must also have been stored after the round's first recorded transition since its last decline, withdrawal, supersede or return to draft, so a sign-off given before a decline never carries past it, even when the same commit is proposed again, and one given before the proposal that opened the current round (as a draft, or while the change was withdrawn) carries from no version. The bound reads the daemon's clock, so a clock set back can let an older sign-off through; in a round of more than 256 transitions it is the oldest transition kept, which drops older sign-offs. `reef evidence add`, which signs `@` unless `-r` names another revision, and the web UI's **Sign off** and **Accept** sign and add in one step, so they link the commit they signed. A passkey-approved sign-off is refused unless it is linked to the commit its approval named, the one the approval page showed (`PRESENCE_STATEMENT_MISMATCH`, `field` `commit`). The daemon keeps that record at least until 2 minutes after the approval expires, at least as long as the key lives, and never across a restart; without it the add is refused, so add the sign-off right after the touch. Any other link is the word of whoever first stored the object: an envelope signed elsewhere without a passkey and handed to someone else before it is stored carries through the version at whatever commit that person's `reef evidence add --envelope <file> --public-key <file> -r <revision>` names at its tree. A commit pins its parent, so its own diff is the diff the proposal view shows for it, whenever the person signed; the change panel where **Sign off** sits lists its files with line counts, and the approval page of `reef evidence add --verified` names the commit, its description and its tree, and neither shows the diff. A sign-off given on a commit Reef never recorded, such as the one a `reef rebase` or an amend made before the next `reef propose`, names no version and carries from none, even when a version has its tree. A sign-off stored with no change (`reef evidence add --envelope` without `-r`), or linked to this change only by a later add of the same object, carries from no version either: sign again on the judged commit.
- **A check's pass** describes the tree, not a diff someone read, so a version offers it when Reef stored it while the version was the change's proposed commit toward that destination: from the transition that recorded it until the next transition of the change, in the order the change moved (when each transition's operation ended, by the daemon's clock), an object stored in the same millisecond as a transition counting as after it. A check stored while the change sat at an unrecorded commit with that version's tree counts through it. A passing check stored before the change was proposed, or after it moved on, carries from no version and runs again.
- **A fail**, or any other verdict that is not a pass, is offered by every version at its tree whenever it was stored, since it can only stop a carry: a person who withdraws an approval on an earlier version, or a rerun of a check that fails after the change moved on, still decides.

**The comparison.** For every path either version's own diff touches (its parents' tree against its tree), the entry before (in the parents' tree) and after (in its tree) must be the same in both versions; an entry is the file's content id, executable bit, a symlink's target, or absence. Paths compare exactly here; `ignore` and `unchanged` patterns match ASCII case-insensitively, as every policy pattern does. A version whose every such path is the same is **rebased**, or **carried** when every move since was an R3.11 carry; one that differs somewhere is **amended**. Comparing the entry before as well as after is what makes this a test of the diff a person read: a destination edit merged cleanly into one of the change's files, or a rebase conflict resolved by keeping the change's own file, changes what lands, so it counts as an edit (S-346). A version Reef cannot read, that is conflicted, or whose diffs pass 10,000 touched paths together, is **unread** and carries nothing. When more than 100,000 paths differ between the two trees, a rule with `unchanged` does not apply (`moved`), and the other rules are judged as usual.

A rule **applies** to a version when the version was compared whole, every path the change's diff differs at matches the rule's `ignore`, no path the rule's `unchanged` matches differs between the two trees, and its `when` holds. Then, for each `[[require]]` pair and each sign-off rule:

| On the judged tree | On an allowed earlier version | Result |
| --- | --- | --- |
| a trusted verdict | anything | the judged tree decides |
| none | newest trusted verdict across the allowed versions `pass` | carried |
| none | that newest verdict `fail` | missing |
| a person's sign-off the rule counts, or their fail at any presence | anything from that person | the judged tree decides for that person |
| fewer sign-offs than `count` | another person's newest verdict across the allowed versions is a pass the rule accepts | carried, toward `count` |

Trusted means what it means on the judged tree: the requirement's attestor sets (key status at witness time, presence under the destination's `[passkeys]` now, self exclusion, each set's `when`), or a sign-off rule's members and presence (S-347). Nothing is copied or re-signed: the object stays on its tree, and the record names the version.

Only a version some rule's paths allow is read, and only the kinds of those rules: its objects join `evidence` with `transferred_from` set to its tree, so CEL can see them, even when that rule's `when` later turns out false. A version whose diff changed outside every rule's `ignore` adds nothing. Earlier versions' objects have their own budget of 10,000 that count, apart from the judged tree's; past it, none is read and a diagnostic says so.

- **`ignore`** names paths whose edits do not stop the rule, for evidence only. A rule that names a sign-off kind cannot have it, since a person did not read the new lines: a sign-off follows only an unchanged diff (S-343).
- **Built-in sign-off rules** read only the judged tree: `builtin:owners` (a change to the policy file itself), `builtin:resolution` and `builtin:budget` are each a person's act on one exact tree, on one diff.
- **Where it applies**: wherever the change's own tree is judged, so the gate, a batch's judgment of each member's submitted tree, the automatic service and `reef policy eval` agree. Never in a batch's tested evaluation, which takes only the submitted tree's own objects ([Evidence transfer](#evidence-transfer)), nor in simulation. Landing from the web UI still needs a sign-off with a touch on the exact commit it lands ([identity](identity.md#approving-a-sign-off)). `EvaluatePolicy` at an older operation (`at_operation`) offers no earlier versions, so a replay of an evaluation that a carried sign-off or check allowed reads that rule as unsatisfied; the landing's stored evaluation records what counted.
- **The record.** Each carried pair or sign-off is in its rule's `transferred` with the version's `commit` and its `edit` (`rebased`, `carried`, `amended`), and the evaluation's `earlier` lists every version offered with each `from = "earlier"` rule's verdict and why not: `unread`, `edited` (the diff differs at `path`), `moved` (`path`, which `unchanged` matches, differs), `condition`, `error` or `input`. `reef policy eval` and `reef land` print one line per version, such as `earlier 1a2b3c4d5e6f (rebased): reviewed carried signoff, lint`, and the proposal view says, for each version, whether its sign-offs and checks count here and why.
- **Several rules** may name a kind; for each version, the first that applies, in file order, is recorded. A kind no `[[require]]` or sign-off rule counts loads with a warning.

The comparison covers the change's own files, not what they call (S-344). Name only per-file checks, and sign-offs where the owners accept a review of the diff alone. Do not name a build, a test suite or a type check: their verdicts depend on the base, which a rebase moves. A rule cannot name R3.22's `behavioral-diff`, which is a load error: its requester chooses its base, so a diff of an earlier version's tree against the judged commit's parent would read as on the judged base. Leave a sign-off kind out where the owners want a person to look again after any rebase. For a build or a test suite, whose verdict depends on the base and other targets, use `from = "unaffected"` instead ([Unaffected targets](#unaffected-targets)).

### Unaffected targets

A `[[transfer]]` rule with `from = "unaffected"` (R3.18) lets a trusted pass on a related tree stand for each target the diff between that tree and the judged one cannot affect. It is for builds and test suites, whose verdicts depend on other targets, and for the price of that soundness it asks the owners to declare what each target depends on.

```toml
[targets]
test = ["crates/*/Cargo.toml"]

[[require]]
name = "tests"
kinds = ["test"]
attestors = ["ci"]

[[transfer]]
name = "unaffected-crates"
from = "unaffected"
kinds = ["test"]
unchanged = ["Cargo.lock", "Cargo.toml", "rust-toolchain.toml"]   # optional: a change here runs every target
ignore = ["**/*.md", "docs/**", ".github/**"]                     # optional: a change here affects no target
mode = "enforce"                                                   # optional; "report" computes and counts nothing
when = '!change.paths.exists(p, p.startsWith("crates/reef-testing/"))'   # optional

[transfer.uses]                        # target pattern -> the target patterns it depends on
"crates/reef-api" = []
"crates/reef-lib" = ["crates/reef-api"]
"crates/reef-daemon" = ["crates/reef-lib", "crates/reef-api", "crates/reef-symbols"]
"crates/reef-vcs" = ["crates/reef-daemon", "crates/reef-client"]   # its tests start the daemon
```

**What a target is affected by.** For one rule, kind and related tree:

1. A target is affected when a changed path lies in it. A target's directory is a component prefix of the path, ASCII case ignored; `.` contains every path, and a path in nested targets affects each of them.
2. A target is affected when a file inside it holds a recorded call site of a definition the change added, removed, changed or moved. The symbol index supplies these; it can only add a target, never remove one.
3. A target is affected when it uses an affected target, to a fixed point. `[transfer.uses]` is that declaration: a target's dependencies are the values of every key it matches. A target no key matches depends on every target, so a rule with no table reuses only when no path changes at all.
4. Every target is affected when the two trees were not compared whole, a changed path matches `unchanged`, a changed path that is not `ignore`d lies in no target, the kind is a whole check and anything not ignored changed, or the symbol index could not answer.

A change to `crates/reef-lib` therefore runs `reef-lib`, every target whose `uses` reaches it, and any other target that recorded a call to what it changed. A recorded call from a target whose `uses` entry does not name the callee's target adds a diagnostic naming both, so the owners can fix the table.

**The symbol index's part.** The index gates reuse, and it never decides it alone. Its state for the judged tree is one of:

| State | When | Result |
| --- | --- | --- |
| `followed` | the tree's index is `COMPLETE`, at most 1,000 files differ, every changed name's lookup fit | callers listed; reuse may happen |
| `not_indexed` | the index did not reach `COMPLETE` within the wait | the full set |
| `disabled` | `[symbols] enabled = false` | the full set |
| `too_many_files` | more than 1,000 files differ | the full set |
| `capped` | a name or symbol has more than 10,000 references in the judged tree, more than 5,000 names, or more than 10,000 callers | the full set |
| `failed` | the index or a blob read failed | the full set |

The index records calls by name, method, macro use, `new`, `extends` and type identifiers, but not calls inside a macro's arguments, a function passed as a value, an import, a JSX element or handler, a decorator's effect, or a call across a process boundary. Most Rust test assertions call the code under test inside `assert!` macros, so the index would miss them. That is why changed paths and `uses` decide, and the index only adds targets: over-matching costs runs, never soundness.

**Writing `uses`.** For Cargo, list each crate's path dependencies and dev-dependencies, as `cargo metadata --no-deps` reports them. A test that starts another crate's binary, reads its files or calls a service needs an entry too: `crates/reef-vcs` depends on `crates/reef-daemon` because its tests start the daemon. Start with `mode = "report"` to see what the table would reuse before it counts, and watch for the missed diagnostic below.

**`ignore` and `unchanged`** mean what they mean for `from = "earlier"`: an `ignore`d path affects no target, and a changed `unchanged` path (a lockfile, the toolchain, a build configuration) affects every target. A path in both stops the rule: `unchanged` wins, so `ignore` can never hide a lockfile or toolchain change. A `mode = "report"` rule computes and reports its selection, counts its would-be reuses, and never satisfies a pair, so the evaluation still asks the executor for every affected target.

**Which trees are offered.** The daemon offers at most eight related trees, deduplicated by tree and never the judged one: each parent of the judged commit; a batch's other trials and its members' submitted trees; the commits the change's own proposal round recorded; the destination's head and its newest landed heads. A target reused at one landing has no evidence on that landing's tree, so a target untouched for many landings runs again at least once per eight landed heads of its destination.

**The record.** Nothing is copied or re-signed: the object stays on its own tree. Each reused pair is in its rule's `transferred` with `from = "unaffected"`, the tree, the commit, the relation (`parent`, `trial`, `member`, `version` or `destination`) and the rule, and its object is in the rule's `evidence_ids`. The evaluation's `cached` lists each tree offered and, per rule and kind, its selection: how many targets, which are affected and why (`path`, `calls` or `uses`), why every target is (`full`, with `unread`, `unchanged`, `outside`, `whole` or the symbol state), and how many pairs it reused. Cached objects never count toward the judged tree's 10,000 trusted objects nor an earlier version's budget; they have a budget of their own across all cached trees.

Two diagnostics catch a wrong table:

- A recorded call from a target whose `uses` entry does not name the callee's target names the target, the name and the callee's target, and asks for the entry.
- When the judged tree's own run fails a pair that a related tree's newest verdict passed, the diagnostic names the target and the tree, because a dependency is missing from the table or that pass was flaky. It fires in both modes.

A failure never reuses, a newer fail beats an older pass, and the judged tree's own verdict always decides. A sign-off kind and `behavioral-diff` are load errors: a sign-off is a person's reading of one tree, and a behavioral diff is measured against a base its requester chose.

A `reef-policy.toml` with `from = "unaffected"` is `invalid_policy` to an older daemon.

## Targets

A `[targets]` table (R3.19, [ADR 0102](adr/0102-per-target-evidence.md)) scopes an evidence kind to the targets of a tree, so a passing test target on a tree is one object and results from different jobs, rounds and batches compose:

```toml
[targets]                                  # evidence kinds checked per target
test = ["crates/*/Cargo.toml"]             # marker-file patterns; each match's directory is a target
build = ["crates/*/Cargo.toml", "tools/*/Cargo.toml"]
```

A **target** of a kind is a directory of the tree that holds at least one file the kind's patterns match, named by its path from the root (`crates/reef-lib`), or `.` for the root. The marker file names the directory; the directory is the target. Use the name in evidence's `target` and in an executor job's `targets`; the reference executor already takes a directory (`targets = ["crates/*"]`, `run_target = [..., "{target}/Cargo.toml"]`, [executor](executor.md)). A target's name must also match the executor's `target_pattern`, the reference executor's default being `^[A-Za-z0-9._/:@+=-]{1,512}$`, which rejects spaces and most punctuation; a directory whose name an executor refuses leaves its pair missing, so a batch can end `unavailable` ([landing](landing.md)). Reef's own check is only the evidence format's, 1 to 512 bytes with no control character ([evidence](evidence.md)).

- **Keys** are evidence kinds; a sign-off kind is a load error, since a sign-off is a person's judgment of one tree, not of a target, and so is `budget`, a person's raise ([Compute budgets](#compute-budgets)). **Values** are 1 to 256 path patterns, compiled as `paths` are, and each must name a file: a pattern whose last component is `**`, or that ends in `/`, is a load error. At most 64 kinds fit, as in `[groups]`. A kind no `[[require]]` names loads with a warning: its targets are never required.
- **The tree decides.** The daemon reads the targets from the tree whose evidence it judges: a change's own tree at the gate, in `reef policy eval`, and when a batch judges a change itself; the tested tree for a batch's tested evaluation. A change that adds a crate adds a target, and one that deletes a crate's marker removes it, so the diff shows why a target stopped being required (S-325). Owners who need more put a `[[signoff]]` on the marker paths.
- **What a `[[require]]` needs.** For a kind in `[targets]` and a rule with no `targets` of its own, one verdict for each target of the judged tree; a rule that lists targets keeps its own list. For each pair, the newest trusted `pass` or `fail` by witness time decides, a fail winning a tie. A **whole-check object** (no target) stands for every target of its kind, and a newer object on one target overrides it there; conversely a newer whole-check object overrides earlier per-target ones. A per-target object satisfies only its own target's pair and never a different target.

| The input's set for the kind | Required | Diagnostic (`targets` rule) |
| --- | --- | --- |
| a matching set, not `cut`, with targets | each target | none |
| a matching set with no targets | the whole check | `no file on this tree matches [targets] <kind>: the whole check is required` |
| a matching set that is `cut`, over 1,000 targets, or names an empty one | the whole check | `kind <kind> has more targets on this tree than Reef reads (at most 1,000), or they could not be read: the whole check is required` |
| no matching set | the whole check | `kind <kind> is checked per target, but the input has no target set for its patterns: the whole check is required` |

- **Finer objects count for nothing.** An object whose target names no pair (`crates/a#clippy`, `crates/a/parser::tests::empty`) neither satisfies nor fails a pair; it is kept and listed. An object with a whole check is its signer's verdict on every target of its kind, so an executor or CI system that runs a subset must sign per target (S-324). A set counts only under its own patterns: one computed for another policy, a stale input or a forged `--input` is inert (S-327).
- **Each missing target is asked of an executor.** The gate and a batch build one job per kind from the pairs still missing, so a job that runs out of budget part way leaves its passed targets standing and the next request asks only for the rest.
- **Bounds.** A kind reads at most 1,000 targets, and the walk stops past 10,000 marker files; past either, the whole check is required. Per-target objects count toward the evaluator's 10,000 trusted objects: kinds × targets × reruns must stay under it, or every evaluation of the tree blocks until R3.18 or the follow-up that counts only the newest object per pair (S-328). A pattern that starts with `**` reads the whole tree once, and the result is cached per repository, tree and policy.

A Rust workspace with a crate per marker, and a JavaScript monorepo with a package per marker:

```toml
[targets]
test = ["crates/*/Cargo.toml"]

[[require]]
name = "tests"
kinds = ["test"]
attestors = ["ci"]
```

```toml
[targets]
test = ["packages/*/package.json"]

[[require]]
name = "tests"
kinds = ["test"]
attestors = ["ci"]
```

To try a table offline, run `reef policy check --input FILE` with a `targets` list in the input, as `reef schema policy input` describes.

## Compute budgets

A `[budgets]` table (R3.20, [ADR 0103](adr/0103-compute-budgets.md)) caps the executor time the landing service asks for. It charges only the jobs the landing service asks executors for, as `reef-landing`: a proposal's own checks (R3.45) and a batch's trial (R3.14), every retry included. A job submitted by hand (`reef job submit`, `SubmitJob`) is never charged and never refused (S-331).

The time is the daemon's own measure: a job's `elapsed_ms`, the sum over its attempts from each claim to its end, and a running attempt's time so far, on the queue's clock. Queued time is not charged, and the executor's reported `usage` is never read: it is the executor's word (S-332). A batch's trial is charged to every member of the prefix it tested, and its time is shared equally among them, so the members' shares add up to what the repository pays.

- `proposal`: one change's current round, every revision of it, and its share of each batch that tested it. A new round (proposing a withdrawn or declined change again) starts at zero, so an agent can withdraw and re-propose to reset the proposal cap; the agent and repository caps still bind, and a destination that sets only a `proposal` cap is bounded by the jobs already open (S-329).
- `agent`: one agent's proposals over the last 24 hours. The agent is the proposal's agent label (`lifecycle.proposed_by_agent`); without one, `session:<id>` for a proposal whose actor is an agent; a person's proposal has none, and no agent cap applies to it. The label is declared, so an agent can change it or propose from a new session to escape its cap; the repository cap still binds (S-329).
- `repository`: every charged job in the repository over the last 24 hours.
- `presence`: what a person's raise needs, `none` or `user_verified`, as everywhere else.

Durations are `"<n>m"` or `"<n>h"`, from `"1m"` to `"1000h"`. A key that is absent sets no cap; a table that sets none loads with a warning. Under `[landing] checks = "proposal"` the landing service asks executors for nothing, so `[budgets]` does nothing there and loads with a warning. The window is rolling: a job counts while it is open or finished less than 24 hours ago, so a held proposal reopens as old jobs age out, not at midnight. The caps are the destination's, as every gate rule: the repository's usage is compared with the destination's `repository` cap, so two destinations with different caps each judge their own proposals by their own.

A cap is **spent** when the time charged reaches it. `builtin:budget` then holds the change at the gate and in its automatic status:

| Where | What happens |
| --- | --- |
| R3.45, the proposal's own jobs | No new job is asked for; its status is `budget`. Jobs it already asked for still run. |
| R3.45, a member below a waiting head | No new job is asked for it. |
| The gate (`reef land`, the automatic service queueing) | Blocked, reason `policy`; `reef land` exits 5. |
| `reef policy eval` | The same `builtin:budget` result, so an agent learns why before it asks. |
| A batch already formed, its trials and bisection | Unchanged: work in flight finishes, and its evaluations do not measure the budget. |
| Jobs by hand | Unchanged. |

A person lifts every cap for one tree with `budget` evidence on that tree: kind `budget`, result `pass`, a bound key with actor `human` and a `person` identity, and `[budgets] presence` when it asks for one. It is not a sign-off (R3.21's `signoff_kinds` does not include it), it covers one tree, so a new revision needs a new raise, and it is the only way to reopen a spent proposal cap. A policy cannot name it as a check's evidence or a sign-off: `budget` in `[[require]] kinds`, as a key of `[targets]`, or in `[[transfer]]`, `[[signoff]]` or `[[independent_tests]]` `kinds` is a load error. A CEL expression still sees a raise, a person's passing evidence of kind `budget`, so a rule that accepts any human pass also accepts a raise: name the kinds it means in `e.kind`. Owners raise the caps for everyone by editing `[budgets]`, which lands alone.

`builtin:budget` reports the figures: `proposal 12m of 2h, agent beta 1h 5m of 8h, repository 3h of 24h`, only the caps set and the agent part only when there is one. A spent cap with a raise reads `spent (proposal 2h 4m of 2h); raised for this tree by alice`; without one the rule is unsatisfied, `missing` names each spent cap as a need of kind `budget` and target `proposal`, `agent` or `repository`, and its message is the raise to run. The rule is reported only when the policy has `[budgets]`, so every policy without the table evaluates as before. `reef policy eval -r <change>` shows the numbers the daemon measured, and `reef policy eval --input-json` shows them as the input (`budget.measured` is false where no daemon measured it). To see numbers before a cap is spent, add a free rule such as `expr = 'budget.proposal_ms < 3600000'` with a message.

A spent **proposal** cap is needs-you-now in the triage inbox, since only a person can lift it ([inbox](inbox.md)). A spent **agent** or **repository** cap is watching: it reopens by itself as jobs leave the window, and a spent repository cap holds every proposal in the repository (S-333).

## Free rules

`[[rule]]`'s `when` (optional) and `expr` are CEL over the whole input. `when` false: `not_applicable`. `expr` true: `satisfied`; false: `unsatisfied` with the rule's `message`; any other value, or any error at run time: `error`, with the error's text. The `when` of a `[[require]]`, `[[forbid]]` or `[[signoff]]` works the same way: one that errors, or yields anything but a boolean, makes its rule `error`.

## The input

What a policy sees about one change, built by the daemon. `reef schema policy input` prints it as JSON Schema; `reef policy eval --input-json` prints a real one, and `reef policy check --input FILE` evaluates a policy over a file of it, offline. Strings for enumerations, integers (never unsigned) for counts and times in milliseconds since the Unix epoch, and no `null`: an absent value is an empty string, zero or an empty list.

| Variable | What |
| --- | --- |
| `change` | `id`, `commit`, `tree`, `parents`, `description`, `author.name`, `author.email`, `empty`, `conflicted`; `paths`, every touched path, sorted (a rename contributes both); `files`, each `{path, old_path, status, binary, too_large, lines_added, lines_removed, size}` with `status` one of `added`, `modified`, `deleted`, `renamed`, `copied`; `lines_added`, `lines_removed`; `resolutions`, the conflicts the change resolved (R3.28, R3.29), each `{assignment, tier, attempts, limit, approval, resolver_actor, conflicted_commit, escalated}` |
| `evidence` | the evidence on `change.tree` whose signature verifies (a `behavioral-diff` object only when it is against `behavior_base`), by witness time then id: `id`, `digest` (`gitTree` or `reefTree`, the subject's digest key, ADR 0128 decision 16), `kind`, `result` (`pass`, `fail`, `error`), `target`, `started_at`, `finished_at`, `added_at` (the witness time), `added_by_agent`, `artifacts` (`{name, sha256, media_type, state, size}`, `state` one of `stored`, `collected`, `absent`), `annotations`, `key` (below), `fresh` and `job` (whether an executor job accepted it fresh, R3.05), `self`, `attestors`, `transferred_from` (the submitted tree a landing took it from, R3.15, or an earlier version's tree, R3.48; empty on the judged tree), `behavior` (a `behavioral-diff` object's counts, R3.22: `{base_tree, tests, base_tests, newly_failing, newly_passing, newly_skipped, added, removed, unchanged}`; zero and empty for any other kind) |
| `provenance` | every provenance record of `change.id`: `id`, `commit`, `tree`, `workspace`, `session`, `sequence`, `kind`, `agent`, `recorded_at`, `model`, `harness`, `task`, `instruction_sha256`, `client_session`, `signature` (`valid`, `invalid`), `key` |
| `groups` | the policy's `[groups]`, from name to members as written |
| `batch` | at landing only (R3.14): `{id, size, position, tree, commit}`, the batch the change lands in, its position from 1, and the tested tree and the trial commit carrying it (empty when none was needed); empty at the gate, in `reef policy eval` and in simulation |
| `stack` | the stack being judged (R3.24), bottom first: `{size, position, changes}`, each change `{id, commit, tree, position, conflicted, paths, paths_total, records, sessions, client_sessions, agents, models, actors}`. `paths` is sorted and at most 10,000, with `paths_total` counting them all; `records` is 0 when Reef recorded no author, and 0 for a stack member whose records Reef could not all read; the lists are the distinct values of those records, sorted. `EvaluatePolicy` without `stack` reports a one-change stack here; simulation leaves it empty, which the evaluator reads as a stack of one |
| `budget` | what the landing service has spent on the change (R3.20, [Compute budgets](#compute-budgets)): `{measured, proposal_ms, agent, agent_ms, repository_ms}`, the change's round, the agent it counts against (a label, `session:<id>`, or empty for a person's proposal), and the agent's and the repository's time over the last 24 hours, in milliseconds. `measured` is true in `reef policy eval`, at the gate and in the automatic service when the policy has `[budgets]` or reads `budget`, and false in a batch's tested evaluation, in simulation and by default |

`evidence.digest` is the subject's digest key, `gitTree` or `reefTree` ([ADR 0128](adr/0128-reef-object-backend.md) decision 16); the key decides the id's algorithm, never its length. A policy that wants only BLAKE3-bound evidence on a Reef-backend repository can write an attestor `when = 'e.digest == "reefTree"'`.

On a Reef-backend repository converted from git, some results and commit names may be known only through the migration's record, not a checked pair. Such a result is never a `pass`, and `--input-json` shows it with `record_only` (a provenance record with `recorded_commit` or `recorded_tree`). It may block and never satisfies: the policy is evaluated without those facts and with them, and the stricter answer stands in every part, since a condition can turn on a fact in either direction. A reason only the second evaluation gave names the record-only result. CEL never sees these three fields.

A `key` is `{id, status, identity, identity_id, identity_kind, actor, agent, session, presence, passkey, passkey_origin, custody, authority, issuer_kind, oidc_issuer, oidc_subject}`: `status` one of `unbound`, `bound`, `expired`, `revoked`, `invalid`, judged at the object's witness time; `identity_kind` `person` or `ci`; `actor` `human`, `agent` or `executor`; `presence` the key's effective presence under this policy, `none` or `user_verified` ([Pinned passkeys](#pinned-passkeys)), set before any rule or CEL expression reads it; `passkey` the fingerprint of the passkey that verified a `user_verified` key and `passkey_origin` the origin its touch ran at, both empty otherwise; `issuer_kind` `reef-daemon`, or `sigstore` for a keyless key, whose `oidc_issuer` and `oidc_subject` are its Fulcio certificate's (empty otherwise).

- **Evidence is filtered before CEL, not trusted by it.** Objects whose signature does not verify are counted, not shown (`evidence_ignored`). Every object some attestor set or sign-off rule accepts is kept, up to 10,000 (more is `builtin:input`'s error, which blocks); the rest are kept newest first up to 1,000, so junk on a tree cannot push trusted evidence out of view (S-94). Objects from a change's earlier versions (R3.48) have their own budget of 10,000 beside these ([Across an edit](#across-an-edit)). The daemon reads at most the newest 20,000 objects of a tree, and an object's annotations only when they are at most 16 KiB as JSON (otherwise `{}`, so a condition over them fails and blocks).
- **Provenance**: every record of the change, up to 10,000; more is `builtin:input`'s error.
- **The stack** (R3.24): at most 32 changes, each with at most 10,000 paths (a larger one has `paths` cut and `paths_total` counts them all); more changes, or a stack that does not contain the judged change, is `builtin:input`'s error. The judged change is judged on its own paths, up to the 100,000 above, never on its cut copy.
- **No clock.** Nothing in the input is "now", and identity status is judged at each object's witness time, so an evaluation depends only on the policy's bytes and the input.
- **Limits**: at most 100,000 touched paths; a larger change is `builtin:input`'s error.
- **`transfer`** (R3.15): what a landing's tested evaluation offers for `[[transfer]]`; CEL does not read it ([Evidence transfer](#evidence-transfer)).
- **`earlier`** (R3.48): the change's earlier versions, offered where its own tree is judged; CEL does not read it ([Across an edit](#across-an-edit)).
- **`targets`** (R3.19): each `[targets]` kind's target set on the tree the evidence is about; CEL does not read it ([Targets](#targets)).
- **`change.state` and `landing`** (R3.13). `change.state` is the change's lifecycle state (`draft`, `proposed`, `queued`, `landed`, `declined`, `withdrawn`, `superseded`); inside a landing it is `queued`. `landing` is `{destination, destination_commit, rebased, overlap, overlap_total}`: the bookmark the change lands onto, its head, whether the change is rebased onto it (false for a fast-forward), and the paths both the change and the destination changed since the change's parents (at most 1,000, sorted). `reef policy eval` fills it from a preview onto the policy revision (`trunk()` by default, or `trunk()` for `--policy-file`); `reef policy simulate` judges each landing on its own tree (`rebased: false`).
- **`behavior_base`** (R3.22): the tree a `behavioral-diff` object must be against in this evaluation: the change's single parent's at the gate, in `reef policy eval` and in simulation, and the destination head's in a batch's tested evaluation ([landing](landing.md#what-is-checked-on-the-batchs-tree)); empty for a merge, a change on the root, or a change whose parent's tree is conflicted. CEL does not read it. A `behavioral-diff` object counts toward a `[[require]]` only when its `behavior.base_tree` equals it; any other is rejected as `other_base`. CEL's `evidence` holds a `behavioral-diff` object only when it is on that base too, so no expression reads a diff its requester aimed at another base. A change with no single parent whose tree is resolved (a merge, a change on the root, or a conflicted parent) has no base, and no behavioral diff can count for it: a `[[require]]` naming the kind gets a diagnostic, and the automatic service reports `needs` instead of asking. Such a change can get a counting diff once it is rebased onto the destination or its parent's conflict is resolved. To let merges land, scope the rule and ask a person instead, as in the recipe below; never scope it alone, or an agent could skip the diff by making its change a merge. A CI system signing behavioral diffs must sign them against the change's parent. A `[[transfer]]` of `behavioral-diff` applies only to a member's diff against the destination head's tree, which then stands for the combined tree, as any transferred verdict does.
- **`budget`** (R3.20): what the landing service has spent on the change ([Compute budgets](#compute-budgets)); `measured` is false in a batch's evaluations and in simulation. A policy that names a field or table this Reef does not know is `invalid_policy`, so a policy written for a later Reef fails closed on an earlier one: **upgrade daemons before policies**.

## CEL

Conditions and rules are [CEL](https://cel.dev), on [cel-rust](https://github.com/cel-rust/cel-rust)'s `cel` 0.15.0: the standard library and macros (`has`, `all`, `exists`, `exists_one`, `map`, `filter`), optional syntax (`a.?b`), and no extensions. There are no `duration` and `timestamp` types: times are integers. `matches` uses a linear-time regex engine; Reef compiles each pattern once per evaluation, with at most 256 KiB of compiled program and at most 64 distinct patterns (a literal pattern is checked when the file loads). Reef's glob functions take at most 256 patterns a list and 64 distinct lists an evaluation.

Reef adds four functions, all pure:

| Function | Means |
| --- | --- |
| `glob(path, pattern)` | `path` matches the glob `pattern`, by the file's glob rules |
| `any_glob(paths, patterns)` | some path matches some pattern |
| `all_glob(paths, patterns)` | every path matches some pattern |
| `matching(paths, patterns)` | the paths that match, in order |

Each expression sees some of the variables: a `[[require]]`, `[[forbid]]`, `[[signoff]]`, `[[independent_tests]]` or `[[rule]]` expression sees `change`, `evidence`, `provenance`, `landing`, `batch`, `stack`, `budget` and `groups`; an attestor set's `when` sees `e` and `groups`; a `[[conflicts.rule]]`'s `when` sees `conflict` (`{change_id, paths, sides: [{change_id, identity, agent}]}`) and `groups`.

### The static check

cel-rust has no type checker, so Reef checks every expression when the file loads and refuses, with its line and column:

- an identifier that is neither a variable of the expression nor bound by an enclosing macro;
- a field selected on a value of known shape (the input's, followed through selections and through the elements of a macro's list) that the shape does not have, such as `change.pahts` or `change.files.all(f, f.lines)`. Below `annotations`, nothing is checked;
- a call to a function that is neither the standard library's nor Reef's, and a literal pattern that does not compile;
- a macro over a map (`groups`, `annotations`, a map literal), whose iteration order cel-rust leaves undefined, and `map` or `filter` over anything not known to be a list (`dyn(...)`, a value under `annotations`), since their results expose that order;
- a message literal (`Foo{a: 1}`);
- an expression over 8 KiB of source, over 1,000 nodes once its macros are expanded, or nested deeper than 48 (brackets, unary operators and `?` together, counted from the text).

What the check cannot see, such as a wrong type or a missing key under `annotations`, fails at run time as the rule's error, which blocks.

### The cost bound

cel-rust tracks no cost either, so before each expression runs Reef computes an upper bound on what it costs over this input, exact about the input's sizes and the same on every run:

- every node costs 1. Each node also has a size bound: the longest list and the widest string it can be or hold, read from this input (the longest list and widest string at a path, at any depth) or worked out (`a + b` adds both; `map` holds what its step produces). `+` costs the size of its result; comparisons, `in`, `contains`, `startsWith`, `endsWith`, `matches` and Reef's functions cost their operands' sizes; a string's size is its bytes over 4, a list's its length. So a value that doubles at each step is charged for doubling;
- a macro costs its list, its accumulator and its result once, plus the list's bound times the cost of its loop condition and step (appending to `map`'s or `filter`'s result costs the element, not the list);
- a list's bound is: a literal's length; for a selection from a variable or a macro's element of known shape, the longest list at that path in this input (`change.paths`: its length; `e.artifacts`: the most artifacts that object has, since an attestor set's `when` is bounded over the one object it runs on); for `map`, `filter` and `matching(x, ...)`, its list's bound; for `a + b`, the sum; for `c ? a : b`, the larger; numbers and booleans have none; and for anything else, the input's total list elements and widest string plus the expression's literal ones.

An evaluation waits its turn behind at most three others in one daemon. An expression over **10,000,000** is not run and is its rule's error ("cost 3.2e9 over 1e7"); the sum over one evaluation is bounded at **50,000,000**, past which every remaining expression is an error. These numbers are part of format 1, so two implementations agree on what is too costly. A rule over an unknown-shape list is charged the whole input: write path rules with the tables or `any_glob` rather than nested macros over `change.paths`.

## The result

| Decision | Means |
| --- | --- |
| `allow` | every rule is satisfied or does not apply |
| `block` | some rule is unsatisfied or errored |
| `no_policy` | the policy revision has no `reef-policy.toml` |
| `invalid_policy` | the file does not load; `diagnostics` has every problem |

Every rule is evaluated and reported, so a blocked change sees every reason at once: the built-in rules first (`builtin:input`, the input was within its limits; `builtin:conflicts`, the change's tree has no conflict; `builtin:description`, a change landing on a summarized or pushed branch has a description; `builtin:policy-file`; `builtin:owners`; `builtin:resolution`, below), then the file's in file order. A rule result has its `status` (`satisfied`, `unsatisfied`, `not_applicable`, `error`), a `message`, the touched `paths` it is about (at most 20, and `paths_total`), the `missing` and `failed` evidence (each `{kind, target, attestors, evidence_ids}`), the `signoff` it needs and has, the `evidence_ids` that satisfied it, and `transferred`, the pairs a landing's tested evaluation took from the submitted tree, and the pairs and sign-offs carried from an earlier version, with its `commit` and `edit`. The evaluation's `earlier` lists each earlier version offered, with each `from = "earlier"` rule's verdict ([Across an edit](#across-an-edit)). **Everything fails closed**: a rule that errors blocks, and nothing means "allow because the policy could not tell". `reef schema policy evaluation` prints the shape.

### Conflict tiers

`[conflicts]` and `[[conflicts.rule]]` are not part of a change's evaluation: the daemon looks each conflict's tier up from them, with the policy at `trunk()`, and applies it ([conflicts](conflicts.md#tiers-and-attempts), R3.28). For a conflict, the first `[[conflicts.rule]]` whose `paths` match one of the conflict's paths (or that names none) and whose `when` holds gives the tier and attempt cap; else `[conflicts]` does (`approve` and 3 without the table, or without a policy). A `when` that errors, or an invalid policy, gives the strictest tier, `ask`. A rule's `when` sees `conflict`: `{change_id, paths, sides}`, each side `{change_id, identity, agent, actor}`, filled only for a `verified` side (a label proves nothing). `reef policy check --input` with `{"conflict": {...}}` prints the tier; `reef conflict show -r <rev> --policy-input` prints the input the daemon uses for a real conflict, its sides from their [provenance](conflicts.md#who-wrote-each-side).

### Building on conflicts

`[conflicts] ancestors` is how many unresolved conflicts a change may rest on through Reef: `CreateWorkspace`, `MoveWorkspace` and `EditFiles` with `new_on`, and `RebaseChange` onto a destination that brings unresolved conflicts, are refused past it with `CONFLICT_ANCESTORS` ([conflicts](conflicts.md#building-on-conflicts), R3.30). It is 0 to 32, default 1 even with no policy file, and 0 when the policy at `trunk()` does not load, the strictest. A conflict counts when it is a mutable commit that introduces a conflict jj stores; inherited ones count once, and the change the operation names is never counted. An operation on a clean base reads no policy.

### Built-in rules

**`builtin:budget`** (R3.20) is reported only when the destination's policy has `[budgets]`, right after `builtin:resolution`, and every policy without the table evaluates as before. It is `not_applicable` where the daemon did not measure the budget (a batch's tested evaluation, simulation); otherwise it names the figures, or, when a cap is spent and no person raised the tree, it is unsatisfied with a need per spent cap and the raise it needs (kind `budget`) ([Compute budgets](#compute-budgets)).

**`builtin:resolution`** (R3.28) applies to a change with a resolution whose landing needs approval (`change.resolutions[].approval`: an `approve` or `ask` conflict, one resolved while it waited for a person, or one its resolver escalated, by anyone but a person). It is satisfied by one `signoff` evidence on the change's tree from any person: `pass`, a bound key with actor `human` certified for a `person` identity, as `[[signoff]]` counts them (an agent's sign-off never does). A repository that wants particular approvers adds its own area: `[[signoff]]` with `when = 'change.resolutions.exists(r, r.approval)'` and its `groups`. An escalated resolution's message names the question its resolver asked ([conflicts](conflicts.md#what-to-build-or-how)). In a stack, a sign-off on a member above counts, as for every sign-off.

## Simulating a policy

Before a policy change lands, `reef policy simulate` shows what it would have done to recent history: it evaluates a proposed policy over recent landings, beside the policy in force, and reports which landings it would have blocked and why ([ADR 0062](adr/0062-policy-simulation.md)).

```sh
reef policy simulate                                  # ./reef-policy.toml over the newest 20 landings
reef policy simulate --policy-revision @ --limit 200  # the policy a change proposes, over 200
reef policy simulate -r 'trunk()~30..trunk()' --all   # every landing of a window, allowed ones too
reef policy simulate --no-baseline -o json            # the proposed policy's decisions alone
```

- **The proposed policy** is `./reef-policy.toml` by default, read by the CLI and sent as text; `--policy-file FILE` names another, and `--policy-revision REV` reads the one at a revision, such as a change that edits it. A proposed policy that does not load is an error (exit 2) listing every problem, as `reef policy check` lists them; nothing is evaluated.
- **A landing**, until the landing service records landings (R3.13), is a commit that reached the destination: every ancestor of `trunk()` but merges and the root, newest first (`::trunk() ~ root() ~ merges()`), each judged as its own change exactly as `reef policy eval -r <commit>` judges it, with the evidence on its tree and its provenance as they are now. A merge is left out because what R3.07 judges of it is its diff against its merged parents, its conflict resolution; the commits it merged are in the window. `-r REVSET` names any other window: `-r 'first_ancestors(trunk(), 50)'` for the first-parent line, `-r 'ancestors(trunk()) & committer_date(after:"2 weeks ago")'` by time. R3.13 records landings, with the evidence they used and the policy bytes; the window switches to those records in #246.
- **The baseline** is the policy at `trunk()` (`--baseline-revision REV` for another, `--no-baseline` for none), the same for every landing, so the report says what the proposed change to the policy changes. Each landing's outcome compares the two decisions, where blocked means anything but `allow`:

  | Outcome | Proposed policy | Baseline |
  | --- | --- | --- |
  | `newly_blocked` | blocks | allows |
  | `still_blocked` | blocks | blocks, or does not load |
  | `newly_allowed` | allows | blocks, or does not load |
  | `still_allowed` | allows | allows |
  | `blocked`, `allowed` | blocks, allows | no policy, or `--no-baseline`: nothing to compare with |

  The landings in the window did land; a baseline with no policy judged none of them, so it compares with nothing rather than "blocking" them all.
- **Missing evidence on history.** Each blocked landing lists its unmet rules, and `missing_evidence_only` marks a landing blocked only because evidence a `[[require]]` needs is missing (no trusted object at all, not a trusted failure). History usually lacks evidence: evidence binds to a tree, a forge's squash merge makes a new tree that no check ran on, and evidence on an old trunk commit expires after `[evidence] retention` ([evidence.md](evidence.md#retention)). So the summary counts those landings apart, and the other reasons (limits, forbidden paths, sign-offs, rules, failed evidence) are what a simulation over history tells you. The policy runs as written; nothing pretends the evidence was there, so each decision is the one `reef policy eval` would give. Identity status is judged at each object's witness time, as always, so a key revoked since with an earlier `--since` no longer counts.
- **Bounds.** The daemon answers a page at a time (`PolicyService.SimulatePolicy`, a READ call) and the CLI follows pages up to `--limit` landings (20 by default, at most 1,000). A page holds at most 100 landings (20 by default) and ends early after the landing whose evaluations, proposed and baseline, take its summed cost past 100,000,000 (twice one evaluation's bound), after the landing that takes the paths its landings touch past 200,000 or the evidence and provenance rows it reads past 50,000, or before its landings pass 3 MiB encoded. A landing too large for a page alone is `trimmed`: its full evaluations, and if need be its unmet rules' paths, are left out. A daemon reads at most two pages at once, each evaluation takes one of its four evaluation turns in turn, and later pages read the operation the first page read.
- **Output.** Text lists the landings the proposed policy blocks (`--all`: every landing) with each unmet rule's reason, then a summary ("20 landings: 7 would have been blocked (3 newly, 4 also by the baseline; 5 only for missing evidence); 13 allowed") and how many landings each rule blocked. JSON has every landing with both decisions, the outcome, the unmet rules and the cost, and `truncated` when `--limit` stopped short; `--evaluations` adds each landing's full evaluations. It exits 0 whatever it reports.

## Recipes

A product decision goes to the product owners: when a conflict's resolver escalated it, the sign-off comes from that group.

```toml policy
version = 1
[owners]
identities = ["alice"]

[groups]
product = ["alice", "bob"]

[[signoff]]
name = "product"
paths = ["**"]
when = 'change.resolutions.exists(r, r.escalated)'
groups = ["product"]
```

A person looks at an expensive proposal: a sign-off from a maintainer once a change's own round passes an hour of executor time.

```toml policy
version = 1

[owners]
identities = ["alice"]

[groups]
maintainers = ["alice", "bob"]

[[signoff]]
name = "expensive"
paths = ["**"]
when = 'budget.measured && budget.proposal_ms > 3600000'
groups = ["maintainers"]
```

A solo developer trusting their own machine: evidence from this daemon's executor, signing for them, certified by this daemon's authority (`reef identity authority show` prints its key id).

```toml policy
version = 1

[owners]
identities = ["alice"]

[attestors.mine]
identities = ["alice"]
actors = ["executor"]
authorities = ["5f0c4a6e2b3d9817c6e5a4f3b2d1c0e9f8a7b6c5d4e3f2a1b0c9d8e7f6a5b4c3"]

[[require]]
name = "tests"
kinds = ["test"]
attestors = ["mine"]
```

A team trusting only its CI identity, and only with a stored log; sign-off from a maintainer on CI configuration; no keys in the tree.

```toml policy
version = 1

[owners]
groups = ["maintainers"]
count = 2

[groups]
maintainers = ["alice", "bob", "carol"]

[attestors.ci]
identities = ["ci-main"]
identity_kinds = ["ci"]
when = 'e.artifacts.exists(a, a.name == "test.log" && a.state == "stored")'

[[require]]
name = "checks"
except = ["docs/**", "**/*.md"]
kinds = ["build", "test", "lint"]
attestors = ["ci"]

[[signoff]]
name = "ci-config"
paths = [".github/**"]
groups = ["maintainers"]

[[forbid]]
name = "keys"
paths = ["**/*.pem", "**/id_rsa", "**/id_ed25519", "**/.env"]
```

A team trusting only keyless evidence from its CI workflow on `main` ([identity.md](identity.md#keyless-sigstore)): the `ci-main` identity's OIDC match names the workflow, and a stolen Reef token cannot mint its keyless keys.

```toml policy
version = 1

[owners]
identities = ["alice"]

[attestors.ci]
identities = ["ci-main"]
issuer_kinds = ["sigstore"]
when = 'e.key.oidc_subject.endsWith("@refs/heads/main")'

[[require]]
name = "checks"
kinds = ["test"]
attestors = ["ci"]
```

Owners and release reviewers who sign off with a passkey: a change to the policy files, or to the release scripts and CI configuration, needs a maintainer's sign-off that their pinned passkey approved, from `reef evidence add --actor human --verified` or the web UI's **Sign off**. Each maintainer pins two passkeys, so one lost passkey locks nobody out.

```toml policy
version = 1

[owners]
groups = ["maintainers"]
presence = "user_verified"

[groups]
maintainers = ["alice", "bob"]

[passkeys]
alice = [
  { fingerprint = "3c9e0d5f6a7b8c9d0e1f2a3b4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f", origin = "http://reef.localhost:17333" },
  { fingerprint = "8091a2b3c4d5e6f708192a3b4c5d6e7f3c9e0d5f6a7b8c9d0e1f2a3b4c5d6e7f", origin = "http://reef.localhost:17333" },
]
bob = [
  { fingerprint = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef", origin = "http://reef.localhost:17333" },
  { fingerprint = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210", origin = "http://reef.localhost:17333" },
]

[[signoff]]
name = "release"
paths = [".github/**", "scripts/release*"]
groups = ["maintainers"]
presence = "user_verified"
```

Every commit of the change recorded with a bound, signed provenance record, and paths restricted to ASCII.

```toml policy
version = 1

[owners]
identities = ["alice"]

[[rule]]
name = "provenance"
when = 'change.files.size() > 0'
expr = 'provenance.size() > 0 && provenance.all(r, r.signature == "valid" && r.key.status == "bound")'
message = "every commit needs a signed, bound provenance record"

[[rule]]
name = "ascii-paths"
expr = 'change.paths.all(p, p.matches("^[ -~]+$"))'
message = "paths are ASCII"
```

Small changes land with less: tests only when code changed, and a size limit.

```toml policy
version = 1

[owners]
identities = ["alice"]

[attestors.local]
identities = ["alice"]

[[require]]
name = "tests"
kinds = ["test"]
attestors = ["local"]
when = '!all_glob(change.paths, ["docs/**", "*.md"])'

[limits]
max_files = 200
max_lines = 2000
max_file_size = "2MiB"
except = ["Cargo.lock"]
```

Conflicts in documentation resolve and land; anything touching the policy asks first.

```toml policy
version = 1

[owners]
identities = ["alice"]

[conflicts]
tier = "approve"
attempts = 3

[[conflicts.rule]]
paths = ["reef-policy.toml", "reef-checks.toml"]
tier = "ask"

[[conflicts.rule]]
paths = ["docs/**"]
tier = "land"
attempts = 5
```


Landings that never rebase: refuse a rebase, or a rebase over paths the destination changed. Under `[landing] checks = "batch"` a rebased landing's required checks run again on its batch's tree, so these are for repositories that want more than that, or use `checks = "proposal"`; `batch_max = 1` makes every landed tree exactly a tested one instead ([landing](landing.md#batches)).

```toml policy
version = 1

[owners]
identities = ["alice"]

[[rule]]
name = "fast-forward-only"
expr = '!landing.rebased'
message = "rebase onto the destination and run the checks again"

[[rule]]
name = "queued-changes"
expr = 'change.state == "queued" || change.state == "proposed"'
```

A summarized landed history whose every change carries a Developer Certificate of Origin sign-off, as `git commit -s` writes it (`reef describe --signoff` adds one for the daemon's `[identity]`). The projection never adds one itself: only the person signing certifies the DCO.

```toml policy
version = 1

[owners]
identities = ["alice"]

[history]
message = "summary"
trailers = ["change", "landing"]

[[rule]]
name = "dco"
expr = 'change.description.matches("(?m)^Signed-off-by: .+ <.+>$")'
message = "sign off the change: reef describe --signoff"
```

Hotfixes first, docs last: a person's wait counts most, a hotfix adds, and a documentation-only change gives way.

```toml policy
version = 1

[owners]
identities = ["alice"]

[priority]
human = 100

[[priority.rule]]
paths = ["hotfix/**", "crash/**"]
add = 50

[[priority.rule]]
paths = ["docs/**", "**/*.md"]
add = -20
```

Code and its tests must come from changes with no author in common ([Independent tests](#independent-tests)). A sign-off from a person is the way through when one agent wrote both.

```toml policy
version = 1

[owners]
identities = ["alice"]

[[independent_tests]]
name = "core-tests"
code = ["crates/**"]
tests = ["crates/*/tests/**", "crates/*/benches/**"]
```

Every changed test needs a person's sign-off, even when the code change needs none, and a new test file does not. This is R3.07's `[[signoff]]` over the test paths, with no second way.

```toml policy
version = 1

[owners]
identities = ["alice"]

[[signoff]]
name = "test-changes"
paths = ["crates/*/tests/**", "crates/*/benches/**"]
identities = ["alice"]
when = 'change.files.exists(f, f.status != "added" && any_glob([f.path], ["crates/*/tests/**", "crates/*/benches/**"]))'
```

No stack mixes two areas, in CEL over the `stack` input.

```toml policy
version = 1

[owners]
identities = ["alice"]

[[rule]]
name = "one-area"
expr = 'stack.changes.all(c, !any_glob(c.paths, ["web/**"])) || stack.changes.all(c, !any_glob(c.paths, ["crates/**"]))'
message = "a stack lands one area at a time"
```

A person signs off a change that removes or skips tests (R3.22). The second sign-off lets a merge land, which has no single parent to diff against: a person approves it instead.

```toml policy
version = 1

[owners]
identities = ["alice"]

[groups]
maintainers = ["alice"]

[attestors.ci]
identities = ["ci-main"]
actors = ["executor"]

[[require]]
name = "behavior"
kinds = ["behavioral-diff"]
attestors = ["ci"]
when = 'size(change.parents) == 1'

[[signoff]]
name = "tests-removed"
paths = ["**"]
when = 'evidence.exists(e, e.kind == "behavioral-diff" && "ci" in e.attestors && e.behavior.removed + e.behavior.newly_skipped > 0)'
groups = ["maintainers"]

[[signoff]]
name = "no-behavior-base"
paths = ["**"]
when = 'size(change.parents) != 1'
groups = ["maintainers"]
```

A Rust workspace where a crate's tests run only when it or a crate it uses changed: the owners declare the edges and start in report mode.

```toml policy
version = 1

[owners]
identities = ["alice"]

[attestors.ci]
identities = ["ci-main"]
identity_kinds = ["ci"]

[targets]
test = ["crates/*/Cargo.toml"]

[[require]]
name = "tests"
kinds = ["test"]
attestors = ["ci"]

[[transfer]]
name = "unaffected-crates"
from = "unaffected"
kinds = ["test"]
mode = "report"

[transfer.uses]
"crates/reef-api" = []
"crates/reef-lib" = ["crates/reef-api"]
"crates/reef-daemon" = ["crates/reef-lib", "crates/reef-api"]
```

## Upgrading

The format is versioned by `version`; this Reef reads 1 and reports any other as `invalid_policy` ("this Reef reads policy version 1"). Later tickets add tables (R3.43's `[passkeys]`, R3.15's `[[transfer]]`, R3.19's `[targets]`, R3.20's `[budgets]`, R3.48's `from` and `ignore` in `[[transfer]]`, R3.18's `from = "unaffected"`, `uses` and `mode`) and input fields to version 1, additively; a daemon older than the policy then reports it `invalid_policy`, which blocks every landing. That is intended: a daemon must never land a change under rules it cannot read. Upgrade daemons before policies. R3.22's `behavior` is an input field, so a policy that reads `e.behavior` is `invalid_policy` to an older daemon.

**A person's sign-off binds to a diff (#477, schema 38, API revision 65).** A sign-off added without `-r` (`reef evidence add --envelope` without `-r`) now counts toward no rule, and one added before this upgrade counts only on the exact commit it was added for, so a change described or rewritten since needs a new sign-off. `reef evidence add` and the web UI already link the commit they sign.

CEL runs on cel-rust pinned to an exact version, since each of its minor releases has changed its API and could change what an expression evaluates to. An upgrade is its own change that runs `reef-policy`'s corpus (`crates/reef-policy/tests/corpus/`).
