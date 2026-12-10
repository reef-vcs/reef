// Undo from the activity feed (R3.47): which operations the daemon never
// undoes, in words, so a page never spends a touch on a refusal; the read of
// the later work an undo was refused for; and the call itself, one passkey
// touch over the repository and the operation, then one UndoOperation. The
// daemon stays the judge of every case.
import type { MessageInitShape } from "@bufbuild/protobuf";
import { client, type Connection } from "../api/connection";
import type { ReefError } from "../api/errors";
import { IdentityService, type Identity } from "../gen/reef/api/v1/identity_pb";
import { LifecycleState, TransitionCause } from "../gen/reef/api/v1/lifecycle_pb";
import {
  OperationKind,
  OperationService,
  type ListOperationsRequestSchema,
  type Operation,
  type UndoOperationResponse,
} from "../gen/reef/api/v1/operations_pb";
import { undoChallenge } from "../sign/key";
import { assert, atThisPage, pageRpId, Refused } from "../sign/passkey";

/** The daemon's reason for an operation later work changed again. */
export const OPERATION_SUPERSEDED = "OPERATION_SUPERSEDED";
/** The daemon's reason for an operation it never undoes. */
const OPERATION_NOT_UNDOABLE = "OPERATION_NOT_UNDOABLE";

/** Later operations listed for a refused undo. */
const LATER_LISTED = 20;
/** Changes a later-work read filters on at most. */
const LATER_CHANGES = 50;

const LANDED_WORDS =
  "A landing moved its destination, and others build on it at once. Land a change that reverses it instead.";

const KIND_WORDS: Partial<Record<OperationKind, string>> = {
  [OperationKind.CREATE_WORKSPACE]:
    "It adds or forgets a workspace; release or create one instead.",
  [OperationKind.RELEASE_WORKSPACE]:
    "It adds or forgets a workspace; release or create one instead.",
  [OperationKind.LAND]: LANDED_WORDS,
  [OperationKind.BATCH]:
    "The landing service owns trial commits; withdraw a change to take it out of its batch.",
  [OperationKind.PUBLISH]:
    "A publish pushed to a git remote; publish again, or delete the branch on the host.",
  [OperationKind.FETCH]: "A fetch records what the git remote has; fetch again instead.",
  [OperationKind.IMPORT_REFS]: "It changed git refs or git's HEAD.",
  [OperationKind.COMMENT]: "It records comments; cancel an instruction from its proposal instead.",
  [OperationKind.CONFLICT_ASSIGNMENT]:
    "It records conflict assignments; route the conflict from its page instead.",
};

/** Why the daemon never undoes `operation`, in words; null when it may. */
export function undoRefusal(operation: Operation): string | null {
  if (operation.parentIds.length === 0) return "It is the root operation.";
  if (operation.parentIds.length > 1) return "It merges concurrent operations.";
  if (operation.kind === OperationKind.MOVE_WORKSPACE && !operation.isSnapshot) {
    return "It moves a workspace; move the workspace back instead.";
  }
  const words = KIND_WORDS[operation.kind];
  if (words) return words;
  for (const transition of operation.transitions) {
    if (transition.cause === TransitionCause.OBSERVED) {
      return "It records a landing seen on the destination; move the bookmark back instead.";
    }
    if (transition.cause === TransitionCause.LANDING) {
      if (transition.to === LifecycleState.QUEUED) {
        return "The landing service queued the change; withdraw the proposal instead.";
      }
      if (transition.to === LifecycleState.LANDED) return LANDED_WORDS;
      return "The landing service returned the change to proposed; land it again.";
    }
  }
  return null;
}

/**
 * Why the daemon refused an undo because it would take a landing back, in
 * words; null for any other answer. Only the daemon
 * knows the landing destinations, so the pane learns this from its refusal
 * (S-348).
 */
export function landedRefusal(error: ReefError): string | null {
  const bookmark = error.metadata["bookmark"];
  if (error.reason !== OPERATION_NOT_UNDOABLE || !bookmark) return null;
  return `It would take back what landed on ${bookmark}, and a landing is never undone. Land a change that reverses it instead.`;
}

/** The ListOperations request for later work on `operation`'s changes; null without effects. */
export function laterRequest(
  repo: string,
  operation: Operation,
): MessageInitShape<typeof ListOperationsRequestSchema> | null {
  const changes = [
    ...new Set([
      ...(operation.effects?.changes ?? []).map((effect) => effect.changeId),
      ...operation.transitions.map((transition) => transition.changeId),
    ]),
  ]
    .filter(Boolean)
    .slice(0, LATER_CHANGES);
  if (changes.length === 0) return null;
  return {
    repo,
    filter: { changes },
    endedAfter: operation.endedAt,
    pageSize: LATER_LISTED,
  };
}

export type UndoStep = "touching" | "sending";

/** One touch, then one UndoOperation; resolves to the daemon's answer. */
export async function runUndo(
  connection: Connection,
  facts: { operation: Operation; identity: Identity },
  step: (step: UndoStep) => void,
): Promise<UndoOperationResponse> {
  const { operation, identity } = facts;
  step("touching");
  const { passkeys } = await client(connection, IdentityService).listPasskeys({
    identity: identity.id,
  });
  // Only this page's: a phone's passkey asserts at its own address.
  const local = atThisPage(passkeys);
  if (local.length === 0) throw new Refused("Add a passkey first.");
  // The daemon's own spelling of both: the repository's id and the
  // operation's full id, as GetOperation gave them.
  const presence = await assert({
    challenge: await undoChallenge(operation.repoId, operation.id),
    rpId: pageRpId(),
    credentialIds: local.map((passkey) => passkey.credentialId),
  });
  step("sending");
  return client(connection, OperationService).undoOperation({
    repo: operation.repoId,
    operationId: operation.id,
    presence,
  });
}
