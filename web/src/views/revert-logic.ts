// Revert from the landed history (R3.47, #478): which revert the selected
// row offers, the request it sends, and the calls themselves: StartRevert
// for the daemon's one-use challenge, which makes every refusal the revert
// would, one passkey touch over it, then one RevertChange carrying the
// challenge and proposing the change it makes. The revert lands as any
// change does; the daemon stays the judge of every case.
import type { MessageInitShape } from "@bufbuild/protobuf";
import { client, type Connection } from "../api/connection";
import type { ReefError } from "../api/errors";
import {
  ChangeService,
  type RevertChangeRequestSchema,
  type RevertChangeResponse,
} from "../gen/reef/api/v1/changes_pb";
import type { PasskeyAssertionSchema } from "../gen/reef/api/v1/identity_pb";
import { TransitionActor } from "../gen/reef/api/v1/lifecycle_pb";
import { assert, expiresIn } from "../sign/passkey";
import { CAP, landedRows } from "./landed-logic";
import type { LandedRead } from "./landed-model";
import type { LandedParams } from "./landed-route";

/** The daemon's reason for a revert whose tree conflicts. */
export const REVERT_CONFLICTED = "REVERT_CONFLICTED";
/** The daemon's reason for a revert with nothing to take out. */
export const REVERT_EMPTY = "REVERT_EMPTY";
/** The daemon's reason for a destination that moved since the page read it. */
export const EXPECTED_COMMIT_MISMATCH = "EXPECTED_COMMIT_MISMATCH";
/** Conflicted paths the daemon names at most. */
export const PATHS_LISTED = 20;

/** One revert the pane offers: its button's words and the commits, newest first. */
export interface RevertOffer {
  words: string;
  commits: string[];
}

export type RevertOffers =
  | { kind: "offers"; destination: string; head: string; offers: RevertOffer[] }
  /** The page reads a past point; a revert acts on the destination now. */
  | { kind: "at" }
  /** The destination is no local bookmark: `trunk`, or a remote one. */
  | { kind: "no-bookmark" }
  | { kind: "none" };

/**
 * What the pane offers for `params.change` (decision 9): a Reef landing's
 * change; with it, every change landed together with it; a commit from
 * outside Reef. Nothing at a past point, or on no local bookmark.
 */
export function revertOffers(read: LandedRead, params: LandedParams): RevertOffers {
  if (params.at) return { kind: "at" };
  const destination = params.dest || read.label;
  const newest = read.entries[0];
  if (destination.includes("@") || (newest && !newest.bookmarks.includes(destination))) {
    return { kind: "no-bookmark" };
  }
  const head = newest?.commitId;
  const selected = read.entries.find((entry) => entry.changeId === params.change);
  if (!head || !selected) return { kind: "none" };
  const rows = landedRows(read.entries, read.explanations, read.label);
  const index = rows.findIndex(
    (row) =>
      (row.kind === "landed" && row.change.commitId === selected.commitId) ||
      (row.kind === "outside" && row.changes.some((c) => c.commitId === selected.commitId)),
  );
  const row = rows[index];
  if (!row) return { kind: "none" };
  if (row.kind === "outside") {
    return {
      kind: "offers",
      destination,
      head,
      offers: [{ words: "Revert this commit", commits: [selected.commitId] }],
    };
  }
  const offers: RevertOffer[] = [{ words: "Revert this change", commits: [selected.commitId] }];
  let start = index;
  while (start > 0 && rows[start - 1]?.kind === "landed") start--;
  const before = rows[start - 1];
  if (before?.kind === "together") {
    const members = rows.slice(start, start + before.count);
    // A group whose oldest loaded commit is the page's last, with older
    // pages unread or the page at its cap, may have more members than it holds.
    const cut =
      (Boolean(read.older.token) || read.entries.length >= CAP) && members.at(-1) === rows.at(-1);
    if (!cut && members.some((member) => member === row)) {
      offers.push({
        words: `Revert the ${before.count} changes landed together`,
        commits: members.flatMap((member) =>
          member.kind === "landed" ? [member.change.commitId] : [],
        ),
      });
    }
  }
  return { kind: "offers", destination, head, offers };
}

/**
 * The RevertChange a touch approves: a person's, proposed, at the head the
 * page read, carrying the challenge StartRevert issued.
 */
export function revertRequest(
  facts: { repoId: string; destination: string; head: string; commits: readonly string[] },
  presence?: MessageInitShape<typeof PasskeyAssertionSchema>,
  challenge?: Uint8Array,
): MessageInitShape<typeof RevertChangeRequestSchema> {
  return {
    repo: facts.repoId,
    destination: facts.destination,
    expectedDestinationCommit: facts.head,
    commits: [...facts.commits],
    propose: true,
    actor: TransitionActor.HUMAN,
    ...(presence ? { presence } : {}),
    ...(challenge ? { challenge } : {}),
  };
}

/** A conflicted revert's paths, as the daemon names them, and how many more there are. */
export function conflictedPaths(error: ReefError): { paths: string[]; more: number } {
  const paths = (error.metadata["paths"] ?? "").split("\n").filter(Boolean);
  const total = Number(error.metadata["path_count"] ?? paths.length);
  return { paths, more: Math.max(0, total - paths.length) };
}

export type RevertStep = "touching" | "sending";

/**
 * StartRevert's one-use challenge, one touch over it, then one RevertChange
 * carrying it (#478); resolves to the daemon's answer.
 */
export async function runRevert(
  connection: Connection,
  facts: {
    repoId: string;
    destination: string;
    head: string;
    commits: readonly string[];
  },
  step: (step: RevertStep) => void,
): Promise<RevertChangeResponse> {
  step("touching");
  const started = await client(connection, ChangeService).startRevert({
    repo: facts.repoId,
    destination: facts.destination,
    expectedDestinationCommit: facts.head,
    commits: [...facts.commits],
  });
  const presence = await assert({
    challenge: started.assertionChallenge,
    rpId: started.rpId,
    credentialIds: started.credentialIds,
    timeout: expiresIn(started.expiresAt),
  });
  step("sending");
  return client(connection, ChangeService).revertChange(
    revertRequest(facts, presence, started.challenge),
  );
}
