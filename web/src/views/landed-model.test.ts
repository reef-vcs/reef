// R3.47 tests 15 to 21: the landed history's model over an in-memory daemon
// and the stores the test feeds.
import { Code } from "@connectrpc/connect";
import { afterEach, describe, expect, it, vi } from "vitest";
import { LandingOutcome } from "../gen/reef/api/v1/landing_pb";
import { OperationKind } from "../gen/reef/api/v1/operations_pb";
import { OperationStore } from "../live/operations";
import { MIN_SPACING_MS } from "../live/paced";
import { PresenceStore } from "../live/presence";
import {
  daemonError,
  immediateFrames,
  operation,
  operationsFrame,
  presenceFrame,
  settle,
} from "../test/fakes";
import {
  FakeLandedDaemon,
  HEAD_OP,
  REPO,
  T,
  change,
  explanation,
  landing,
} from "../test/landed-daemon";
import { CAP, SETTLE_MS } from "./landed-logic";
import { LandedModel } from "./landed-model";
import type { LandedParams } from "./landed-route";

afterEach(() => {
  vi.useRealTimers();
});

const POINT = "a".repeat(128);

function setup({
  daemon = new FakeLandedDaemon(),
  live = true,
  params = {},
}: { daemon?: FakeLandedDaemon; live?: boolean; params?: Partial<LandedParams> } = {}) {
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
  vi.setSystemTime(T);
  const operations = new OperationStore(immediateFrames);
  if (live) operations.applyFrame(operationsFrame({ live: true, cursor: "c0" }));
  const presence = new PresenceStore(immediateFrames);
  presence.beginResync();
  presence.applyFrame(presenceFrame([], true));
  const model = new LandedModel(
    daemon.connection(),
    operations,
    presence,
    immediateFrames,
    vi.fn(),
    {
      repo: REPO.slice(0, 8),
      dest: "",
      change: "",
      at: "",
      ...params,
    },
  );
  const stop = model.start();
  let cursor = 1;
  const push = (...ops: ReturnType<typeof operation>[]) => {
    operations.applyFrame(
      operationsFrame({ operations: ops, live: true, cursor: `c${String(cursor++)}` }),
    );
  };
  return { daemon, operations, model, stop, push };
}

async function flush(ms = 0) {
  await settle(200);
  vi.advanceTimersByTime(ms);
  await settle(200);
}

/** Three commits on main: two landed by Reef, the oldest from outside. */
function withThree(): FakeLandedDaemon {
  const daemon = new FakeLandedDaemon();
  const [c3, c2, c1] = [change(3), change(2), change(1)];
  daemon.history = [c3, c2, c1];
  daemon.explained.set(c3.changeId, explanation(c3, landing("op3")));
  daemon.explained.set(c2.changeId, explanation(c2, landing("op2")));
  daemon.landings = [landing("op3"), landing("op2", { destination: "release" }), landing("op1")];
  return daemon;
}

/** A new landed commit on top of the history, explained with its landing or not yet. */
function landNew(daemon: FakeLandedDaemon, n: number, recorded: boolean) {
  const landed = change(n);
  daemon.history = [landed, ...daemon.history];
  if (recorded)
    daemon.explained.set(landed.changeId, explanation(landed, landing(`op${String(n)}`)));
  return landed;
}

const commits = (model: LandedModel) => model.getSnapshot().read?.entries.map((c) => c.commitId);

