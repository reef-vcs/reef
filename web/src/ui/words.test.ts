// R3.09: a transition's sentence names what it did to the change.
import { describe, expect, it } from "vitest";
import { ConflictKind } from "../gen/reef/api/v1/conflicts_pb";
import { LifecycleState, TransitionCause } from "../gen/reef/api/v1/lifecycle_pb";
import { OperationKind, SnapshotKind } from "../gen/reef/api/v1/operations_pb";
import { CONFLICT_KIND_WORDS, operationSentence } from "./words";

describe("conflict kinds", () => {
  it("names an undone operation's mark", () => {
    expect(CONFLICT_KIND_WORDS[ConflictKind.UNDONE_OPERATION]).toBe("an undone operation below it");
    for (const kind of [
      ConflictKind.UNSPECIFIED,
      ConflictKind.TREE,
      ConflictKind.MISSING_DEPENDENCY,
      ConflictKind.UNDONE_OPERATION,
    ]) {
      expect(CONFLICT_KIND_WORDS[kind]).toBeTruthy();
    }
  });
});

describe("operationSentence for transitions", () => {
  const base = { kind: OperationKind.TRANSITION, snapshotKind: SnapshotKind.UNSPECIFIED };
  it.each([
    [LifecycleState.PROPOSED, "proposed a change"],
    [LifecycleState.WITHDRAWN, "withdrew a proposal"],
    [LifecycleState.DECLINED, "declined a proposal"],
    [LifecycleState.SUPERSEDED, "superseded a change"],
    [LifecycleState.LANDED, "recorded a landing"],
  ])("%s", (transitionTo, sentence) => {
    expect(operationSentence({ ...base, transitionTo })).toBe(sentence);
  });

  it("falls back without a transition", () => {
    expect(operationSentence(base)).toBe("moved a change through its lifecycle");
  });

  // R3.13: the landing service's dequeue and land.
  it("names a dequeue", () => {
    const transitions = [
      { from: LifecycleState.QUEUED, to: LifecycleState.PROPOSED },
    ] as unknown as NonNullable<Parameters<typeof operationSentence>[0]["transitions"]>;
    expect(operationSentence({ ...base, transitions })).toBe("returned a proposal from the queue");
  });

  // R3.10: a stack's transitions in one operation.
  it("names a stack", () => {
    const of = (from: LifecycleState, to: LifecycleState) =>
      [
        { from, to },
        { from, to },
        { from, to },
      ] as unknown as NonNullable<Parameters<typeof operationSentence>[0]["transitions"]>;
    expect(
      operationSentence({
        ...base,
        transitions: of(LifecycleState.DRAFT, LifecycleState.PROPOSED),
      }),
    ).toBe("proposed a stack of 3 changes");
    expect(
      operationSentence({
        ...base,
        transitions: of(LifecycleState.PROPOSED, LifecycleState.QUEUED),
      }),
    ).toBe("queued 3 changes");
  });

  // R3.11: the daemon's carries over a change below.
  it("names a carry", () => {
    const carried = [
      {
        from: LifecycleState.PROPOSED,
        to: LifecycleState.PROPOSED,
        cause: TransitionCause.DEPENDENCY,
      },
    ] as unknown as NonNullable<Parameters<typeof operationSentence>[0]["transitions"]>;
    expect(operationSentence({ ...base, transitions: carried })).toBe(
      "carried a proposal over a change below",
    );
  });

  it("names a landing", () => {
    expect(
      operationSentence({ kind: OperationKind.LAND, snapshotKind: SnapshotKind.UNSPECIFIED }),
    ).toBe("landed a change");
  });

  it("names a batch's landing and its trials", () => {
    const transitions = [
      { from: LifecycleState.QUEUED, to: LifecycleState.LANDED },
      { from: LifecycleState.QUEUED, to: LifecycleState.LANDED },
      { from: LifecycleState.QUEUED, to: LifecycleState.LANDED },
    ] as unknown as NonNullable<Parameters<typeof operationSentence>[0]["transitions"]>;
    expect(
      operationSentence({
        kind: OperationKind.LAND,
        snapshotKind: SnapshotKind.UNSPECIFIED,
        transitions,
      }),
    ).toBe("landed 3 changes");
    expect(
      operationSentence({ kind: OperationKind.BATCH, snapshotKind: SnapshotKind.UNSPECIFIED }),
    ).toBe("tested a batch of changes");
  });
});

// R3.12: a comment operation's sentence names its first event.
describe("operationSentence for comments", () => {
  const base = { kind: OperationKind.COMMENT, snapshotKind: SnapshotKind.UNSPECIFIED };
  it.each([
    ["comment", "commented on a change"],
    ["instruct", "wrote an instruction"],
    ["confirm", "confirmed an instruction"],
    ["claim", "took an instruction"],
    ["finish", "finished an instruction"],
    ["cancel", "cancelled an instruction"],
    ["ask", "asked for help"],
    ["withdraw", "withdrew a help request"],
    ["reopen", "reopened a help request"],
  ])("%s", (event, sentence) => {
    expect(operationSentence({ ...base, comments: [{ event }] })).toBe(sentence);
  });

  // R3.32: an answer's operation writes the instruction, then answers.
  it("names an answer over its instruction", () => {
    const comments = [{ event: "instruct" }, { event: "answer" }];
    expect(operationSentence({ ...base, comments })).toBe("answered a help request");
  });

  it("falls back without an event", () => {
    expect(operationSentence(base)).toBe("commented on a change");
  });
});

// #258: a publish names its remote and branch when its effects say.
describe("operationSentence for a publish", () => {
  const base = { kind: OperationKind.PUBLISH, snapshotKind: SnapshotKind.UNSPECIFIED };
  it("names the remote branch", () => {
    const effects = {
      bookmarks: [
        { name: "reef/kxyzwqrsmtlo", remote: "" },
        { name: "reef/kxyzwqrsmtlo", remote: "origin" },
      ],
    };
    expect(operationSentence({ ...base, effects })).toBe(
      "published a change to origin/reef/kxyzwqrsmtlo",
    );
  });
  it("names a landing push (R3.17)", () => {
    const effects = { bookmarks: [{ name: "main", remote: "origin" }] };
    const description = "reef: push landed main to origin/main (3 commits)";
    expect(operationSentence({ ...base, effects, description })).toBe(
      "pushed landed history to origin/main",
    );
    expect(operationSentence({ ...base, description })).toBe("pushed landed history");
  });
  it("falls back without effects", () => {
    expect(operationSentence(base)).toBe("published a change");
  });
});

// R3.47 test 51: a revert's operation has its words in every table.
describe("a revert operation", () => {
  it("is named in the feed, its label and its counts", async () => {
    const { operationLabel } = await import("./operation");
    const { summarize } = await import("../log/counts");
    const revert = { kind: OperationKind.REVERT, snapshotKind: SnapshotKind.UNSPECIFIED };
    expect(operationSentence(revert)).toBe("reverted landed work");
    expect(operationLabel(revert)).toBe("revert");
    const record = { ...revert, id: "b", parentIds: ["a"], endedAt: 1 };
    expect(summarize([record as never]).kinds).toEqual([["revert", 1]]);
  });
});
