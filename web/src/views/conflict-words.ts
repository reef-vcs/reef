// The conflict page's words (R3.35): each enum as people read it, the status
// sentence, where a tier came from, and what a term holds. Each table is a
// `Record<Enum, …>`, so a new enum value fails `tsc` until it has words.
import type { Timestamp } from "@bufbuild/protobuf/wkt";
import {
  ConflictAssignmentReason,
  ConflictAssignmentState,
  ConflictTier,
} from "../gen/reef/api/v1/assignments_pb";
import {
  ConflictAttribution,
  ConflictFileKind,
  ConflictValueType,
  IntentSignalKind,
  type ConflictAssignment,
  type ConflictFile,
  type ConflictValue,
  type IntentSignal,
} from "../gen/reef/api/v1/conflicts_pb";
import { shortId } from "../ui/ids";
import type { ActionName } from "./conflict-actions";

/** A state's word on the page. */
export const STATE_WORDS: Record<ConflictAssignmentState, string> = {
  [ConflictAssignmentState.UNSPECIFIED]: "not assigned",
  [ConflictAssignmentState.ASSIGNED]: "assigned",
  [ConflictAssignmentState.QUEUED]: "queued",
  [ConflictAssignmentState.TAKEN]: "taken over",
  [ConflictAssignmentState.UNOWNED]: "unowned",
  [ConflictAssignmentState.BLOCKED]: "waits for a person",
  [ConflictAssignmentState.CLOSED]: "closed",
};

/** Why an assignment is where it is. */
export const REASON_WORDS: Record<ConflictAssignmentReason, string> = {
  [ConflictAssignmentReason.UNSPECIFIED]: "unknown",
  [ConflictAssignmentReason.DEFAULT]: "the agent that wrote the change",
  [ConflictAssignmentReason.FOLLOWED]: "followed to its agent's next workspace",
  [ConflictAssignmentReason.RETURNED]: "back with its agent",
  [ConflictAssignmentReason.OWNER_ENDED]: "its agent's session ended",
  [ConflictAssignmentReason.NO_OWNER]: "Reef never recorded work on it",
  [ConflictAssignmentReason.CLAIMED]: "claimed from the queue",
  [ConflictAssignmentReason.RELEASED]: "given back",
  [ConflictAssignmentReason.ASSIGNED]: "assigned by a person or agent",
  [ConflictAssignmentReason.TAKEN]: "taken over by a person",
  [ConflictAssignmentReason.CHANGED]: "its conflict changed",
  [ConflictAssignmentReason.RESOLVED]: "resolved",
  [ConflictAssignmentReason.INHERITED]: "inherited",
  [ConflictAssignmentReason.ABANDONED]: "abandoned",
  [ConflictAssignmentReason.IMMUTABLE]: "immutable",
  [ConflictAssignmentReason.REOPENED]: "its resolution was undone",
  [ConflictAssignmentReason.ASK]: "its tier is ask",
  [ConflictAssignmentReason.ATTEMPTS]: "out of attempts",
  [ConflictAssignmentReason.ALLOWED]: "a person gave the go-ahead",
  [ConflictAssignmentReason.WITHDRAWN]: "withdrawn",
  [ConflictAssignmentReason.INTENT]: "its resolver asked what to build",
};

/** What policy gives a conflict. */
export const TIER_WORDS: Record<ConflictTier, string> = {
  [ConflictTier.UNSPECIFIED]: "not looked up yet",
  [ConflictTier.LAND]: "land: it lands under the policy's other rules",
  [ConflictTier.APPROVE]: "approve: landing the resolution needs a person's sign-off",
  [ConflictTier.ASK]: "ask: a person gives the go-ahead first, and signs off the resolution",
};

/** A tier's name alone, for a row of the Conflicts tab. */
export const TIER_NAMES: Record<ConflictTier, string> = {
  [ConflictTier.UNSPECIFIED]: "not looked up",
  [ConflictTier.LAND]: "land",
  [ConflictTier.APPROVE]: "approve",
  [ConflictTier.ASK]: "ask",
};

/** How a term's source was decided. */
export const ATTRIBUTION_WORDS: Record<ConflictAttribution, string> = {
  [ConflictAttribution.UNSPECIFIED]: "unknown",
  [ConflictAttribution.VERIFIED]: "verified: this commit holds the side's content",
  [ConflictAttribution.LABEL]:
    "from its label only: nothing checked it, and any client can write a label",
  [ConflictAttribution.NONE]: "unknown: its label names no commit",
};

/** How a path conflicts. */
export const FILE_KIND_WORDS: Record<ConflictFileKind, string> = {
  [ConflictFileKind.UNSPECIFIED]: "unknown",
  [ConflictFileKind.CONTENT]: "content",
  [ConflictFileKind.EXECUTABLE]: "executable bit",
  [ConflictFileKind.ADD_ADD]: "added on both sides",
  [ConflictFileKind.MODIFY_DELETE]: "changed on one side, deleted on another",
  [ConflictFileKind.TYPE]: "a file against another type",
  [ConflictFileKind.OTHER]: "symlinks or submodules",
};

/** A conflict's who, in a few words: its agent, else its identity, else a session. */
export function whoWords(assignment: ConflictAssignment): string {
  const owner = assignment.owner;
  return owner?.agent || owner?.identityName || "a session";
}

/** A part of the status sentence: text, or a time the component renders as `<time>`. */
export type StatusPart = string | { at: Timestamp | undefined };

/**
 * What the assignment is doing, as sentences. The tag renders a part that is
 * a time with `Time`, so a deadline reads in people's words.
 */
