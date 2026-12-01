// The landing pipeline's words (R3.34): what a batch, a member, a trial and a
// job are doing, in the state system's colours. Every table and switch is
// total over its enum, so a new value fails `tsc` instead of rendering blank.
import type { Ending } from "../live/presence";
import {
  BatchMemberResult,
  BatchOutcome,
  BatchState,
  TrialResult,
  type Landing,
} from "../gen/reef/api/v1/landing_pb";
import { JobState } from "../gen/reef/api/v1/executor_pb";
import { WaitingReason } from "../gen/reef/api/v1/changes_pb";
import { TransitionActor } from "../gen/reef/api/v1/lifecycle_pb";
import type { Presence } from "../gen/reef/api/v1/presence_pb";
import type { Labelled } from "../state/states";

const UNKNOWN: Labelled = { state: "none", label: "unknown" };

/** A batch's state while it is open. */
export const BATCH_STATE_WORDS: Record<BatchState, Labelled> = {
  [BatchState.UNSPECIFIED]: UNKNOWN,
  [BatchState.TESTING]: { state: "testing", label: "testing" },
  [BatchState.BISECTING]: { state: "testing", label: "bisecting" },
  [BatchState.FINISHED]: { state: "none", label: "finished" },
};

/** A finished batch's outcome. */
export const BATCH_OUTCOME_WORDS: Record<BatchOutcome, Labelled> = {
  [BatchOutcome.UNSPECIFIED]: UNKNOWN,
  [BatchOutcome.LANDED]: { state: "landed", label: "landed" },
  [BatchOutcome.SPLIT]: { state: "failed", label: "split" },
  [BatchOutcome.UNAVAILABLE]: { state: "failed", label: "no verdict" },
  [BatchOutcome.REFORMED]: { state: "ended", label: "re-formed" },
  [BatchOutcome.INTERRUPTED]: { state: "ended", label: "interrupted" },
  [BatchOutcome.BUSY]: { state: "failed", label: "busy" },
};

/** A member's result in a finished batch. */
export const MEMBER_RESULT_WORDS: Record<BatchMemberResult, Labelled> = {
  [BatchMemberResult.UNSPECIFIED]: UNKNOWN,
  [BatchMemberResult.LANDED]: { state: "landed", label: "landed" },
  [BatchMemberResult.CULPRIT]: { state: "failed", label: "failed checks" },
  [BatchMemberResult.REQUEUED]: { state: "queued", label: "requeued" },
  [BatchMemberResult.DEQUEUED]: { state: "proposed", label: "returned" },
  [BatchMemberResult.LEFT]: { state: "ended", label: "left" },
  [BatchMemberResult.UNAVAILABLE]: { state: "proposed", label: "returned: no verdict" },
};

/** How a trial ended; `testing` while it has no result. */
export const TRIAL_RESULT_WORDS: Record<TrialResult, string> = {
  [TrialResult.UNSPECIFIED]: "testing",
  [TrialResult.PASSED]: "passed",
  [TrialResult.FAILED]: "failed",
  [TrialResult.UNAVAILABLE]: "no verdict",
  [TrialResult.CANCELLED]: "cancelled",
};

/** The reasons a person waits, in the protocol's order. */
const WAITING_WORDS: [WaitingReason, string][] = [
  [WaitingReason.REQUEST, "request"],
  [WaitingReason.PROPOSAL, "proposal"],
  [WaitingReason.SIGNOFF, "signoff"],
];

/**
 * A landing's priority with age and who waits: `priority 103, a person waits:
 * request, proposal`.
 */
export function priorityWords(landing: Landing): string {
  const priority = landing.effectivePriority ?? landing.priority;
  const waiting = WAITING_WORDS.filter(([reason]) => landing.waiting.includes(reason)).map(
    ([, word]) => word,
  );
  return waiting.length > 0
    ? `priority ${String(priority)}, a person waits: ${waiting.join(", ")}`
    : `priority ${String(priority)}`;
}

/**
 * Who a transition's actor is, in words; `someone` when it recorded none.
 * The conflict page reads the same table (R3.35), so one event reads the
 * same on both pages.
 */
export const ACTOR_WORDS: Record<TransitionActor, string> = {
  [TransitionActor.UNSPECIFIED]: "someone",
  [TransitionActor.HUMAN]: "a person",
  [TransitionActor.AGENT]: "an agent",
  [TransitionActor.DAEMON]: "the daemon",
};

/** Who asked to land it: the agent's name, else the declared actor. */
export function agentWords(landing: Landing): string {
  return landing.agent || ACTOR_WORDS[landing.actor];
}

/**
 * Words for an enum value no case handles. `tsc` refuses the call while an
 * enum misses a case; a build with a stale generated client says so instead
 * of rendering nothing.
 */
function missingWords(value: never): string {
  return `unknown ${String(value)}`;
}

/**
 * A trial job's words, from its presence entry or its ending: `test: running
 * on mini (test 3 of 10 tests)`.
 */
export function jobWords(
  entry: Presence | undefined,
  ending: Ending | undefined,
  jobId: string,
): string {
  const job = entry?.job ?? ending?.presence.job;
  if (!job) return `job ${jobId.slice(0, 12)}`;
  const prefix = job.kinds.length > 0 ? `${job.kinds.join(", ")}: ` : "";
  const progress = job.progress;
  switch (job.state) {
    case JobState.UNSPECIFIED:
      return `job ${jobId.slice(0, 12)}`;
    case JobState.QUEUED:
      return `${prefix}waiting for an executor`;
    case JobState.RUNNING: {
      const where = job.executor ? `running on ${job.executor}` : "running";
      if (progress && progress.total > 0n) {
        return `${prefix}${where} (${progress.phase} ${String(progress.done)} of ${String(progress.total)} ${progress.unit})`;
      }
      if (progress && progress.done > 0n) {
        return `${prefix}${where} (${progress.phase} ${String(progress.done)} ${progress.unit})`;
      }
      return `${prefix}${where}`;
    }
    case JobState.COMPLETED:
      return `${prefix}finished`;
    case JobState.CANCELLED:
      return `${prefix}cancelled`;
    case JobState.EXPIRED:
      return `${prefix}expired`;
    default:
      return missingWords(job.state);
  }
}
