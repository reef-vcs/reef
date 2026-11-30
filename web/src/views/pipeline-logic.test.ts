// R3.34 tests 7 to 10: the pipeline's shape and words, with no React and no
// daemon.
import { create, type MessageInitShape } from "@bufbuild/protobuf";
import { timestampFromMs } from "@bufbuild/protobuf/wkt";
import { describe, expect, it } from "vitest";
import { WaitingReason } from "../gen/reef/api/v1/changes_pb";
import { JobState } from "../gen/reef/api/v1/executor_pb";
import {
  BatchMemberResult,
  BatchOutcome,
  BatchMemberSchema,
  BatchState,
  BatchTrialSchema,
  TrialResult,
  LandedChangeSchema,
  LandingBatchSchema,
  LandingOutcome,
  LandingSchema,
  type BatchMember,
  type BatchTrial,
  type Landing,
  type LandingBatch,
} from "../gen/reef/api/v1/landing_pb";
import { TransitionActor } from "../gen/reef/api/v1/lifecycle_pb";
import {
  JobPresenceSchema,
  PresenceEndReason,
  PresenceKind,
  PresenceSchema,
} from "../gen/reef/api/v1/presence_pb";
import type { Ending } from "../live/presence";
import {
  BATCH_OUTCOME_WORDS,
  BATCH_STATE_WORDS,
  MEMBER_RESULT_WORDS,
  TRIAL_RESULT_WORDS,
  agentWords,
  jobWords,
  priorityWords,
} from "./pipeline-words";
import {
  DESCRIBED_MAX,
  QUEUE_SHOWN,
  describedIds,
  jobIndex,
  memberStage,
  openTrial,
  pipeline,
  queuedStage,
  stackKey,
} from "./pipeline-logic";

const REPO = "a3dda866c7e8f343";
const T = Date.UTC(2026, 10, 1, 12, 0, 0);

function landing(
  id: string,
  changeId: string,
  init: MessageInitShape<typeof LandingSchema> = {},
): Landing {
  return create(LandingSchema, {
    id,
    repoId: REPO,
    destination: "main",
    outcome: LandingOutcome.QUEUED,
    changes: [create(LandedChangeSchema, { changeId })],
    createdAt: timestampFromMs(T),
    ...init,
  });
}

function member(
  position: number,
  landingId: string,
  changeId: string,
  init: MessageInitShape<typeof BatchMemberSchema> = {},
): BatchMember {
  return create(BatchMemberSchema, { position, landingId, changeId, ...init });
}

function trial(prefix: number, init: MessageInitShape<typeof BatchTrialSchema> = {}): BatchTrial {
  return create(BatchTrialSchema, {
    prefix,
    result: TrialResult.UNSPECIFIED,
    createdAt: timestampFromMs(T),
    ...init,
  });
}

function batch(id: string, init: MessageInitShape<typeof LandingBatchSchema> = {}): LandingBatch {
  return create(LandingBatchSchema, {
    id,
    repoId: REPO,
    destination: "main",
    state: BatchState.TESTING,
    createdAt: timestampFromMs(T),
    ...init,
  });
}

const labels = (batch: LandingBatch) => batch.members.map((m) => memberStage(batch, m).label);

