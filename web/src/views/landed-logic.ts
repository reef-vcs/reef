// The landed history's pure logic (R3.47): the destination's revset, how a
// live page joins what it holds, and the rows it shows: changes Reef landed
// in one operation grouped, commits from outside Reef folded into one row.
import type { Change } from "../gen/reef/api/v1/changes_pb";
import type { ChangeExplanation } from "../gen/reef/api/v1/history_pb";
import type { Landing } from "../gen/reef/api/v1/landing_pb";
import { TransitionActor } from "../gen/reef/api/v1/lifecycle_pb";

/** Commits a read asks for at once. */
export const PAGE = 50;
/** Commits the page holds at most. */
export const CAP = 1_000;
/** Commits of an outside run listed by name. */
export const OUTSIDE_LISTED = 20;
/** How long after a read the page reads again for a landing not yet recorded. */
export const SETTLE_MS = 1_000;
/** Settle reads in a row at most. */
export const SETTLE_TRIES = 3;

/** `"…"` with `\` and `"` escaped, for a revset. */
export function revsetString(text: string): string {
  return `"${text.replace(/[\\"]/g, (c) => `\\${c}`)}"`;
}

/** `first_ancestors(trunk()) ~ root()`, or a named bookmark's: `first_ancestors(bookmarks(exact:"<name>")) ~ root()`. */
export function destinationRevset(dest: string): string {
  const head = dest ? `bookmarks(exact:${revsetString(dest)})` : "trunk()";
  return `first_ancestors(${head}) ~ root()`;
}

/** The page before what is held, when the page's last commits are the held ones' first; otherwise the page alone. */
export function mergeNewest(
  held: readonly Change[],
  page: readonly Change[],
): { entries: Change[]; joined: boolean } {
  const first = held[0];
  const i = first ? page.findIndex((change) => change.commitId === first.commitId) : -1;
  if (i < 0) return { entries: [...page], joined: false };
  return { entries: [...page.slice(0, i), ...held], joined: true };
}

export type LandedRow =
  | { kind: "together"; key: string; count: number; landing: Landing }
  | { kind: "landed"; key: string; change: Change; explanation: ChangeExplanation }
  | { kind: "outside"; key: string; changes: Change[] };

/**
 * The rows, in entry order: consecutive entries whose landing onto
 * `destination` shares a non-empty operation id under one `together` row;
 * consecutive entries with no landing onto it in one `outside` row.
 */
export function landedRows(
  entries: readonly Change[],
  explanations: ReadonlyMap<string, ChangeExplanation>,
  destination: string,
): LandedRow[] {
  // A change Reef landed elsewhere, on a branch this one was cut from, is
  // not a landing here.
  const landingOf = (change: Change) => {
    const landing = explanations.get(change.commitId)?.landing;
    return landing?.destination === destination ? landing : undefined;
  };
  const rows: LandedRow[] = [];
  let i = 0;
  while (i < entries.length) {
    const entry = entries[i] as Change;
    const explanation = explanations.get(entry.commitId);
    const landing = landingOf(entry);
    if (!explanation || !landing) {
      const changes: Change[] = [];
      while (i < entries.length) {
        const next = entries[i] as Change;
        if (landingOf(next)) break;
        changes.push(next);
        i++;
      }
      rows.push({ kind: "outside", key: `o:${entry.commitId}`, changes });
      continue;
    }
    const operation = landing.operationId;
    let end = i + 1;
    while (
      operation &&
      end < entries.length &&
      landingOf(entries[end] as Change)?.operationId === operation
    ) {
      end++;
    }
    if (end - i > 1) {
      rows.push({ kind: "together", key: `t:${operation}`, count: end - i, landing });
    }
    for (; i < end; i++) {
      const change = entries[i] as Change;
      rows.push({
        kind: "landed",
        key: `l:${change.commitId}`,
        change,
        explanation: explanations.get(change.commitId) as ChangeExplanation,
      });
    }
  }
  return rows;
}

/** Who asked for a landing, in people's words. */
export function askedBy(landing: Landing): string {
  if (landing.web) return "a person in the web UI";
  if (landing.remote?.tokenName) return `token ${landing.remote.tokenName}`;
  if (landing.agent) return landing.agent;
  return landing.actor === TransitionActor.HUMAN ? "a person" : "an agent";
}

/**
 * The destination's name: `dest`, else the local bookmark on the newest
 * entry that `trunk()` would choose, in its order: `main`, then one Reef
 * lands onto (`landedOnto`, standing in for the remote's HEAD), then
 * `master`, `trunk`, else the first; `trunk` when it has none.
 */
export function destinationLabel(
  dest: string,
  entries: readonly Change[],
  landedOnto: readonly string[] = [],
): string {
  if (dest) return dest;
  const local = localBookmarks(entries[0]);
  const order = ["main", ...landedOnto, "master", "trunk"];
  return order.find((name) => local.includes(name)) ?? local[0] ?? "trunk";
}

function localBookmarks(change: Change | undefined): string[] {
  return (change?.bookmarks ?? []).filter((name) => !name.includes("@"));
}
