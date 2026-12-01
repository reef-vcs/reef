// R3.35 test 27: the Conflicts tab over an in-memory daemon: the open
// conflicts in the daemon's order, the queue first, each linking its page,
// and a read on an assignment's operation but not on a snapshot.
import { create } from "@bufbuild/protobuf";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  ConflictAssignmentState,
  ConflictTier,
  ConflictTierDecisionSchema,
} from "../gen/reef/api/v1/assignments_pb";
import { ChangeSchema } from "../gen/reef/api/v1/changes_pb";
import { OperationKind, OperationSchema } from "../gen/reef/api/v1/operations_pb";
import { OperationStore } from "../live/operations";
import { MIN_SPACING_MS } from "../live/paced";
import { PresenceStore } from "../live/presence";
import type { Live } from "../live/share";
import { Code } from "@connectrpc/connect";
import {
  daemonError,
  immediateFrames,
  operationsFrame,
  presenceFrame,
  settle,
} from "../test/fakes";
import { FakeConflictDaemon, REPO, assignment } from "../test/conflict-daemon";
import { act, cleanup, render, screen, within } from "../test/testing-library";
import { reverseHex, shortId } from "../ui/ids";
import { ConflictList } from "./Conflicts";

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

const A = "a1".padEnd(32, "0");
const B = "b1".padEnd(32, "0");
const C = "c1".padEnd(32, "0");

async function flush() {
  await act(async () => {
    await settle(400);
  });
}

/** Past the reads' spacing (live/paced.ts). */
async function later() {
  await act(async () => {
    await vi.advanceTimersByTimeAsync(MIN_SPACING_MS + 50);
    await settle(400);
  });
}

function setup(daemon: FakeConflictDaemon, at = "") {
  const operations = new OperationStore(immediateFrames);
  operations.applyFrame(operationsFrame({ live: true, cursor: "c0" }));
  const presence = new PresenceStore(immediateFrames);
  presence.beginResync();
  presence.applyFrame(presenceFrame([], true));
  const live = { operations, presence } as unknown as Live;
  render(
    <ConflictList
      repo={REPO}
      at={at}
      connection={daemon.connection()}
      live={live}
      frame={immediateFrames}
      onSessionInvalid={() => undefined}
    />,
  );
  let cursor = 1;
  return (kind: OperationKind) => {
    operations.applyFrame(
      operationsFrame({
        operations: [create(OperationSchema, { id: `op${String(cursor)}`, repoId: REPO, kind })],
        live: true,
        cursor: `c${String(cursor++)}`,
      }),
    );
  };
}

const ask = create(ConflictTierDecisionSchema, { tier: ConflictTier.ASK });

describe("the Conflicts tab", () => {
  it("the queue first, as the daemon orders it", async () => {
    const daemon = new FakeConflictDaemon();
    daemon.assignments = [
      assignment("asg_a", {
        changeId: A,
        state: ConflictAssignmentState.QUEUED,
        queuePosition: 1,
        tier: ask,
      }),
      assignment("asg_b", { changeId: B, state: ConflictAssignmentState.QUEUED, queuePosition: 2 }),
      assignment("asg_c", {
        changeId: C,
        state: ConflictAssignmentState.ASSIGNED,
        owner: { agent: "claude@laptop" },
      }),
    ];
    daemon.changes = [
      create(ChangeSchema, { changeId: A, description: "Queued first\n\nbody" }),
      create(ChangeSchema, { changeId: C, description: "Being resolved" }),
    ];
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
    const push = setup(daemon);
    await later();
    const rows = within(screen.getByRole("list")).getAllByRole("listitem");
    expect(rows.map((row) => within(row).getByRole("link").textContent)).toEqual([
      "Queued first",
      shortId(reverseHex(B)),
      "Being resolved",
    ]);
    expect(within(rows[0]!).getByRole("link").getAttribute("href")).toBe(
      `/repos/${REPO}/conflicts/${A}`,
    );
    expect(rows[0]!.textContent).toContain("#1");
    expect(rows[0]!.textContent).toContain("tier ask");
    expect(rows[1]!.textContent).toContain("#2");
    expect(rows[2]!.textContent).toContain("claude@laptop");
    expect(rows[2]!.textContent).toContain("1 of 3 attempts");
    expect(screen.queryByText("No conflict is open.")).toBeNull();
    expect(daemon.changeCalls[0]?.skipSnapshot).toBe(true);

    const reads = daemon.listCalls.length;
    push(OperationKind.SNAPSHOT);
    await later();
    expect(daemon.listCalls).toHaveLength(reads);
    push(OperationKind.CONFLICT_ASSIGNMENT);
    await later();
    expect(daemon.listCalls).toHaveLength(reads + 1);
  });

  it("leaves its error when a later read succeeds", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
    const daemon = new FakeConflictDaemon();
    daemon.failList = daemonError(Code.Internal, { reason: "INTERNAL" });
    const push = setup(daemon);
    await later();
    expect(screen.queryByText("No conflict is open.")).toBeNull();
    daemon.failList = undefined;
    push(OperationKind.CONFLICT_ASSIGNMENT);
    await later();
    expect(screen.getByText("No conflict is open.")).toBeTruthy();
  });

  it("says when no conflict is open, and that it reads live", async () => {
    setup(new FakeConflictDaemon(), "op_1");
    await flush();
    expect(screen.getByText("No conflict is open.")).toBeTruthy();
    expect(screen.getByText("Conflicts are read live, not at an operation.")).toBeTruthy();
  });
});
