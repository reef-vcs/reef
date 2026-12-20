# 0125. The selection's reference lookup reads only the judged tree's file versions

- Status: accepted
- Date: 2026-12-19
- Ticket: [#511](https://github.com/reef-vcs/reef/issues/511)
- Amends: [0111](0111-minimal-check-set.md) (decision 4's bound on a name's references)

## Context

[0111](0111-minimal-check-set.md) decision 4 makes the symbol state `capped`, and so the full check set, "past 10,000 stored references for a name, 10,000 rows for a symbol". The symbol store keeps every file version it has indexed, not one tree's, and the lookup read a key's rows newest first across all of them, at most 10,001, before it kept the rows whose file version the judged tree holds. The bound therefore counted every version's references. It grows with history and with every tree the daemon indexes or diffs, while the tree's own count does not.

On Reef's last 30 non-merge commits (`7b53bf5e` and below), with a report-mode `unaffected` rule over the 14 crates, and 4,658 file versions in the store, 15 of 30 judgments fell back: 14 `capped` and one `outside`. The names that capped had 10,040 to 48,211 stored references, but 671 to 6,203 in the judged tree. For example, `new` had 38,552 stored references in 3,140 file versions of 601 paths, and 6,203 in the tree's 592 files.

## Decision

The selection's lookup reads only the file versions the judged tree holds, and the bound counts their references.

1. **Entries first, from the covering index.** For each name or SCIP symbol, the store lists the entries holding an occurrence of it from `occurrences_by_name` or `occurrences_by_symbol` alone (`Store::find_kept`), without reading a row.
2. **The tree decides which entries count.** An entry counts when the judged tree holds its file id at its path and the file answers from its source, as `Current::keeps` already decided for each row. The tree is read once per path.
3. **Rows only from those entries.** The key's reference rows are read only from the entries that count, by key and entry in the same index, in the same read transaction as the list. The state is `capped` past 10,000 such rows for a name or a symbol, and every other bound of decision 4 is unchanged.

What is looked up, and the callers a fitting lookup yields, are unchanged: the rows read are exactly the stored rows a full scan of every version keeps for the tree. The other users of the store's lookup, `GetDiff`'s call sites ([0043](0043-symbol-level-diff.md)) and the reference query, keep reading every version newest first.

## Consequences

- A common name no longer caps because a file changed often. On the same 30 commits, 2 of 30 fell back: one `outside`, and one `capped` past 10,000 callers, a bound this change does not touch. For each of the 13 that no longer fall back, the callers equal a full scan's, with no limit, of every stored reference the tree holds.
- The work per key is a scan of the key's index entries, which is bounded by the store's size (`[symbols] max_size`), one tree lookup per path that holds the key in any version, and at most 10,001 rows. A name defined in many files and rarely referenced, such as `tests`, costs a tree lookup for each of those paths: about 10 ms more on one commit. Over the 30 commits, the lookups' total was unchanged (median of six runs, 2,497 ms before and 2,490 ms after).
- A savings gap only. The tree's references are read in full or the state is `capped`, so a lookup that fits never selects fewer targets than the tree's live references reach.

## Alternatives considered

- **Count only the newest entry per path.** The newest stored version of a path is often not the judged tree's: a sibling, a trial tree or an older parent holds another. A tree whose version calls the name would then lose that caller, so a target a change reaches could reuse an old pass. Unsound.
- **Count distinct paths instead of rows.** The bound would grow more slowly, but the lookup would still read every version's rows to count them.
- **An index on `(name, role, file)`.** It would let the first step skip entries that only define the name, but it changes the store's format, so every repository's symbol index is rebuilt on upgrade, to save about 10 ms on a few judgments.
- **Raise the bound.** It postpones the fallback, and the number of stored versions keeps growing.
