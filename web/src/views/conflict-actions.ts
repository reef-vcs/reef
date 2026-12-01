// The conflict page's actions (R3.35): one at a time, each one API call
// through the web listener's allowlist, a person's at the conflict the page
// showed, and the Answer box's, which is a comment. No passkey: these route
// work and grant attempts, and landing a resolution still needs a sign-off.
import { client, type Connection } from "../api/connection";
import type { ReefError } from "../api/errors";
import { TransitionActor } from "../gen/reef/api/v1/lifecycle_pb";
import { ConflictService, type ConflictAssignment } from "../gen/reef/api/v1/conflicts_pb";
import { reverseHex, shortId } from "../ui/ids";

/** What the page can send, and the Answer box's own write. */
export type ActionName = "take" | "queue" | "allow" | "give-back" | "answer";

export type ActionState =
  | { kind: "idle" }
  | { kind: "working"; action: ActionName }
  | { kind: "done"; action: ActionName; words: string }
  | { kind: "failed"; action: ActionName; error: ReefError };

export type ActionEvent =
  | { type: "start"; action: ActionName }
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
  const conflicts = client(connection, ConflictService);
  if (action === "give-back") {
    await conflicts.releaseConflict({
      repo: facts.repo,
      assignment: facts.assignment.id,
    });
    return "Given back to the queue.";
  }
  const target =
    action === "take"
      ? ({ case: "take", value: true } as const)
      : action === "queue"
        ? ({ case: "queue", value: true } as const)
        : ({ case: "allow", value: true } as const);
  await conflicts.assignConflict({
    repo: facts.repo,
    assignment: facts.assignment.id,
    expectedConflictId: facts.conflictId,
    target,
    actor: TransitionActor.HUMAN,
    attempts: action === "allow" ? facts.attempts : undefined,
  });
  switch (action) {
    case "take":
      return `You took it over. Resolve it in a workspace on its change: ${resolveCommand(facts.assignment)}`;
    case "queue":
      return "Queued for a resolver.";
    default:
      return facts.attempts === undefined
        ? "An agent may try it now."
        : `Allowed ${String(facts.attempts)} more attempts.`;
  }
}

/** A failed action's words: the daemon's hint, else its message. */
export function failureWords(error: ReefError): string {
  if (error.reason === CONFLICT_CHANGED) return CHANGED_WORDS;
  return error.hint || error.message;
}