export function statusWords(assignment: ConflictAssignment): StatusPart[] {
  const who = whoWords(assignment);
  switch (assignment.state) {
    case ConflictAssignmentState.ASSIGNED:
      return assignment.queueAfter
        ? [
            `${who} resolves it. Its session ended; it joins the queue at `,
            { at: assignment.queueAfter },
            " unless the agent comes back.",
          ]
        : [`${who} resolves it.`];
    case ConflictAssignmentState.QUEUED:
      return [`It waits in the resolver queue, #${String(assignment.queuePosition)}.`];
    case ConflictAssignmentState.TAKEN: {
      const identity = assignment.owner?.identityName || "A person";
      return [`${identity} took it over. No agent is handed it until it is given back.`];
    }
    case ConflictAssignmentState.UNOWNED:
      return [
        "Nobody owns it: Reef never recorded work on this change, so it is most likely a person's. No resolver is handed it until someone queues it or takes it over.",
      ];
    case ConflictAssignmentState.BLOCKED:
      if (assignment.reason === ConflictAssignmentReason.INTENT) {
        return [
          "Its resolver asked a person what to build. Answering its question below lets it go on.",
        ];
      }
      return assignment.reason === ConflictAssignmentReason.ATTEMPTS
        ? [
            `It is out of attempts (${String(assignment.attempts)} of ${String(assignment.attemptLimit)}) and waits for a person.`,
          ]
        : [`It waits for a person's go-ahead: its policy tier is ask. It is kept for ${who}.`];
    case ConflictAssignmentState.CLOSED:
      return [`Closed: ${REASON_WORDS[assignment.reason]}.`];
    default:
      return ["It has no assignment."];
  }
}

/**
 * The notice over a closed conflict read at its last conflicted commit: the
 * commit and time it closed at, when the daemon recorded one (an abandoned
 * change keeps no commit), and whether landing the resolution needs a
 * sign-off.
 */
export function closedWords(assignment: ConflictAssignment): StatusPart[] {
  const parts: StatusPart[] = assignment.closedCommitId
    ? [
        `Resolved in ${shortId(assignment.closedCommitId)} `,
        { at: assignment.closedAt },
        ". These are its sides as they were.",
      ]
    : ["It closed. These are its sides as they were."];
  if (assignment.approval) parts.push(" Landing the resolution needs a person's sign-off.");
  return parts;
}

/** A button of the page's actions: its words, its hover help, and whether it sends a count. */
export interface ButtonWords {
  label: string;
  title?: string;
  /** The button sends a number of attempts, so the page shows its `select` beside it. */
  attempts: boolean;
}

const GO_AHEAD_TITLE = "This is your go-ahead: an agent may attempt it.";

/** `action`'s button, the one place Allow more attempts and Let an agent try differ. */
export function buttonWords(action: ActionName, outOfAttempts: boolean): ButtonWords {
  switch (action) {
    case "take":
      return { label: "Take it over", attempts: false };
    case "queue":
      return { label: "Queue it for a resolver", title: GO_AHEAD_TITLE, attempts: false };
    case "allow":
      return {
        label: outOfAttempts ? "Allow more attempts" : "Let an agent try",
        title: GO_AHEAD_TITLE,
        attempts: outOfAttempts,
      };
    case "give-back":
      return { label: "Give it back", attempts: false };
  }
}

/** The tier's words, and where they came from. */
export function tierWords(assignment: ConflictAssignment): string {
  const tier = assignment.tier;
  if (!tier) return TIER_WORDS[ConflictTier.UNSPECIFIED];
  const words = TIER_WORDS[tier.tier];
  if (tier.rule !== undefined) {
    return `${words} (from [[conflicts.rule]] #${String(tier.rule + 1)})`;
  }
  if (!tier.policySha256 && !tier.error) {
    return `${words} (no reef-policy.toml at trunk(): the defaults)`;
  }
  return `${words} (from [conflicts])`;
}

/**
 * One intent signal, in the resolver's words (R3.29): a pattern that often
 * means the sides want different behavior, never a verdict. Sides are
 * numbered as `reef conflict show` numbers them, `term index / 2`.
 */
export function signalWords(signal: IntentSignal, file: ConflictFile): string {
  const sides = signal.terms.map((term) => String(term / 2));
  if (signal.kind === IntentSignalKind.ASSERTIONS) {
    return `sides ${sides[0] ?? "?"} and ${sides[1] ?? "?"} change the same assertion differently (hunk ${String(signal.hunk)})`;
  }
  if (signal.hunk === undefined) {
    return file.kind === ConflictFileKind.MODIFY_DELETE
      ? `side ${sides[0] ?? "?"} deletes the file side ${sides[1] ?? "?"} changes`
      : `side ${sides[0] ?? "?"} removes what side ${sides[1] ?? "?"} changes`;
  }
  return `side ${sides[0] ?? "?"} removes what side ${sides[1] ?? "?"} changes (hunk ${String(signal.hunk)})`;
}

/** What one term holds at a conflicted path. */
export function valueWords(value: ConflictValue): string {
  const id = value.id.slice(0, 12);
  switch (value.type) {
    case ConflictValueType.ABSENT:
      return "absent";
    case ConflictValueType.FILE:
      return value.executable ? `executable file ${id}` : `file ${id}`;
    case ConflictValueType.SYMLINK:
      return "symlink";
    case ConflictValueType.TREE:
      return "directory";
    case ConflictValueType.SUBMODULE:
      return `submodule ${id}`;
    default:
      return "unknown";
  }
}
