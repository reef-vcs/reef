# 0108. Test changes: a report over the whole diff, by path and line pattern, computed by the daemon

- Status: accepted
- Date: 2026-12-04
- Ticket: R3.23

## Context

The design's human interface is "approve, not read": the review surface opens on intent, then evidence, then diff. Its evidence section warns that an agent writing both the code and its tests produces circular evidence. R3.24 made authorship a policy rule, and R3.22 made a test run's outcome changes evidence. Neither tells a person on the proposal page, before reading lines, that the change **edited the tests themselves**: deleted an assertion, deleted a test file, skipped a test, or narrowed a run with `.only`. That is the cheapest way for an agent to turn a failing check green.

Reef's users are mostly agents. An agent reviewing another agent's change, or checking its own before it proposes, needs the same answer as a person. So the report is computed once, in the daemon, and the web section, `reef diff --tests` and MCP `get_diff` all read it.

## Decision

**In the daemon, on `GetDiff`'s first page (API revision 63).** `GetDiffRequest.tests` asks for `GetDiffResponse.tests`, a report over the whole diff, computed when `page_token` is empty and unset on later pages, so paging never pays for it twice. It needs no symbol index. There is no new RPC: `GetDiff` is READ on every listener, and the state a new RPC would need already lives there.

**What a test path is.** A file is a test file when its path, or for a rename or copy its old path, is a test path. The destination's `[[independent_tests]]` entries come first, in file order: an entry's `tests` match the path and its `except` does not, and the reason names the entry. Then Reef's conventions: `**/tests/**`, `**/test/**`, `**/__tests__/**`, `**/testdata/**`, `**/*_test.go`, `**/{test_*,*_test}.py`, `**/conftest.py`, and `**/*.{test,spec}.{js,jsx,mjs,cjs,ts,tsx,mts,cts}`. Both are policy globs: ASCII case-insensitive, `**` crossing `/`. No name pattern whose case-insensitive match would widen it (`*Test.java` matches `Latest.java`). The policy is read at `test_policy_revision`, empty for `trunk()`, never from the change being diffed, so a change cannot redesignate its own tests (S-357).

**Inline tests.** A `.rs` file that is not a test file has inline tests from the first line whose trimmed text matches `#[cfg(test)]` or `#[cfg(all(test, …))]` to the end of the file. Clippy's default `items_after_test_module` keeps a crate's test module last, so the region is the test module and whatever follows it. The old file's region is compared with the new file's; a side with no such line has an empty region, so a `mod tests` deleted whole, or a `#[cfg(test)]` turned into `#[cfg(any())]`, removes every assertion of the old region. Only Rust: Go's, Python's and JavaScript's tests live in their own files by convention.

**Test changes and deleted assertions.** For each test file and each candidate for inline tests, the daemon reads both sides and takes the changed lines. Each changed line's text, trimmed, is classified by the file's test language (Rust, Python, JavaScript and TypeScript, Go) as an assertion, a skip or a focus by per-language patterns, compiled once; comment lines are not assertions. A removed assertion is an assertion line on the old side, an added one on the new side, and a skip and a focus added are `SKIP` and `ONLY` lines on the new side. Over the whole report, per language, a removed assertion whose normalized text equals an added assertion's is a **move**: both leave the counts and the lists, paired in file and line order, each added line used once. A reworded assertion stays one removed and one added, and a commented-out one stays removed. A multi-line assertion counts once, by its first line. An assertion behind a helper or a macro alias is not seen (S-356), and every summary says the findings are **by pattern**.

**A deleted test file** removes every assertion it had, and an added one adds them. A renamed test file is compared old content to new; when its old path is a test path and its new path is not, `moved_out` is set, since its tests may no longer run.

**Bounds.** Files the report lists: 200, test files then files with inline tests in path order; past it they are counted. Removed assertions and added skips listed per file: 20; past it they are counted. A side over 1 MiB is not read (`TOO_LARGE`) and is charged that limit plus one against the request, since the probe read that much before giving up, so many oversized files cannot slip past the limit. A binary side is `BINARY`, a side that is not a file or executable is `NOT_A_FILE`, and a side with no test language is not read (`NO_RULES`). An inline candidate that is too large or not a file is listed with its reason, since the tests may have been deleted or replaced; a binary one is dropped. Once 16 MiB were read for one request, no further file is read (`CUT`; an inline candidate is counted in `inline_unread`). The report also shares the page's 3 MiB: its listed files are trimmed from the end until the response fits, while `files_total` and each file's counts stay, so a trimmed list is detectable. Test files are read first in path order, then inline candidates, so a large Rust change spends the budget on tests before code files. A cancelled request stops between files. More than 1,000 differing files: `diff_too_large` and nothing else, and naming `paths` narrows the diff.