describe("LandedModel", () => {
  it("reads nothing until live, then once", async () => {
    const t = setup({ daemon: withThree(), live: false });
    await flush();
    expect(t.daemon.listCalls).toHaveLength(0);
    t.operations.applyFrame(operationsFrame({ live: true, cursor: "c0" }));
    await flush();
    expect(t.daemon.listCalls).toHaveLength(1);
    const list = t.daemon.listCalls[0]!;
    expect(list.revset).toBe("first_ancestors(trunk()) ~ root()");
    expect(list.skipSnapshot).toBe(true);
    expect(list.pageSize).toBe(50);
    expect(list.atOperation).toBe("");
    expect(t.daemon.explainCalls).toHaveLength(1);
    expect(t.daemon.explainCalls[0]!.changeIds).toEqual(t.daemon.history.map((c) => c.changeId));
    expect(t.daemon.landingCalls).toHaveLength(1);
    expect(t.daemon.landingCalls[0]!.outcomes).toEqual([LandingOutcome.LANDED]);
    expect(t.daemon.landingCalls[0]!.pageSize).toBe(100);
    const read = t.model.getSnapshot().read!;
    expect(read.destinations).toEqual(["main", "release"]);
    expect(read.older).toEqual({ token: "", at: HEAD_OP });
    expect(read.explanations.get(t.daemon.history[0]!.commitId)?.landing?.operationId).toBe("op3");
  });

  it("asks on landings, undos and outside writes only", async () => {
    const t = setup({ daemon: withThree() });
    await flush();
    for (const kind of [
      OperationKind.LAND,
      OperationKind.UNDO,
      OperationKind.FETCH,
      OperationKind.EXTERNAL,
      OperationKind.IMPORT_REFS,
    ]) {
      const before = t.daemon.listCalls.length;
      t.push(operation(`o-${String(kind)}`, REPO, T, { kind }));
      await flush(MIN_SPACING_MS);
      expect(t.daemon.listCalls.length, `kind ${String(kind)}`).toBe(before + 1);
    }
    const before = t.daemon.listCalls.length;
    for (const kind of [OperationKind.SNAPSHOT, OperationKind.DESCRIBE, OperationKind.TRANSITION]) {
      t.push(operation(`o-${String(kind)}`, REPO, T, { kind }));
    }
    t.push(operation("other", "ffff", T, { kind: OperationKind.LAND }));
    await flush(4 * MIN_SPACING_MS);
    expect(t.daemon.listCalls).toHaveLength(before);
    expect(t.daemon.landingCalls).toHaveLength(1);
  });

  it("a live read joins the newest page and explains only what is new", async () => {
    const daemon = withThree();
    const t = setup({ daemon });
    await flush();
    const before = commits(t.model)!;
    const landed = landNew(daemon, 4, true);
    t.push(operation("op4", REPO, T, { kind: OperationKind.LAND }));
    await flush(MIN_SPACING_MS);
    expect(commits(t.model)).toEqual([landed.commitId, ...before]);
    expect(t.daemon.explainCalls.at(-1)?.changeIds).toEqual([landed.changeId, change(1).changeId]);
  });

  it("a landing not yet recorded is read again", async () => {
    const daemon = withThree();
    const t = setup({ daemon });
    await flush();
    const landed = landNew(daemon, 4, false);
    t.push(operation("op4", REPO, T, { kind: OperationKind.LAND }));
    await flush(MIN_SPACING_MS);
    const after = t.daemon.listCalls.length;
    await flush(SETTLE_MS);
    expect(t.daemon.listCalls).toHaveLength(after + 1);
    await flush(SETTLE_MS);
    await flush(SETTLE_MS);
    expect(t.daemon.listCalls).toHaveLength(after + 3);
    await flush(5 * SETTLE_MS);
    expect(t.daemon.listCalls, "at most three in a row").toHaveLength(after + 3);

    landNew(daemon, 5, false);
    t.push(operation("op5", REPO, T + 10_000, { kind: OperationKind.LAND }));
    await flush(MIN_SPACING_MS);
    const settled = t.daemon.listCalls.length;
    const newest = daemon.history[0]!;
    daemon.explained.set(newest.changeId, explanation(newest, landing("op5")));
    daemon.explained.set(landed.changeId, explanation(landed, landing("op4")));
    await flush(SETTLE_MS);
    expect(t.daemon.listCalls).toHaveLength(settled + 1);
    await flush(5 * SETTLE_MS);
    expect(t.daemon.listCalls).toHaveLength(settled + 1);
    expect(
      t.model.getSnapshot().read?.explanations.get(newest.commitId)?.landing?.operationId,
    ).toBe("op5");
  });

  it("at an operation", async () => {
    const daemon = withThree();
    daemon.operations.set(POINT, operation(POINT, REPO, T, { kind: OperationKind.LAND }));
    daemon.at.set(POINT, daemon.history.slice(1));
    const t = setup({ daemon, params: { at: POINT.slice(0, 16) } });
    await flush();
    expect(t.daemon.getCalls[0]?.operationId).toBe(POINT.slice(0, 16));
    expect(t.daemon.listCalls[0]?.atOperation).toBe(POINT);
    expect(t.model.getSnapshot().frozenAt?.id).toBe(POINT);
    expect(commits(t.model)).toEqual(daemon.history.slice(1).map((c) => c.commitId));
    t.push(operation("op9", REPO, T, { kind: OperationKind.LAND }));
    await flush(4 * MIN_SPACING_MS);
    expect(t.daemon.listCalls).toHaveLength(1);
    t.model.refreshNow();
    await flush(4 * MIN_SPACING_MS);
    expect(t.daemon.listCalls, "a resumed stream does not read a point again").toHaveLength(1);
  });

  it("older pages", async () => {
    const daemon = new FakeLandedDaemon();
    daemon.history = Array.from({ length: 1_100 }, (_, i) => change(1_100 - i));
    const t = setup({ daemon });
    await flush();
    expect(commits(t.model)).toHaveLength(50);
    const first = t.model.getSnapshot().read!.older;
    await t.model.loadOlder();
    await flush();
    const call = t.daemon.listCalls.at(-1)!;
    expect(call.pageToken).toBe(first.token);
    expect(call.atOperation).toBe(HEAD_OP);
    expect(commits(t.model)).toHaveLength(100);
    expect(t.daemon.explainCalls.at(-1)?.changeIds).toHaveLength(50);
    for (let i = 0; i < 30; i++) await t.model.loadOlder();
    expect(commits(t.model)).toHaveLength(CAP);
    const calls = t.daemon.listCalls.length;
    await t.model.loadOlder();
    expect(t.daemon.listCalls).toHaveLength(calls);
  });

  it("a landing during an older page keeps both", async () => {
    const daemon = new FakeLandedDaemon();
    daemon.history = Array.from({ length: 120 }, (_, i) => change(120 - i));
    const t = setup({ daemon });
    await flush();
    let release: (value: undefined) => void = () => undefined;
    daemon.holdOlder = new Promise<undefined>((resolve) => {
      release = resolve;
    });
    const older = t.model.loadOlder();
    await flush();
    const landed = landNew(daemon, 200, true);
    t.push(operation("op200", REPO, T, { kind: OperationKind.LAND }));
    await flush(MIN_SPACING_MS);
    release(undefined);
    await older;
    await flush(MIN_SPACING_MS);
    const held = commits(t.model)!;
    expect(held[0]).toBe(landed.commitId);
    expect(held).toHaveLength(101);
  });

  it("names the trunk by the bookmark Reef landed onto", async () => {
    const daemon = new FakeLandedDaemon();
    const head = change(2, { bookmarks: ["agent-fix", "develop", "develop@origin"] });
    daemon.history = [head, change(1)];
    daemon.explained.set(
      head.changeId,
      explanation(head, landing("op2", { destination: "develop" })),
    );
    daemon.failLandings = daemonError(Code.Internal, { reason: "INTERNAL" });
    const t = setup({ daemon });
    await flush();
    expect(t.model.getSnapshot().read?.label).toBe("develop");
  });

  it("a failed read keeps the last one", async () => {
    const daemon = withThree();
    const t = setup({ daemon });
    await flush();
    daemon.failList = daemonError(Code.Internal, { reason: "INTERNAL" });
    t.push(operation("o-fail", REPO, T, { kind: OperationKind.LAND }));
    await flush(MIN_SPACING_MS);
    expect(commits(t.model)).toHaveLength(3);
    expect(t.model.getSnapshot().error?.code).toBe(Code.Internal);
    expect(t.model.getSnapshot().fatal).toBeNull();
    t.stop();

    const missing = new FakeLandedDaemon();
    missing.failList = daemonError(Code.NotFound, { reason: "REPOSITORY_NOT_FOUND" });
    const first = setup({ daemon: missing });
    await flush();
    expect(first.model.getSnapshot().read).toBeNull();
    expect(first.model.getSnapshot().fatal?.code).toBe(Code.NotFound);
    first.stop();
  });
});
