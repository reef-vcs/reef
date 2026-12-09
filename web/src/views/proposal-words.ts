// The proposal view's sentences (R3.31): what the automatic service is doing
// about a proposal, what the policy still needs, why a transition happened,
// and what holds a proposal back. Plain text: the page renders every string
// as text, never as HTML.
import {
  AutomaticState,
  type AutomaticStatus,
  type ProposalDependency,
} from "../gen/reef/api/v1/changes_pb";
import {
  DependencyEvent,
  LifecycleState,
  TransitionActor,
  TransitionCause,
  type ChangeTransition,
} from "../gen/reef/api/v1/lifecycle_pb";
import {
  PolicyDecision,
  PolicyRuleStatus,
  type PolicyCachedTree,
  type PolicyEarlierVersion,
  type PolicyEvidenceNeed,
  type PolicyRuleResult,
  type PolicySelection,
  type PolicyUnboundEvidence,
} from "../gen/reef/api/v1/policy_pb";
import { reverseHex, shortId } from "../ui/ids";
import { plural } from "../ui/words";

/** A change id as people read it: jj's reverse hex, short. */
export function changeLabel(changeId: string): string {
  return shortId(reverseHex(changeId));
}

/** "test", "test of src/lib.rs", "a sign-off for review", "no-vendor to pass". */
export function needWords(need: Pick<PolicyEvidenceNeed, "kind" | "target">): string {
  // A sign-off's and a blocking rule's target is the rule's name (R3.33).
  if (need.kind === "signoff") return need.target ? `a sign-off for ${need.target}` : "a sign-off";
  if (need.kind === "rule") return `${need.target || "a rule"} to pass`;
  if (need.kind === "budget") return need.target ? `more compute (${need.target})` : "more compute";
  return need.target ? `${need.kind} of ${need.target}` : need.kind;
}

function needsList(needs: Pick<PolicyEvidenceNeed, "kind" | "target">[], total: number): string {
  const words = needs.map(needWords);
  const more = total > needs.length ? `, and ${total - needs.length} more` : "";
  if (words.length <= 1) return `${words.join("")}${more}`;
  return `${words.slice(0, -1).join(", ")} and ${words.at(-1) ?? ""}${more}`;
}

/** One sentence for the automatic service's status (R3.45); empty when it has none. */
export function automaticWords(status: AutomaticStatus | undefined): string {
  if (!status) return "";
  const missing = needsList(status.missing, status.missingTotal);
  switch (status.state) {
    case AutomaticState.OFF:
      return "Not landed automatically: Accept asks for the landing.";
    case AutomaticState.PENDING:
      return "Not judged yet.";
    case AutomaticState.WAITING:
      return missing ? `Waiting for ${missing} on this tree.` : "Waiting for its checks.";
    case AutomaticState.READY:
      return "Ready to land.";
    case AutomaticState.QUEUED:
      return "Landing.";
    case AutomaticState.NEEDS:
      if (status.message) return status.message;
      return missing ? `Needs ${missing}.` : "Blocked by its policy.";
    case AutomaticState.NO_EXECUTOR:
      return "Waiting for an executor: none has claimed its checks.";
    case AutomaticState.RETURNED:
      return (
        status.message || `Its landing came back${status.reason ? ` (${status.reason})` : ""}.`
      );
    case AutomaticState.BUDGET:
      return status.message || "Held: its compute budget is spent.";
    default:
      return "";
  }
}

/** What the policy decided, as a sentence. */
export const DECISION_WORDS: Record<PolicyDecision, string> = {
  [PolicyDecision.UNSPECIFIED]: "The policy gave no decision.",
  [PolicyDecision.ALLOW]: "The policy allows it to land.",
  [PolicyDecision.BLOCK]: "The policy blocks it.",
  [PolicyDecision.NO_POLICY]: "Its destination has no policy: nothing is required.",
  [PolicyDecision.INVALID_POLICY]: "Its destination's policy is invalid: it cannot land.",
};

export const RULE_WORDS: Record<PolicyRuleStatus, string> = {
  [PolicyRuleStatus.UNSPECIFIED]: "unknown",
  [PolicyRuleStatus.SATISFIED]: "met",
  [PolicyRuleStatus.UNSATISFIED]: "not met",
  [PolicyRuleStatus.NOT_APPLICABLE]: "does not apply",
  [PolicyRuleStatus.ERROR]: "failed to evaluate",
};

const DEPENDENCY_EVENTS: Record<DependencyEvent, string> = {
  [DependencyEvent.UNSPECIFIED]: "moved",
  [DependencyEvent.AMENDED]: "was amended",
  [DependencyEvent.LANDED]: "landed",
  [DependencyEvent.SUPERSEDED]: "was superseded",
};

const TO_WORDS: Partial<Record<LifecycleState, string>> = {
  [LifecycleState.DRAFT]: "Returned to draft",
  [LifecycleState.PROPOSED]: "Proposed",
  [LifecycleState.QUEUED]: "Queued to land",
  [LifecycleState.LANDED]: "Landed",
  [LifecycleState.DECLINED]: "Declined",
  [LifecycleState.WITHDRAWN]: "Withdrawn",
  [LifecycleState.SUPERSEDED]: "Superseded",
};

