// The conflict page's actions (R3.35): one at a time, each one API call
// through the web listener's allowlist, a person's at the conflict the page
// showed, and the Answer box's, which is a comment. No passkey: these route
// work and grant attempts, and landing a resolution still needs a sign-off.
import type { Client } from "@connectrpc/connect";
import { client, type Connection } from "../api/connection";
import type { ReefError } from "../api/errors";
import { TransitionActor } from "../gen/reef/api/v1/lifecycle_pb";
import {
  ConflictService,
  type AssignConflictRequest,
  type ConflictAssignment,
} from "../gen/reef/api/v1/conflicts_pb";
import { reverseHex, shortId } from "../ui/ids";

/** The four API actions the page sends. */
export type ActionName = "take" | "queue" | "allow" | "give-back";

/**
 * What the reducer is running. The Answer box's write is a comment, not one
 * of the page's actions, so it gets a slot here and no `ActionName`.
 */
export type ActionSlot = ActionName | "answer";

export type ActionState =
  | { kind: "idle" }
  | { kind: "working"; action: ActionSlot }
  | { kind: "done"; action: ActionSlot; words: string }
  | { kind: "failed"; action: ActionSlot; error: ReefError };

export type ActionEvent =
  | { type: "start"; action: ActionSlot }
  | { type: "done"; words: string }
  | { type: "failed"; error: ReefError }
  | { type: "reset" };

/** One action at a time: a start while another works is ignored. */
export function actionReducer(state: ActionState, event: ActionEvent): ActionState {
  switch (event.type) {
    case "start":
      return state.kind === "working" ? state : { kind: "working", action: event.action };
    case "done":
      return state.kind === "working"
        ? { kind: "done", action: state.action, words: event.words }
        : state;
    case "failed":
      return state.kind === "working"
        ? { kind: "failed", action: state.action, error: event.error }
        : state;
    case "reset":
      return state.kind === "working" ? state : { kind: "idle" };
  }
}

/** What an action needs that the page knows. */
export interface ActionFacts {
  repo: string;
  assignment: ConflictAssignment;
  /** The conflict the page shows; the daemon refuses another. */
  conflictId: string;
  /** The go-ahead's extra attempts, 1 to 20. */
  attempts?: number;
}

/** What the daemon says when the conflict moved since the page read it (S-336). */
export const CONFLICT_CHANGED = "CONFLICT_CHANGED";
export const CHANGED_WORDS = "The conflict changed since this page read it. It reads again now.";

/** The command a person runs to resolve a takeover's change. */
export function resolveCommand(assignment: ConflictAssignment): string {
  const change = reverseHex(assignment.changeId);
  return `reef ws create --change ${change} --purpose "resolve ${shortId(change)}"`;
}

type Conflicts = Client<typeof ConflictService>;

/** One `AssignConflict` for `facts` at `target`, carrying `attempts` only for the go-ahead. */
async function assign(
  conflicts: Conflicts,
  facts: ActionFacts,
  target: AssignConflictRequest["target"],
  attempts?: number,
): Promise<void> {
  await conflicts.assignConflict({
    repo: facts.repo,
    assignment: facts.assignment.id,
    expectedConflictId: facts.conflictId,
    target,
    actor: TransitionActor.HUMAN,
    attempts,
  });
}

/** The call for each action, as the page makes it; each resolves to its done words. */
const CALLS: Record<ActionName, (conflicts: Conflicts, facts: ActionFacts) => Promise<string>> = {
  take: async (conflicts, facts) => {
    await assign(conflicts, facts, { case: "take", value: true });
    return `You took it over. Resolve it in a workspace on its change: ${resolveCommand(facts.assignment)}`;
  },
  queue: async (conflicts, facts) => {
    await assign(conflicts, facts, { case: "queue", value: true });
    return "Queued for a resolver.";
  },
  allow: async (conflicts, facts) => {
    await assign(conflicts, facts, { case: "allow", value: true }, facts.attempts);
    return facts.attempts === undefined
      ? "An agent may try it now."
      : `Allowed ${String(facts.attempts)} more attempts.`;
  },
  "give-back": async (conflicts, facts) => {
    await conflicts.releaseConflict({ repo: facts.repo, assignment: facts.assignment.id });
    return "Given back to the queue.";
  },
};

/**
 * The call for `action`, as the page makes it: the assignment, the conflict
 * shown, a person, and no workspace, priority or reason. Resolves to its done
 * words; throws what the daemon refused.
 */
export async function runAction(
  connection: Connection,
  action: ActionName,
  facts: ActionFacts,
): Promise<string> {
  return CALLS[action](client(connection, ConflictService), facts);
}

/** A failed action's words: the daemon's hint, else its message. */
export function failureWords(error: ReefError): string {
  if (error.reason === CONFLICT_CHANGED) return CHANGED_WORDS;
  return error.hint || error.message;
}
