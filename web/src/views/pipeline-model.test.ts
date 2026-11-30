// R3.34 tests 11 to 16: the landing page's model over an in-memory daemon and
// the stores the test feeds.
import { Code } from "@connectrpc/connect";
import { afterEach, describe, expect, it, vi } from "vitest";
import { BatchMemberResult, BatchState, TrialResult } from "../gen/reef/api/v1/landing_pb";
import { OperationKind } from "../gen/reef/api/v1/operations_pb";
import { JobState } from "../gen/reef/api/v1/executor_pb";
import { PresenceKind } from "../gen/reef/api/v1/presence_pb";
import { OperationStore } from "../live/operations";
import { MIN_SPACING_MS } from "../live/paced";
import { PresenceStore } from "../live/presence";
import { POLL_MS } from "../live/repo-reader";
import {
  daemonError,
  immediateFrames,
  operation,
  operationsFrame,
  presenceFrame,
  settle,
} from "../test/fakes";
import {
  FakePipelineDaemon,
  REPO,
  T,
  batch,
  change,
  landing,
  member,
  trial,
} from "../test/pipeline-daemon";
import { reverseHex } from "../ui/ids";
import { PipelineModel } from "./pipeline-model";

const C1 = "c1".padEnd(32, "0");
const C2 = "c2".padEnd(32, "0");
const HEX = "0123456789abcdef";

afterEach(() => {
  vi.useRealTimers();
});

function setup({ daemon = new FakePipelineDaemon(), live = true } = {}) {
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
  vi.setSystemTime(T);
  const operations = new OperationStore(immediateFrames);
  if (live) operations.applyFrame(operationsFrame({ live: true, cursor: "c0" }));
  const presence = new PresenceStore(immediateFrames);
  presence.beginResync();
  presence.applyFrame(presenceFrame([], true));
  const model = new PipelineModel(
    daemon.connection(),
    operations,
    presence,
    immediateFrames,
    vi.fn(),
    REPO.slice(0, 8),
  );
  const stop = model.start();
  let cursor = 1;
  const push = (...ops: ReturnType<typeof operation>[]) => {
    operations.applyFrame(
      operationsFrame({ operations: ops, live: true, cursor: `c${String(cursor++)}` }),
    );
  };
  return { daemon, operations, presence, model, stop, push };
}

async function flush(ms = 0) {
  await settle(200);
  vi.advanceTimersByTime(ms);
  await settle(200);
}

function withTwo(): FakePipelineDaemon {
  const daemon = new FakePipelineDaemon();
  daemon.queued = [landing("lnd_1", C1), landing("lnd_2", C2)];
  daemon.changes = [change(C1, "first change\n\nbody"), change(C2, "second change")];
  return daemon;
}

const ids = (model: PipelineModel) => model.getSnapshot().read?.queued.map((l) => l.id);

