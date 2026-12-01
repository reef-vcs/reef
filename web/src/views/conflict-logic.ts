// The conflict page's rules (R3.35), pure and without React: what jj calls
// each term, which buttons an assignment offers, the state badge it wears, a
// hunk's lines, the history newest first, and the changes whose instruction a
// side declares.
import {
  ConflictAssignmentReason,
  ConflictAssignmentState,
  type ConflictAssignmentEvent,
} from "../gen/reef/api/v1/assignments_pb";
import {
  ConflictAttribution,
  ConflictTermRole,
  type Conflict,
  type ConflictAssignment,
} from "../gen/reef/api/v1/conflicts_pb";
import type { Labelled } from "../state/states";
import { hexFromEither } from "../ui/ids";
import type { ActionName } from "./conflict-actions";
import { REASON_WORDS, STATE_WORDS } from "./conflict-words";

/**
 * A conflict's change id as the page links, commands and reads it: the
 * assignment's, else the conflict's change's, else the route's own spelling.
 */
export function changeHexOf(
  read: { assignment: ConflictAssignment | null; conflict: Conflict | null } | null,
  change: string,
): string {
  return (
    read?.assignment?.changeId ||
    read?.conflict?.change?.changeId ||
    hexFromEither(change) ||
    change
  );
}

/** `Side 1`, `Base`, `Side 2`; with more than two sides, `Base 1`, `Base 2`. */
export function termName(conflict: Conflict, index: number): string {
  if (index % 2 === 0) return `Side ${String(index / 2 + 1)}`;
  const base = (index - 1) / 2 + 1;
  return conflict.arity === 2 ? "Base" : `Base ${String(base)}`;
}

/** The state color and label of an assignment; `conflicted` while open. */
export function assignmentStage(
  assignment: ConflictAssignment | null,
  conflictReads = false,
): Labelled {
  if (!assignment || assignment.state === ConflictAssignmentState.UNSPECIFIED) {
    return conflictReads
      ? { state: "conflicted", label: "not assigned" }
      : { state: "none", label: "unknown" };
  }
  if (assignment.state === ConflictAssignmentState.CLOSED) {
    return {
      state: "ended",
      label:
        assignment.reason === ConflictAssignmentReason.UNSPECIFIED
          ? "closed"
          : REASON_WORDS[assignment.reason],
    };
  }
  return { state: "conflicted", label: STATE_WORDS[assignment.state] };
}

/** The buttons for an assignment, in order; empty when closed or absent. */
export function actionsFor(assignment: ConflictAssignment | null): ActionName[] {
  switch (assignment?.state) {
    case ConflictAssignmentState.ASSIGNED:
    case ConflictAssignmentState.QUEUED:
      return ["take"];
    case ConflictAssignmentState.UNOWNED:
      return ["queue", "take"];
    case ConflictAssignmentState.BLOCKED:
      return ["allow", "take"];
    case ConflictAssignmentState.TAKEN:
      return ["give-back"];
    default:
      return [];
  }
}

/** Lines of a hunk's text, without a trailing empty one. */
export function lines(text: string): string[] {
  const split = text.split("\n");
  if (split.at(-1) === "") split.pop();
  return split;
}

/** The events newest first, cut at `limit` unless `all`. */
export function newestEvents(
  events: readonly ConflictAssignmentEvent[],
  limit: number,
  all: boolean,
): ConflictAssignmentEvent[] {
  const newest = [...events].reverse();
  return all ? newest : newest.slice(0, limit);
}

/** The distinct change ids whose explanations name the sides' instructions, at most 64. */
export function instructionChanges(conflict: Conflict): string[] {
  const ids: string[] = [];
  const seen = new Set<string>();
  for (const term of conflict.terms) {
    if (term.role !== ConflictTermRole.SIDE) continue;
    const source = term.source;
    if (!source || source.attribution !== ConflictAttribution.VERIFIED) continue;
    const sha = term.provenance?.latestRecord?.context?.instructionSha256;
    if (!sha || !source.changeId || seen.has(source.changeId)) continue;
    seen.add(source.changeId);
    ids.push(source.changeId);
    if (ids.length === 64) break;
  }
  return ids;
}