**Agents.** `reef diff --tests [--test-policy REV]` prints the report in text and carries it in JSON and brief JSON; MCP `get_diff` takes `format: "tests"`. The MCP tool's text adds `tests` to its returned keys, and `tools/list` measures 27,412 bytes, under the 27,460 the format is allowed.

**The Tests section (web).** The proposal page renders the report between Evidence and What changed: one sentence over the totals, the removed assertions and added skips called out first, then the test files by kind and why each is one, and the policy that named test paths. It makes one `GetDiff` per commit and destination, independent of the symbol diff's paging. Every path and line renders through `shownName` inside `<bdi>` with `break-spaces`, and the daemon cuts a line at 200 characters (S-358). Nothing in the section uses a passing state colour, files not read are listed with why, and a diff too large to look at says so (S-360).

**The bundle.** The user raised the web budget for R3.23 and R3.38 together, once, by whichever lands first: 650 KiB (665,600 bytes) of JavaScript and 750 KiB (768,000 bytes) in all for the rest of Phase 3 (decision 5). This ticket made the raise (R3.38 had not landed): `bundle_budget` and Vite's warning follow it. On this branch the JavaScript rose from 581,209 bytes to 590,686 (+9,477), and the assets less the licences from 623,787 to 633,496 (+9,709), the review round's escaping, line labels and no-report line included. R3.38 PR 1 landed no web code, so this ticket makes the raise alone on its base.

## Consequences

- A person, and an agent, see what a change did to its tests before reading lines; removing an assertion, skipping a test or focusing one shows in the section and in `reef diff --tests`.
- The report is by pattern and says so. An assertion moved into a helper, a macro that shadows `assert_eq!`, a changed fixture, or a multi-line assertion edited after its first line is not seen (S-356). R3.22's behavioral diff is the runtime check, and R3.24's rule keeps test authors apart from code authors.
- The destination's policy names test paths, so a repository with its own layout writes `[[independent_tests]]`; a path no rule names stays in What changed only, and a rename out of the test paths is flagged (S-357).
- A request reads at most 16 MiB once, on its first page, and a cancelled request stops between files (S-359). The policy compiles through the daemon's cache, so a second request for the same destination compiles nothing.
- The web page makes one more `GetDiff` per opened commit; the symbol diff's request is unchanged.
- The budget is one raise for two tickets; the one that lands second rebases onto it and re-measures.

## Alternatives

- **Conventions only.** Rejected: a repository's own layout stays invisible. **The policy's globs only.** Rejected: nothing shows without `[[independent_tests]]`, which most repositories lack. **A new `[tests] paths` table.** Rejected: one more key, and R3.24 chose per-entry globs over a global table.
- **No inline tests**, as R3.24's rule treats them as code. Rejected: most of Reef's own unit tests live in `#[cfg(test)]` modules, and deleting one is the same act as deleting a test file. **Through the symbol index.** Rejected: it needs the index enabled and a second symbol diff per request, and is blind to JavaScript tests.
- **Counts only, no lines.** Rejected: a person cannot judge a count. **Per test function.** Rejected: tags do not see JavaScript's `it("…")` tests or Rust's `#[test]` attribute, and R3.22's behavioral diff names tests from a run. **Removed assertions only.** Rejected: skipping and focusing turn a run green without deleting a line of assertion.
- **In the browser, from line hunks.** Rejected: no API change, but nothing for agents, and every test file's hunks sent to the page. **A new `GetTestChanges` RPC.** Rejected: its own paging and contract, plus a `NOT_TOOLS` row or a new tool of about 600 bytes.
- **A policy input over the report** (a `change.tests` input so a `[[signoff]]` requires a person when assertions are removed): a follow-up, once the report has been used.
