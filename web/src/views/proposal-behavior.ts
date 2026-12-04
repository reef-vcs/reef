// A behavioral diff's words on the proposal page (R3.22): its counts as one
// sentence, each listed test's change, and the artifact that holds the full
// list. Plain text: the page renders every string as text.
import type {
  Evidence,
  EvidenceBehavior,
  EvidenceTestChange,
} from "../gen/reef/api/v1/evidence_pb";
import { TestOutcome } from "../gen/reef/api/v1/evidence_pb";
import type { PolicyEarlierVersion, PolicyRuleResult } from "../gen/reef/api/v1/policy_pb";
import { shortId } from "../ui/ids";

/** The media type of `behavioral-diff.json`. */
export const BEHAVIORAL_DIFF_MEDIA = "application/vnd.reef.behavioral-diff+json";

/** The most changes an object lists (`MAX_LISTED_CHANGES` in reef-evidence). */
export const MAX_LISTED = 50;

/**
 * The base a behavioral diff counts against, as far as the page knows it.
 * For an object on the reviewed tree: the tree of the change's single
 * parent (policy's `behavior_base`), `none` when the change has no such
 * parent (a merge, a change on the root, a conflicted parent) and no diff
 * counts, `unread` when the page has not read it. For an object on an
 * earlier tree: the earlier version it is about.
 */
export type DiffBase =
  | { kind: "parent"; tree: string }
  | { kind: "none" }
  | { kind: "unread" }
  | { kind: "earlier"; from: string };

/**
 * "Against the change's parent: 1 newly failing, 1 removed, 409 unchanged."
 * A diff against any other tree says so, since policy does not count it.
 */
export function behaviorSentence(b: EvidenceBehavior, base: DiffBase): string {
  const against = againstWords(b.baseTreeId, base);
  if (b.tests === 0 && b.baseTests === 0) return `${against}: the run gave no test outcomes.`;
  const counts: [number, string][] = [
    [b.newlyFailing, "newly failing"],
    [b.removed, "removed"],
    [b.newlySkipped, "newly skipped"],
    [b.newlyPassing, "newly passing"],
    [b.added, "added"],
  ];
  const parts = counts
    .filter(([count]) => count > 0)
    .concat([[b.unchanged, "unchanged"]])
    .map(([count, words]) => `${count.toLocaleString("en-US")} ${words}`);
  return `${against}: ${parts.join(", ")}.`;
}

function againstWords(tree: string, base: DiffBase): string {
  const short = shortId(tree);
  switch (base.kind) {
    case "earlier":
      return `On ${base.from}, against tree ${short}`;
    case "unread":
      return `Against tree ${short}`;
    case "none":
      return `Against tree ${short}; policy counts no behavioral diff for this change`;
    case "parent":
      return base.tree === tree
        ? "Against the change's parent"
        : `Against tree ${short}, not the change's parent, so policy does not count it`;
  }
}

const AFTER_WORDS: Partial<Record<TestOutcome, string>> = {
  [TestOutcome.FAIL]: "now fails",
  [TestOutcome.ABSENT]: "removed",
  [TestOutcome.SKIP]: "now skipped",
  [TestOutcome.PASS]: "now passes",
};

const ADDED_WORDS: Partial<Record<TestOutcome, string>> = {
  [TestOutcome.FAIL]: "added, fails",
  [TestOutcome.SKIP]: "added, skipped",
  [TestOutcome.PASS]: "added, passes",
};

/** What happened to one listed test: "now fails", "removed", "added, passes". */
export function changeWords(change: EvidenceTestChange): string {
  const words = change.before === TestOutcome.ABSENT ? ADDED_WORDS : AFTER_WORDS;
  return words[change.after] ?? "changed";
}

