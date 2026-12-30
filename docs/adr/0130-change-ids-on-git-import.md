# 0130. Change ids on git import

- Status: accepted
- Date: 2026-12-29
- Ticket: R4.15

## Context

Two people who import the same git history into Reef, and share nothing else, should see the same change ids. A change id is how a person or an agent names a change ([design.md](../design.md)), so an id copied from one machine should find the same change on another.

jj 0.47's git backend, which Reef imports through ([ADR 0002](0002-build-on-jj-lib.md)), does this today, but its documentation says that the derivation "should not be relied upon". Reef has to make the promise itself.

## Decision

Reef promises that a git commit's change id is the one its `change-id` header names, and that a commit without a valid header gets one derived from its commit id alone. Every import of one git history therefore gives the same change ids. Changing the rule is a breaking change.

The inputs are the commit object and its id, 20 bytes for SHA-1 or 32 for SHA-256. The result is 16 bytes.

1. In the commit object's header lines after `committer`, and before the blank line that starts the message, take the first one named `change-id`. Later ones are ignored, even when the first is not valid.
2. Its value is valid when it is exactly 32 characters, each from `k` to `z` in either case. The letters are hex digits in reverse order: `z` is 0, `y` is 1, and so on to `k`, which is 15. Each pair of characters is one byte, high digit first. These 16 bytes are the change id.
3. Without a header, or with one that is not valid, take the last 16 bytes of the commit id, reverse their order, and reverse the order of the eight bits in each byte (`0x01` becomes `0x80`).

People see a change id written with the same letters in lower case, in `jj log` and in Reef's `change_id_reverse_hex`; the API's `change_id` is the same bytes in ordinary hex. For example, the SHA-1 commit `7379d04bbd25aea9fbb15f83e4ae9013d1099666` without a header has last 16 bytes `bd25aea9…d1099666`. In reverse order they start `66 96 09`, reversing the bits gives `66 69 90`, and the change id starts `tttqqz`. The whole id is `tttqqzronrzqsuxsnykprmmkqusupvom`.

The rule is for a commit Reef meets for the first time. jj records the change id of each commit in a side table inside the repository's `.jj`, and an id already recorded there wins.

`crates/reef-lib/tests/jj_change_ids.rs` pins the rule with commits and change ids written as literals, for SHA-1 and SHA-256, through the import `reef init` and the daemon use. Code that needs the id of a git commit without reading it through jj calls `jj_lib::git_backend::extract_change_id_from_commit`, then `jj_lib::git_backend::synthetic_change_id_from_git_commit_id` when that returns nothing.

### When jj changes the rule

The vectors fail on the jj upgrade that changes it. Reef then keeps its own copy of the rule above and imports with it. jj 0.47 has no setting or hook for that, so the upgrade has to add one, upstream or in a patched `jj-git-backend`, before it merges. It does not edit the vectors to match.

### A commit written without the header

jj writes the header by default. A commit made with `git.write-change-id-header = false`, or by a jj too old to write it, has its change id only in its author's side table, and nothing in git carries it.

The author sees one change id for the commit, and everyone who imports it from git sees another, the derived one. An id copied from the author's machine does not find the change elsewhere. The commit id is the same everywhere and still does.

This cannot be repaired for a commit that exists, because adding the header makes a different commit. An author who turns the setting on again and rewrites the commit keeps their change id, and the new commit carries it.

Every git commit Reef writes carries the header. Reef builds jj's settings from its own configuration and never reads a person's jj configuration, so their setting does not reach it, and `reef doctor` has nothing to warn about. Reef neither refuses a commit without the header nor changes the setting of the person's own jj.

## Consequences

- A change id can be passed between people who share only a git remote, except for a commit written without the header.
- A jj upgrade that changes the derivation cannot merge without the work above.
- Plain jj 0.47 agrees with Reef, so a colleague does not need Reef to see the same ids.

## Alternatives considered

**Do nothing.** It works today. Rejected: a jj upgrade could change every derived id, and nothing would fail.

**Derive the id with Reef's own function now.** Rejected: jj offers no hook for it, and a patched backend is a cost to pay when the rule first differs, not before.

**Refuse commits without the header, or warn about them on import.** Rejected: every commit plain git makes is one, and their ids already agree between importers.

**Carry change ids beside the commits, in git notes or a ref.** Rejected: other tools would not write it, and every push and fetch would have to carry it.