describe("pipeline", () => {
  it("the open batch's members leave the queue, and a requeued landing stays", () => {
    const open = batch("bat_open", {
      members: [member(1, "lnd_1", "c1"), member(2, "lnd_2", "c2")],
    });
    const done = batch("bat_done", {
      state: BatchState.FINISHED,
      outcome: BatchOutcome.SPLIT,
      createdAt: timestampFromMs(T - 3_600_000),
      members: [member(1, "lnd_3", "c3", { result: BatchMemberResult.REQUEUED })],
    });
    const inBatch = landing("lnd_1", "c1", { batchId: "bat_open" });
    const requeued = landing("lnd_3", "c3", {
      batchId: "bat_done",
      createdAt: timestampFromMs(T + 60_000),
      priority: 100,
    });
    const later = landing("lnd_4", "c4", { createdAt: timestampFromMs(T - 60_000), priority: 100 });
    const p = pipeline([requeued, inBatch, later], [open, done]);
    expect(p.landings.get("lnd_1")).toBe(inBatch);
    expect(p.queue.map((l) => l.id)).toEqual(["lnd_3", "lnd_4"]);
    expect(p.recent.map((b) => b.id)).toEqual(["bat_done"]);
    expect(p.destinations).toBe(false);

    const two = pipeline([requeued], [open, batch("bat_other", { destination: "next" })]);
    expect(two.destinations).toBe(true);
  });

  it("member stages while testing and bisecting", () => {
    const testing = batch("bat_testing", {
      state: BatchState.TESTING,
      members: [member(1, "lnd_1", "c1"), member(2, "lnd_2", "c2"), member(3, "lnd_3", "c3")],
      trials: [trial(3)],
    });
    expect(labels(testing)).toEqual(["testing", "testing", "testing"]);

    const bisecting = batch("bat_bisect", {
      state: BatchState.BISECTING,
      members: Array.from({ length: 8 }, (_, i) =>
        member(i + 1, `lnd_${String(i + 1)}`, `c${String(i + 1)}`),
      ),
      trials: [
        trial(8, { result: TrialResult.FAILED }),
        trial(4, { result: TrialResult.PASSED }),
        trial(6),
      ],
    });
    expect(labels(bisecting)).toEqual([
      "passed",
      "passed",
      "passed",
      "passed",
      "testing",
      "testing",
      "batched",
      "batched",
    ]);

    const untested = batch("bat_none", {
      members: [member(1, "lnd_1", "c1"), member(2, "lnd_2", "c2")],
    });
    expect(labels(untested)).toEqual(["batched", "batched"]);
    expect(openTrial(untested)).toBeUndefined();

    const finished = batch("bat_finished", {
      state: BatchState.FINISHED,
      outcome: BatchOutcome.LANDED,
      members: [
        member(1, "lnd_1", "c1", { result: BatchMemberResult.LANDED }),
        member(2, "lnd_2", "c2", { result: BatchMemberResult.CULPRIT }),
        member(3, "lnd_3", "c3", { result: BatchMemberResult.REQUEUED }),
        member(4, "lnd_4", "c4", { result: BatchMemberResult.DEQUEUED }),
        member(5, "lnd_5", "c5", { result: BatchMemberResult.LEFT }),
        member(6, "lnd_6", "c6", { result: BatchMemberResult.UNAVAILABLE }),
        member(7, "lnd_7", "c7", { result: BatchMemberResult.UNSPECIFIED }),
      ],
    });
    expect(labels(finished)).toEqual([
      "landed",
      "failed checks",
      "requeued",
      "returned",
      "left",
      "returned: no verdict",
      "unknown",
    ]);
  });

  it("stacks and described ids", () => {
    const stacked = [
      landing("lnd_1", "c1", { stack: "lnd_head" }),
      landing("lnd_2", "c2", { stack: "lnd_head" }),
      landing("lnd_3", "c3", { stack: "lnd_head" }),
    ];
    const lone = landing("lnd_4", "c4");
    const p = pipeline([...stacked, lone], []);
    expect(p.stacks.get("lnd_head")).toBe(3);
    expect(p.stacks.get("lnd_4")).toBe(1);
    expect(stackKey(stacked[0]!)).toBe("lnd_head");
    expect(stackKey(lone)).toBe("lnd_4");

    const open = batch("bat_open", {
      members: [member(1, "lnd_a", "a"), member(2, "lnd_b", "b")],
    });
    const recent = batch("bat_done", {
      state: BatchState.FINISHED,
      outcome: BatchOutcome.LANDED,
      createdAt: timestampFromMs(T - 3_600_000),
      members: [member(1, "lnd_c", "c"), member(2, "lnd_b2", "b")],
    });
    const queued = Array.from({ length: 60 }, (_, i) =>
      landing(`lnd_q${String(i)}`, i === 0 ? "a" : `q${String(i)}`),
    );
    const ids = describedIds(pipeline(queued, [open, recent]));
    expect(ids.slice(0, 3)).toEqual(["a", "b", "q1"]);
    expect(ids.at(-1)).toBe("c");
    expect(new Set(ids).size).toBe(ids.length);
    expect(ids.length).toBeLessThanOrEqual(DESCRIBED_MAX);

    const capped = pipeline(
      Array.from({ length: QUEUE_SHOWN }, (_, i) => landing(`lnd_${String(i)}`, `q${String(i)}`)),
      [
        batch("bat_many", {
          state: BatchState.FINISHED,
          outcome: BatchOutcome.LANDED,
          members: Array.from({ length: DESCRIBED_MAX }, (_, i) =>
            member(i + 1, `lnd_m${String(i)}`, `m${String(i)}`),
          ),
        }),
      ],
    );
    // The queue comes first, then recent, cut at the cap.
    expect(describedIds(capped)).toHaveLength(DESCRIBED_MAX);
  });
});

describe("stages", () => {
  it("a queued landing is requeued when a batch returned it", () => {
    expect(queuedStage(landing("lnd_1", "c1"))).toEqual({ state: "queued", label: "queued" });
    expect(queuedStage(landing("lnd_2", "c2", { batchId: "bat_done" }))).toEqual({
      state: "queued",
      label: "requeued",
    });
  });
});