// Controls, format characters (the direction controls among them),
// unassigned and private-use code points, line and paragraph separators,
// every space but U+0020, the default-ignorable code points (fillers,
// variation selectors, U+034F), U+2800 and U+FFFC, which draw blank, the
// musical stems and flags (U+1D165 to U+1D172), which stack, every
// nonspacing or enclosing mark after the second in a run of marks, a U+0020
// that leads, trails or follows another (a page collapses it), and the
// backslash, so a name that spells out an escape differs from the escape.
const HIDDEN =
  /[\p{Cc}\p{Cf}\p{Cn}\p{Co}\p{Zl}\p{Zp}\p{Default_Ignorable_Code_Point}\u2800\uFFFC\\]|[\u{1D165}-\u{1D172}]|(?! )\p{Zs}|^ | $|(?<= ) |(?<=[\p{Mn}\p{Me}]\p{Mc}*[\p{Mn}\p{Me}]\p{Mc}*)[\p{Mn}\p{Me}]/gu;

/** The most code points a grapheme draws before the rest show as escapes. */
const MAX_GRAPHEME = 10;

const graphemes = new Intl.Segmenter(undefined, { granularity: "grapheme" });

function escaped(c: string): string {
  return `\\u{${(c.codePointAt(0) ?? 0).toString(16).toUpperCase()}}`;
}

/**
 * A test name with what a reader could not see, or what draws outside its
 * line, written as `\u{200B}`-style escapes, so a name that differs from
 * another only there never looks like it. A backslash is an escape too
 * (`\u{5C}`), so a name that spells out `\u{A0}` differs from one with a
 * real U+00A0. Letters that only look alike (a Cyrillic о for a Latin o,
 * or é written as e and U+0301) are not escaped and can look like another
 * name.
 *
 * `<bdi>` alone is not enough: a stray U+2069 closes the isolate early, and
 * a U+202E after it reverses the words that follow, such as "now fails".
 * WebKit breaks the line at U+2028, which
 * lets a name draw a second result of its own. A no-break or ideographic
 * space looks like U+0020, so only U+0020 stays a space, and only a single
 * one between other characters: a page collapses a leading, trailing or
 * repeated space. A stack of
 * combining marks paints over the counts and the rows around it, and a
 * third mark already rises out of its line, so a third mark in Myanmar or
 * pointed Hebrew shows as an escape too; spacing marks between them do not
 * reset the count. A grapheme is never broken across lines, so a long one
 * (a run of spacing marks, jamo, conjuncts or skin tones) would scroll the
 * page sideways: past `MAX_GRAPHEME` code points the rest are escapes.
 */
export function shownName(name: string): string {
  let shown = "";
  for (const { segment } of graphemes.segment(name.replace(HIDDEN, escaped))) {
    // Code points, not graphemes: the escapes are what take the grapheme apart.
    const points = Array.from(segment);
    shown +=
      points.length > MAX_GRAPHEME
        ? points.slice(0, MAX_GRAPHEME).join("") + points.slice(MAX_GRAPHEME).map(escaped).join("")
        : segment;
  }
  return shown;
}

/**
 * The digest of the object's `behavioral-diff.json`, picked by media type
 * because the tree's checks choose their own files' names.
 */
export function reportDigest(evidence: Evidence): string | undefined {
  return evidence.artifacts.find((a) => a.mediaType === BEHAVIORAL_DIFF_MEDIA)?.sha256;
}

/**
 * Which earlier version an object on an earlier tree is about: the version
 * a rule carried it from, else the one version at its tree, else its tree.
 */
export function earlierFrom(
  evidence: Evidence,
  rules: PolicyRuleResult[],
  versions: PolicyEarlierVersion[],
): string {
  const carried = rules
    .flatMap((rule) => rule.transferred)
    .find((t) => t.evidenceId === evidence.evidenceId && t.commitId);
  const atTree = versions.filter((v) => v.treeId === evidence.treeId);
  const commit = carried?.commitId ?? (atTree.length === 1 ? atTree[0]?.commitId : undefined);
  return commit ? `earlier version ${shortId(commit)}` : `earlier tree ${shortId(evidence.treeId)}`;
}