describe("PipelineModel", () => {
  it("reads nothing until the stream is live, then reads once", async () => {
    const t = setup({ daemon: withTwo(), live: false });
    await flush();
    expect(t.daemon.landingCalls).toHaveLength(0);
    t.operations.applyFrame(operationsFrame({ live: true, cursor: "c0" }));
    await flush();
    const list = t.daemon.landingCalls[0]!;
    expect(list.queueOrder).toBe(true);
    expect(list.pageSize).toBe(1_000);
    expect(list.outcomes).toEqual([]);
    const batches = t.daemon.batchCalls[0]!;
    expect(batches.pageSize).toBe(11);
    expect(Number(batches.finishedAfter?.seconds)).toBe(Math.floor((T - 86_400_000) / 1_000));
    const changes = t.daemon.changeCalls[0]!;
    expect(changes.revset).toBe(`change_id(${reverseHex(C1)}) | change_id(${reverseHex(C2)})`);
    expect(changes.skipSnapshot).toBe(true);
    expect(changes.pageSize).toBe(1_000);
    expect(t.model.getSnapshot().read?.subjects.get(C1)).toBe("first change");
  });

  it("follows the queue's pages up to 1,000", async () => {
    const daemon = new FakePipelineDaemon();
    daemon.pageCap = 200;
    daemon.queued = Array.from({ length: 1_200 }, (_, i) =>
      landing(`lnd_${String(i).padStart(4, "0")}`, `${HEX[0] ?? "0"}${String(i)}`.padEnd(32, "0")),
    );
    const t = setup({ daemon });
    await flush();
    expect(t.daemon.landingCalls).toHaveLength(5);
    expect(ids(t.model)).toHaveLength(1_000);
    expect(ids(t.model)?.[0]).toBe("lnd_0000");
    expect(ids(t.model)?.at(-1)).toBe("lnd_0999");
  });

  it("asks on transitions, landings, batches and undos only", async () => {
    const t = setup({ daemon: withTwo() });
    await flush();
    expect(t.daemon.landingCalls).toHaveLength(1);
    for (const kind of [
      OperationKind.TRANSITION,
      OperationKind.LAND,
      OperationKind.BATCH,
      OperationKind.UNDO,
    ]) {
      const before = t.daemon.landingCalls.length;
      t.push(operation(`o-${String(kind)}`, REPO, T, { kind }));
      await flush(MIN_SPACING_MS);
      expect(t.daemon.landingCalls.length, `kind ${String(kind)}`).toBe(before + 1);
    }
    t.push(operation("snapshot", REPO, T, { kind: OperationKind.SNAPSHOT }));
    t.push(operation("other", "ffff", T, { kind: OperationKind.BATCH }));
    await flush(MIN_SPACING_MS);
    expect(t.daemon.landingCalls).toHaveLength(5);
  });

  it("a job's claim asks, its progress does not", async () => {
    const t = setup({ daemon: withTwo() });
    await flush();
    expect(t.daemon.landingCalls).toHaveLength(1);
    const job = (state: JobState, done: bigint) =>
      presenceFrame(
        [
          {
            id: "job1",
            kind: PresenceKind.JOB,
            repoId: REPO,
            job: {
              jobId: "job_1",
              state,
              kinds: ["test"],
              progress: { phase: "test", done, total: 10n, unit: "tests" },
            },
          },
        ],
        true,
      );
    t.presence.applyFrame(job(JobState.QUEUED, 0n));
    await flush(MIN_SPACING_MS);
    expect(t.daemon.landingCalls).toHaveLength(2);
    t.presence.applyFrame(job(JobState.RUNNING, 1n));
    await flush(MIN_SPACING_MS);
    expect(t.daemon.landingCalls).toHaveLength(3);
    t.presence.applyFrame(job(JobState.RUNNING, 2n));
    await flush(4 * MIN_SPACING_MS);
    expect(t.daemon.landingCalls).toHaveLength(3);
  });

  it("polls while something is queued or in flight", async () => {
    const t = setup({ daemon: withTwo() });
    await flush();
    expect(t.daemon.landingCalls).toHaveLength(1);
    vi.advanceTimersByTime(POLL_MS);
    await flush();
    expect(t.daemon.landingCalls).toHaveLength(2);
    t.daemon.queued = [];
    t.daemon.batches = [];
    vi.advanceTimersByTime(POLL_MS);
    await flush();
    expect(t.daemon.landingCalls).toHaveLength(3);
    vi.advanceTimersByTime(5 * POLL_MS);
    await flush();
    expect(t.daemon.landingCalls).toHaveLength(3);
  });

  it("a failed read keeps the last one", async () => {
    const daemon = withTwo();
    const t = setup({ daemon });
    await flush();
    expect(t.model.getSnapshot().read?.queued).toHaveLength(2);
    daemon.failList = daemonError(Code.Internal, { reason: "INTERNAL" });
    t.push(operation("o-fail", REPO, T, { kind: OperationKind.LAND }));
    await flush(MIN_SPACING_MS);
    expect(t.model.getSnapshot().read?.queued).toHaveLength(2);
    expect(t.model.getSnapshot().error?.code).toBe(Code.Internal);
    expect(t.model.getSnapshot().fatal).toBeNull();
    t.stop();

    const missing = new FakePipelineDaemon();
    missing.failList = daemonError(Code.NotFound, { reason: "REPOSITORY_NOT_FOUND" });
    const first = setup({ daemon: missing });
    await flush();
    expect(first.model.getSnapshot().read).toBeNull();
    expect(first.model.getSnapshot().fatal?.code).toBe(Code.NotFound);
    first.stop();
  });

  it("keeps the daemon's batches and stages", async () => {
    const daemon = new FakePipelineDaemon();
    daemon.batches = [
      batch("bat_1", {
        state: BatchState.TESTING,
        members: [member(1, "lnd_1", C1)],
        trials: [trial(1, { result: TrialResult.UNSPECIFIED })],
      }),
      batch("bat_0", {
        state: BatchState.FINISHED,
        members: [member(1, "lnd_2", C2, { result: BatchMemberResult.LANDED })],
      }),
    ];
    const t = setup({ daemon });
    await flush();
    const read = t.model.getSnapshot().read;
    expect(read?.batches.map((b) => b.id)).toEqual(["bat_1", "bat_0"]);
    expect(read?.batches[0]?.state).toBe(BatchState.TESTING);
    expect(read?.batches[0]?.members[0]?.result).toBe(BatchMemberResult.UNSPECIFIED);
  });
});
