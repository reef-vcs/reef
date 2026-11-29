// The landing pipeline's shape (R3.34): which changes are queued, which are
// in the open batch at what stage, and which finished batches are recent. It
// never orders the queue: the daemon does, and the page keeps that order.
import { timestampMs } from "@bufbuild/protobuf/wkt";
import type { Timestamp } from "@bufbuild/protobuf/wkt";
import {
  BatchState,
  TrialResult,
  type BatchMember,
  type BatchTrial,
  type Landing,
  type LandingBatch,
} from "../gen/reef/api/v1/landing_pb";
import type { Labelled } from "../state/states";
import { BATCH_OUTCOME_WORDS, BATCH_STATE_WORDS, MEMBER_RESULT_WORDS } from "./pipeline-words";

export const QUEUE_SHOWN = 50;
export const RECENT_BATCHES = 10;
export const RECENT_MS = 24 * 60 * 60 * 1000;
export const DESCRIBED_MAX = 200;
export const NO_EXECUTOR_AFTER_MS = 60_000;

export interface Pipeline {
  /** Open batches, newest first (one per repository in practice). */
  open: LandingBatch[];
  /** Queued landings in no open batch, in the daemon's order. */
  queue: Landing[];
  /** Finished batches, newest first, at most RECENT_BATCHES. */
  recent: LandingBatch[];
  /** Queued landings by id, for the open batches' members. */
  landings: ReadonlyMap<string, Landing>;
  /** The number of queued landings sharing each stack key (`stack`, else `id`). */
  stacks: ReadonlyMap<string, number>;
  /** More than one destination among the queue and the batches. */
  destinations: boolean;
}

const newestFirst = (a: LandingBatch, b: LandingBatch) =>
  ms(b.createdAt) - ms(a.createdAt) || b.id.localeCompare(a.id);

/** `queued` in the daemon's queue order, kept; `batches` newest first. */
export function pipeline(queued: readonly Landing[], batches: readonly LandingBatch[]): Pipeline {
  const open = batches.filter((batch) => batch.state !== BatchState.FINISHED).sort(newestFirst);
  const recent = batches
    .filter((batch) => batch.state === BatchState.FINISHED)
    .sort(newestFirst)
    .slice(0, RECENT_BATCHES);
  const openIds = new Set(open.map((batch) => batch.id));
  const queue = queued.filter((landing) => !openIds.has(landing.batchId));

  const stacks = new Map<string, number>();
  for (const landing of queued) {
    const key = landing.stack || landing.id;
    stacks.set(key, (stacks.get(key) ?? 0) + 1);
  }

  const destinations = new Set<string>();
  for (const landing of queue) if (landing.destination) destinations.add(landing.destination);
  for (const batch of batches) if (batch.destination) destinations.add(batch.destination);

  return {
    open,
    queue,
    recent,
    landings: new Map(queued.map((landing) => [landing.id, landing])),
    stacks,
    destinations: destinations.size > 1,
  };
}

/** The last trial without a result. */
export function openTrial(batch: LandingBatch): BatchTrial | undefined {
  for (let index = batch.trials.length - 1; index >= 0; index--) {
    const trial = batch.trials[index];
    if (trial && trial.result === TrialResult.UNSPECIFIED) return trial;
  }
  return undefined;
}

/** The highest prefix a passing trial covered; 0 when none. */
function passedPrefix(batch: LandingBatch): number {
  let passed = 0;
  for (const trial of batch.trials) {
    if (trial.result === TrialResult.PASSED) passed = Math.max(passed, trial.prefix);
  }
  return passed;
}

/** The stage of `member`; for a finished batch, from its result. */
export function memberStage(batch: LandingBatch, member: BatchMember): Labelled {
  if (batch.state === BatchState.FINISHED) return MEMBER_RESULT_WORDS[member.result];
  if (member.position <= passedPrefix(batch)) return { state: "testing", label: "passed" };
  const trial = openTrial(batch);
  if (trial && member.position <= trial.prefix) return { state: "testing", label: "testing" };
  return { state: "queued", label: "batched" };
}

/** An open batch's badge, or a finished one's outcome. */
export function batchStage(batch: LandingBatch): Labelled {
  if (batch.state !== BatchState.FINISHED) return BATCH_STATE_WORDS[batch.state];
  return BATCH_OUTCOME_WORDS[batch.outcome];
}

/** The change ids whose descriptions the read asks for, in order, deduplicated, at most DESCRIBED_MAX. */
export function describedIds(p: Pipeline): string[] {
  const ids: string[] = [];
  const seen = new Set<string>();
  const add = (id: string) => {
    if (ids.length >= DESCRIBED_MAX || !id || seen.has(id)) return;
    seen.add(id);
    ids.push(id);
  };
  for (const batch of p.open) for (const member of batch.members) add(member.changeId);
  for (const landing of p.queue.slice(0, QUEUE_SHOWN)) {
    const change = landing.changes[0];
    if (change) add(change.changeId);
  }
  for (const batch of p.recent) for (const member of batch.members) add(member.changeId);
  return ids;
}

/** Ms since the epoch of a `Timestamp`; 0 when unset. */
export function ms(at: Timestamp | undefined): number {
  return at === undefined ? 0 : timestampMs(at);
}