/** Who performed a transition, in words. */
function byWhom(transition: ChangeTransition): string {
  if (transition.actor === TransitionActor.DAEMON) return "by Reef";
  const who = transition.identity || transition.agent;
  const via = transition.web ? " from the web UI" : transition.remote ? " remotely" : "";
  return who ? `by ${who}${via}` : via.trim();
}

/** One history row: "Declined by arsood from the web UI: needs a test." */
export function transitionWords(transition: ChangeTransition): string {
  if (transition.cause === TransitionCause.DEPENDENCY && transition.dependency) {
    const below = changeLabel(transition.dependency.changeId);
    const event = DEPENDENCY_EVENTS[transition.dependency.event];
    if (transition.dependency.event === DependencyEvent.SUPERSEDED) {
      return `Moved onto ${below}, which superseded the change below it.`;
    }
    return `Carried along: ${below}, below it, ${event}.`;
  }
  const to = TO_WORDS[transition.to] ?? "Moved";
  const repeat =
    transition.to === LifecycleState.PROPOSED && transition.from === LifecycleState.PROPOSED
      ? "Proposed again"
      : to;
  const cause =
    transition.cause === TransitionCause.UNDO
      ? " (an undo)"
      : transition.cause === TransitionCause.OBSERVED
        ? " (seen on its destination)"
        : "";
  const who = byWhom(transition);
  const reason = transition.reason ? `: ${transition.reason}` : "";
  return `${repeat}${who ? ` ${who}` : ""}${cause}${reason}.`;
}

/** Why a proposal waits on the changes below it (R3.11); empty when nothing holds it. */
export function heldWords(
  dependencies: ProposalDependency[],
  reasonOf: (changeId: string) => string = () => "",
): string {
  const left = dependencies.filter(
    (d) =>
      d.lifecycle?.state === LifecycleState.DECLINED ||
      d.lifecycle?.state === LifecycleState.WITHDRAWN,
  );
  const first = left[0];
  if (!first) return "";
  const word = first.lifecycle?.state === LifecycleState.DECLINED ? "declined" : "withdrawn";
  const others = left.length > 1 ? ` (and ${plural(left.length - 1, "other")})` : "";
  const reason = reasonOf(first.changeId);
  const why = reason ? ` (“${reason}”)` : "";
  return `Held: ${changeLabel(first.changeId)}${others}, below it, was ${word}${why}. It cannot land until the change below is proposed again or it moves off it.`;
}

export const EARLIER_EDIT_WORDS: Record<string, string> = {
  rebased: "rebased since, with the same diff",
  carried: "carried when a change below it moved, with the same diff",
  amended: "amended since",
  unread: "could not be compared",
};

export function carriedKinds(rules: PolicyRuleResult[], commitId: string): string[] {
  const kinds = rules
    .flatMap((rule) => rule.transferred)
    .filter((transferred) => transferred.commitId === commitId)
    .map((transferred) => transferred.kind);
  return [...new Set(kinds)];
}

/** Why no rule took anything from an earlier version, past what its edit says. */
const EARLIER_WHY_WORDS: Record<string, string> = {
  condition: "a rule's condition is false",
  error: "a rule's condition failed",
  input: "the evaluation's input had a problem",
};

export function earlierWords(version: PolicyEarlierVersion, rules: PolicyRuleResult[]): string {
  let edit = EARLIER_EDIT_WORDS[version.edit] ?? version.edit;
  const first = version.editedPaths[0];
  if (version.edit === "amended" && first !== undefined) {
    const more = version.editedTotal - 1;
    edit += `, at ${first}${more > 0 ? ` and ${plural(more, "more file")}` : ""}`;
  }
  const kinds = carriedKinds(rules, version.commitId);
  const stopped = version.rules.find((rule) => !rule.applies);
  let counts: string;
  if (kinds.length > 0) {
    counts = `Counts here: ${kinds.join(", ")}.`;
  } else if (version.rules.some((rule) => rule.applies)) {
    counts = "Its rules apply, but nothing from it counts here.";
  } else if (stopped?.why === "moved") {
    counts = `Its sign-offs and checks do not count here: ${stopped.path} changed.`;
  } else if (stopped && EARLIER_WHY_WORDS[stopped.why]) {
    counts = `Its sign-offs and checks do not count here: ${EARLIER_WHY_WORDS[stopped.why] ?? ""}.`;
  } else {
    counts = "Its sign-offs and checks do not count here.";
  }
  return `Earlier version ${shortId(version.commitId)}: ${edit}. ${counts}`;
}

