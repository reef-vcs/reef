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
 * "Against tree 4b825dc6: 1 newly failing, 1 removed, 409 unchanged." `from`
 * names the earlier version an object is about, when it is not the reviewed
 * tree.
 */
export function behaviorSentence(b: EvidenceBehavior, from?: string): string {
  if (b.tests === 0 && b.baseTests === 0) {
    return from
      ? `On ${from}, no test outcomes: the run gave none.`
      : "No test outcomes: the run gave none.";
  }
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
  const tree = `tree ${shortId(b.baseTreeId)}`;
  return `${from ? `On ${from}, against ${tree}` : `Against ${tree}`}: ${parts.join(", ")}.`;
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

// Characters that draw nothing, draw as a plain space, or move the text
// around them: controls and format characters (the direction controls
// among them), line and paragraph separators, every space but U+0020, and
// the default-ignorable code points (fillers, variation selectors, U+034F).
const HIDDEN = /[\p{Cc}\p{Cf}\p{Zl}\p{Zp}\p{Default_Ignorable_Code_Point}]|(?! )\p{Zs}/gu;

/**
 * A test name with every character a reader could not see written as a
 * `\u{200B}`-style escape, so a removed test and an added one never look
 * like the same name. `<bdi>` alone is not enough: a stray U+2069 closes the
 * isolate early, and a U+202E after it reverses the words that follow, such
 * as "now fails". WebKit breaks the line at U+2028, which lets a name draw a
 * second result of its own. A no-break or ideographic space would show a
 * different name than the one it looks like, so only U+0020 stays a space.
 */
export function shownName(name: string): string {
  return name.replace(HIDDEN, (c) => `\\u{${(c.codePointAt(0) ?? 0).toString(16).toUpperCase()}}`);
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