describe("words", () => {
  it("every enum value has words", () => {
    for (const value of Object.values(BatchState)) {
      if (typeof value !== "number") continue;
      expect(BATCH_STATE_WORDS[value].label, `BatchState ${String(value)}`).not.toBe("");
    }
    for (const value of Object.values(BatchOutcome)) {
      if (typeof value !== "number") continue;
      expect(BATCH_OUTCOME_WORDS[value].label, `BatchOutcome ${String(value)}`).not.toBe("");
    }
    for (const value of Object.values(BatchMemberResult)) {
      if (typeof value !== "number") continue;
      expect(MEMBER_RESULT_WORDS[value].label, `BatchMemberResult ${String(value)}`).not.toBe("");
    }
    for (const value of Object.values(TrialResult)) {
      if (typeof value !== "number") continue;
      expect(TRIAL_RESULT_WORDS[value], `TrialResult ${String(value)}`).not.toBe("");
    }
    for (const value of Object.values(JobState)) {
      if (typeof value !== "number") continue;
      const presence = create(PresenceSchema, {
        id: "prs_job",
        kind: PresenceKind.JOB,
        job: create(JobPresenceSchema, { jobId: "job_1", kinds: ["test"], state: value }),
      });
      expect(jobWords(presence, undefined, "job_1"), `JobState ${String(value)}`).not.toBe("");
    }
    for (const value of Object.values(TransitionActor)) {
      if (typeof value !== "number") continue;
      expect(
        agentWords(landing("lnd_a", "c1", { actor: value })),
        `TransitionActor ${String(value)}`,
      ).not.toBe("");
    }
  });

  it("priority words carry age and who waits", () => {
    const waited = landing("lnd_1", "c1", {
      priority: 100,
      effectivePriority: 103,
      waiting: [WaitingReason.REQUEST, WaitingReason.PROPOSAL],
    });
    expect(priorityWords(waited)).toBe("priority 103, a person waits: request, proposal");
    const base = landing("lnd_2", "c2", { priority: 100 });
    expect(priorityWords(base)).toBe("priority 100");
    expect(priorityWords(landing("lnd_3", "c3", { priority: 100, effectivePriority: 101 }))).toBe(
      "priority 101",
    );
  });

  it("job words follow the presence entry", () => {
    const job = (init: MessageInitShape<typeof JobPresenceSchema>, id = "job_cc1c2bda") =>
      create(PresenceSchema, {
        id,
        job: create(JobPresenceSchema, { jobId: id, kinds: ["test"], ...init }),
      });
    expect(jobWords(job({ state: JobState.QUEUED }), undefined, "job_1")).toBe(
      "test: waiting for an executor",
    );
    expect(
      jobWords(
        job({
          state: JobState.RUNNING,
          executor: "mini",
          progress: { phase: "test", done: 3n, total: 10n, unit: "tests" },
        }),
        undefined,
        "job_1",
      ),
    ).toBe("test: running on mini (test 3 of 10 tests)");
    expect(jobWords(job({ state: JobState.COMPLETED }), undefined, "job_1")).toBe("test: finished");
    expect(jobWords(job({ state: JobState.CANCELLED }), undefined, "job_1")).toBe(
      "test: cancelled",
    );
    expect(jobWords(job({ state: JobState.EXPIRED }), undefined, "job_1")).toBe("test: expired");
    expect(jobWords(undefined, undefined, "job_cc1c2bda")).toBe("job job_cc1c2bda");
  });

  it("indexes a job by its live entry, else its newest ending", () => {
    const presence = (id: string, jobId: string, state: JobState) =>
      create(PresenceSchema, {
        id,
        repoId: REPO,
        kind: PresenceKind.JOB,
        job: create(JobPresenceSchema, { jobId, state }),
      });
    const ending = (at: number, id: string, jobId: string, state: JobState): Ending => ({
      presence: presence(id, jobId, state),
      reason: PresenceEndReason.UNSPECIFIED,
      at,
    });
    const live = presence("prs_live", "job_live", JobState.RUNNING);
    const oldest = ending(1, "prs_old", "job_ended", JobState.QUEUED);
    const newest = ending(2, "prs_new", "job_ended", JobState.EXPIRED);
    const index = jobIndex([live], [newest, oldest]);
    expect(index.get("job_live")?.entry).toBe(live);
    expect(index.get("job_live")?.ending).toBeUndefined();
    expect(index.get("job_ended")?.entry).toBeUndefined();
    expect(index.get("job_ended")?.ending).toBe(newest);
    expect(index.get("job_missing")).toBeUndefined();

    // A live entry wins over an ending for the same job.
    const mixed = jobIndex([live], [ending(3, "prs_gone", "job_live", JobState.COMPLETED)]);
    expect(mixed.get("job_live")?.entry).toBe(live);
  });

  it("agent words name who asked", () => {
    expect(agentWords(landing("lnd_1", "c1", { agent: "claude@e2e" }))).toBe("claude@e2e");
    expect(agentWords(landing("lnd_2", "c2", { actor: TransitionActor.HUMAN }))).toBe("a person");
    expect(agentWords(landing("lnd_3", "c3", { actor: TransitionActor.AGENT }))).toBe("an agent");
    expect(agentWords(landing("lnd_4", "c4", { actor: TransitionActor.DAEMON }))).toBe(
      "the daemon",
    );
    expect(agentWords(landing("lnd_5", "c5"))).toBe("someone");
  });
});