/** Why a person's pass on this tree did not count (#477). */
export function unboundWords(unbound: PolicyUnboundEvidence): string {
  const who = unbound.identity;
  const commit = shortId(unbound.commitId);
  const kind = `${who}'s ${unbound.kind} on this tree`;
  switch (unbound.why) {
    case "diff":
      return `${kind} was given on ${commit}, whose diff differs from this version's. It does not count here.`;
    case "base_unknown":
      return `${kind} was given on ${commit} before Reef recorded what it reviewed. It does not count here.`;
    default:
      return `${kind} was added without this change. It does not count here.`;
  }
}

/** What a rule took from earlier versions: "signoff (rebased)", per version. */
export function ruleCarriedWords(rule: PolicyRuleResult): string {
  const byVersion = new Map<string, { kinds: Set<string>; edit: string }>();
  for (const transferred of rule.transferred) {
    // A reused pair (R3.18) is not carried from an earlier version.
    if (transferred.from === "unaffected") continue;
    if (!transferred.commitId) continue;
    const entry = byVersion.get(transferred.commitId) ?? {
      kinds: new Set<string>(),
      edit: transferred.edit,
    };
    entry.kinds.add(transferred.kind);
    byVersion.set(transferred.commitId, entry);
  }
  const parts = [...byVersion.values()].map(
    ({ kinds, edit }) => `${[...kinds].join(", ")} (${edit})`,
  );
  return parts.length > 0 ? ` · carried from an earlier version: ${parts.join("; ")}` : "";
}

/** Why every target of a kind runs on a related tree, in the words the CLI shares. */
export const SELECTION_FULL_WORDS: Record<string, string> = {
  unread: "the trees could not be compared whole",
  unchanged: "which the rule's unchanged names",
  outside: "in no target",
  whole: "checked whole",
  not_indexed: "the symbol index has not indexed this tree yet",
  disabled: "the symbol index is off",
  too_many_files: "more than 1,000 files differ",
  capped: "a changed name has more call sites than Reef reads",
  failed: "the symbol index failed (see the daemon log)",
};

/** Why a target is in a selection's affected list, in words. */
export const AFFECTED_WORDS: Record<string, string> = {
  path: "touched",
  calls: "calls",
  uses: "uses",
};

function fullWord(reason: string): string {
  return SELECTION_FULL_WORDS[reason] ?? reason;
}

/** Why every target runs on this tree, for the one selection that says so. */
function fullWords(tree: PolicyCachedTree, selection: PolicySelection): string {
  switch (selection.full) {
    case "unchanged":
      return `${selection.path} changed, ${fullWord("unchanged")}`;
    case "outside":
      return `${selection.path} is ${fullWord("outside")}`;
    case "whole":
      return `${selection.kind} is ${fullWord("whole")} and ${selection.path} changed`;
    case "not_indexed":
      return `${fullWord("not_indexed")} (reef symbols index -r ${shortId(tree.commitId)})`;
    default:
      return fullWord(selection.full);
  }
}

/** Whether the sentence itself names the tree it is about (R3.18). */
export function selectionNamesTree(selection: PolicySelection): boolean {
  return selection.mode !== "report" && selection.reused > 0;
}

/** One rule's selection for one kind against one related tree, as a sentence. */
export function selectionWords(tree: PolicyCachedTree, selection: PolicySelection): string {
  const kind = selection.kind;
  if (!selection.applies) {
    return `${kind}: ${selection.rule} does not apply${selection.why ? ` (${selection.why})` : ""}.`;
  }
  const report = selection.mode === "report" ? ` (report: would reuse ${selection.reused})` : "";
  if (selection.full) {
    return `${kind}: every target runs on this tree: ${fullWords(tree, selection)}${report}.`;
  }
  const reuse = selectionNamesTree(selection)
    ? `; ${selection.reused} reused from ${tree.relation} ${shortId(tree.commitId)}, which this change cannot affect (${selection.rule})`
    : "";
  const listed = selection.affected.map(
    (affected) =>
      `${affected.target}: ${AFFECTED_WORDS[affected.why] ?? affected.why} ${affected.via}`,
  );
  const more =
    selection.affectedTotal > listed.length
      ? `, and ${selection.affectedTotal - listed.length} more`
      : "";
  const runs = listed.length > 0 ? `. Runs ${listed.join(", ")}${more}` : "";
  return `${kind}: ${selection.affectedTotal} of ${selection.targetsTotal} targets run on this tree${reuse}${runs}${report}.`;
}

/** The pairs a rule reused for unaffected targets: " · reused for unaffected targets: test (2)". */
export function ruleReusedWords(
  rule: PolicyRuleResult,
  cached: readonly PolicyCachedTree[],
): string {
  const counts = new Map<string, number>();
  for (const tree of cached) {
    for (const selection of tree.selections) {
      if (selection.rule !== rule.name || selection.mode === "report" || selection.reused === 0) {
        continue;
      }
      counts.set(selection.kind, (counts.get(selection.kind) ?? 0) + selection.reused);
    }
  }
  const parts = [...counts].map(([kind, count]) => `${kind} (${count})`);
  return parts.length > 0 ? ` · reused for unaffected targets: ${parts.join(", ")}` : "";
}
