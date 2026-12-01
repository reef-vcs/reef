// R3.35 tests 14 to 18: the conflict page's live read over an in-memory
// daemon and the stores the test feeds.
import { create } from "@bufbuild/protobuf";
import { Code } from "@connectrpc/connect";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  ConflictAssignmentReason,
  ConflictAssignmentState,
  ConflictAssignmentEventSchema,
} from "../gen/reef/api/v1/assignments_pb";
import { CommentEventSchema, CommentKind, HelpState } from "../gen/reef/api/v1/comment_event_pb";
import { CommentSchema, type Comment } from "../gen/reef/api/v1/comments_pb";
import {
  ConflictAttribution,
  ConflictHunkSchema,
  ConflictHunkTermSchema,
  ConflictKind,
  ConflictSideProvenanceSchema,
  ConflictSourceSchema,
  ConflictTermRole,
  ConflictTermSchema,
  type Conflict,
} from "../gen/reef/api/v1/conflicts_pb";
import { ChangeExplanationSchema } from "../gen/reef/api/v1/history_pb";
import {
  ChangeEffectSchema,
  OperationEffectsSchema,
  OperationKind,
  OperationSchema,
  type Operation,
} from "../gen/reef/api/v1/operations_pb";
import { ProvenanceContextSchema, ProvenanceRecordSchema } from "../gen/reef/api/v1/provenance_pb";
import { Backoff } from "../live/backoff";
import { OperationStore } from "../live/operations";
import { MIN_SPACING_MS } from "../live/paced";
import { PresenceStore } from "../live/presence";
import {
  daemonError,
  immediateFrames,
  operationsFrame,
  presenceFrame,
  settle,
} from "../test/fakes";
import { FakeConflictDaemon, REPO, T, assignment, conflict, file } from "../test/conflict-daemon";
import { reverseHex } from "../ui/ids";
import { ConflictModel, FILES_SHOWN } from "./conflict-model";

const CHANGE = "c1".padEnd(32, "0");
const OTHER = "c2".padEnd(32, "0");
const REV = reverseHex(CHANGE);
const SHA = "0123456789abcdef";

afterEach(() => {
  vi.useRealTimers();
});

function setup({ daemon = new FakeConflictDaemon(), live = true } = {}) {
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
  vi.setSystemTime(T);
  const operations = new OperationStore(immediateFrames);
  if (live) operations.applyFrame(operationsFrame({ live: true, cursor: "c0" }));
  const presence = new PresenceStore(immediateFrames);
  presence.beginResync();
  presence.applyFrame(presenceFrame([], true));
  const model = new ConflictModel(
    daemon.connection(),
    operations,
    presence,
    immediateFrames,
    vi.fn(),
    REPO,
    CHANGE,
  );
  const stop = model.start();
  let cursor = 1;
  const push = (...ops: Operation[]) => {
    operations.applyFrame(
      operationsFrame({ operations: ops, live: true, cursor: `c${String(cursor++)}` }),
    );
  };
  return { daemon, model, stop, push };
}

async function flush(ms = 0) {
  await settle(200);
  vi.advanceTimersByTime(ms);
  await settle(200);
}

function operation(
  id: string,
  init: {
    kind?: OperationKind;
    comment?: string;
    conflict?: string;
    changes?: string[];
    changeCount?: number;
  } = {},
): Operation {
  return create(OperationSchema, {
    id,
    repoId: REPO,
    kind: init.kind ?? OperationKind.DESCRIBE,
    conflictEvents: init.conflict
      ? [
          create(ConflictAssignmentEventSchema, {
            id: `cae_${id}`,
            changeId: init.conflict,
            assignmentId: "asg_1",
          }),
        ]
      : [],
    comments: init.comment
      ? [
          create(CommentEventSchema, {
            changeId: init.comment,
            commentId: `cmt_${id}`,
            event: "comment",
          }),
        ]
      : [],
    effects: create(OperationEffectsSchema, {
      changes: (init.changes ?? []).map((each) => create(ChangeEffectSchema, { changeId: each })),
      changeCount: init.changeCount ?? init.changes?.length ?? 0,
    }),
  });
}

/** A two-sided conflict with a file, a verified side declaring an instruction. */
function twoSided(): Conflict {
  const side = (index: number, changeId: string, role: ConflictTermRole) =>
    create(ConflictTermSchema, {
      index,
      role,
      source: create(ConflictSourceSchema, {
        changeId,
        commitId: `${changeId}c0ffee`.padEnd(40, "0"),
        attribution: ConflictAttribution.VERIFIED,
      }),
      provenance:
        role === ConflictTermRole.SIDE
          ? create(ConflictSideProvenanceSchema, {
              changeId,
              latestRecord: create(ProvenanceRecordSchema, {
                agent: `agent-${changeId.slice(0, 1)}`,
                context: create(ProvenanceContextSchema, { instructionSha256: SHA }),
              }),
            })
          : undefined,
    });
  return conflict(CHANGE, {
    arity: 2,
    terms: [
      side(0, CHANGE, ConflictTermRole.SIDE),
      side(1, OTHER, ConflictTermRole.BASE),
      side(2, OTHER, ConflictTermRole.SIDE),
    ],
    files: [
      file("conflict.txt", {
        hunks: [
          create(ConflictHunkSchema, {
            resolved: false,
            terms: ["from a", "base", "from b"].map((text, index) =>
              create(ConflictHunkTermSchema, { index, text, startLine: 2, lineCount: 1 }),
            ),
          }),
        ],
      }),
    ],
    filesTotal: 1,
    introduced: 1,
  });
}

function helpComment(assignmentId: string): Comment {
  return create(CommentSchema, {
    id: "cmt_help",
    changeId: CHANGE,
    kind: CommentKind.HELP_REQUEST,
    text: "Which line wins?",
    help: {
      state: HelpState.OPEN,
      assignmentId,
      conflictId: "cfl_1",
      question: "Which line wins?",
    },
  });
}

function withConflict(daemon: FakeConflictDaemon) {
  daemon.conflicts.set(REV, twoSided());
  daemon.events = [
    create(ConflictAssignmentEventSchema, {
      id: "cae_1",
      seq: 1n,
      changeId: CHANGE,
      toState: ConflictAssignmentState.ASSIGNED,
    }),
  ];
  return daemon;
}

describe("reads", () => {
  it("reads nothing until the stream is live, then reads once", async () => {
    const daemon = withConflict(new FakeConflictDaemon());
    daemon.help = [helpComment("asg_1")];
    daemon.explained = [
      create(ChangeExplanationSchema, {
        changeId: CHANGE,
        instructions: [{ sha256: SHA, records: 1, comment: { id: "cmt_1", text: "do the thing" } }],
      }),
    ];
    const { push } = setup({ daemon, live: false });
    await flush();
    expect(daemon.assignmentCalls).toHaveLength(0);
    push(operation("op_1", { changes: [CHANGE] }));
    await flush(MIN_SPACING_MS);
    expect(daemon.assignmentCalls).toHaveLength(1);
    expect(daemon.assignmentCalls[0]?.assignment).toBe(REV);
    expect(daemon.assignmentCalls[0]?.pageSize).toBe(1_000);
    expect(daemon.conflictCalls).toHaveLength(1);
    expect(daemon.conflictCalls[0]).toMatchObject({
      revision: REV,
      hunks: true,
      skipSnapshot: true,
      pageSize: FILES_SHOWN,
      kind: ConflictKind.TREE,
    });
    expect(daemon.commentCalls[0]?.kinds).toEqual([CommentKind.HELP_REQUEST]);
    expect(daemon.explainCalls[0]?.changeIds).toEqual([CHANGE, OTHER]);
  });

  it("reads a closed assignment at its last conflicted commit", async () => {
    const closed = "c0ffee".padEnd(40, "0");
    const daemon = new FakeConflictDaemon();
    daemon.assignment = assignment("asg_1", {
      state: ConflictAssignmentState.CLOSED,
      reason: ConflictAssignmentReason.RESOLVED,
      commitId: closed,
    });
    daemon.conflicts.set(closed, twoSided());
    const { model } = setup({ daemon });
    await flush();
    expect(daemon.conflictCalls[0]?.revision).toBe(closed);
    expect(model.getSnapshot().read?.before).toBe(closed);
    expect(model.getSnapshot().read?.conflict?.id).toBe(twoSided().id);

    const gone = new FakeConflictDaemon();
    gone.assignment = daemon.assignment;
    const { model: second } = setup({ daemon: gone });
    await flush();
    expect(second.getSnapshot().read?.conflict).toBeNull();
    expect(second.getSnapshot().fatal).toBeNull();
    expect(second.getSnapshot().read?.before).toBe(closed);
  });
});

describe("asks", () => {
  it("asks on operations about the change only", async () => {
    const daemon = withConflict(new FakeConflictDaemon());
    const { push } = setup({ daemon });
    await flush();
    expect(daemon.assignmentCalls).toHaveLength(1);
    const asking = [
      operation("op_conflict", { conflict: CHANGE }),
      operation("op_comment", { comment: CHANGE }),
      operation("op_changes", { changes: [CHANGE] }),
      operation("op_capped", { changes: [], changeCount: 3 }),
      operation("op_undo", { kind: OperationKind.UNDO }),
    ];
    for (const [index, op] of asking.entries()) {
      push(op);
      await flush(MIN_SPACING_MS);
      expect(daemon.assignmentCalls, `op ${String(index)}`).toHaveLength(index + 2);
    }
    const before = daemon.assignmentCalls.length;
    push(operation("op_other_snapshot", { kind: OperationKind.SNAPSHOT, changes: [OTHER] }));
    await flush(MIN_SPACING_MS);
    push(operation("op_other_conflict", { conflict: OTHER }));
    await flush(MIN_SPACING_MS);
    expect(daemon.assignmentCalls).toHaveLength(before);
  });
});

describe("explanations", () => {
  it("explains once per conflict", async () => {
    const daemon = withConflict(new FakeConflictDaemon());
    const { push } = setup({ daemon });
    await flush();
    expect(daemon.explainCalls).toHaveLength(1);
    push(operation("op_same", { changes: [CHANGE] }));
    await flush(MIN_SPACING_MS);
    expect(daemon.explainCalls).toHaveLength(1);
    daemon.conflicts.set(
      REV,
      conflict(CHANGE, {
        id: "cfl_other",
        arity: 2,
        terms: twoSided().terms,
        filesTotal: 0,
      }),
    );
    push(operation("op_new", { changes: [CHANGE] }));
    await flush(MIN_SPACING_MS);
    expect(daemon.explainCalls).toHaveLength(2);
  });

  it("leaves the instructions empty when the explanation fails, and the read whole", async () => {
    const daemon = withConflict(new FakeConflictDaemon());
    daemon.failExplain = daemonError(Code.Unavailable, {});
    const { model } = setup({ daemon });
    await flush();
    expect(model.getSnapshot().read?.instructions.size).toBe(0);
    expect(model.getSnapshot().read?.conflict?.files[0]?.hunks[0]?.terms).toHaveLength(3);
  });
});

describe("failures", () => {
  it("keeps the last read when a later one fails", async () => {
    const daemon = withConflict(new FakeConflictDaemon());
    const { push, model } = setup({ daemon });
    await flush();
    expect(model.getSnapshot().read?.conflict).not.toBeNull();
    daemon.failConflict = daemonError(Code.NotFound, { reason: "REVISION_NOT_FOUND" });
    push(operation("op_1", { changes: [CHANGE] }));
    await flush(MIN_SPACING_MS);
    expect(model.getSnapshot().error?.reason).toBe("REVISION_NOT_FOUND");
    expect(model.getSnapshot().read?.conflict).not.toBeNull();
    expect(model.getSnapshot().fatal).toBeNull();
  });

  it("is fatal on a first read that names no change", async () => {
    const daemon = new FakeConflictDaemon();
    daemon.failAssignment = daemonError(Code.NotFound, { reason: "REVISION_NOT_FOUND" });
    const { model } = setup({ daemon });
    await flush();
    expect(model.getSnapshot().fatal?.message).toBe(`No change ${CHANGE} in this repository.`);
  });

  it("keeps the error of a first read that is not about the change", async () => {
    const daemon = new FakeConflictDaemon();
    daemon.failAssignment = daemonError(Code.PermissionDenied, { reason: "ACCESS_DENIED" });
    const { model } = setup({ daemon });
    await flush();
    expect(model.getSnapshot().fatal?.reason).toBe("ACCESS_DENIED");
    expect(model.getSnapshot().fatal?.message).not.toMatch(/^No change/);
  });

  it("keeps the help shown when a later help read fails, and says so", async () => {
    const daemon = withConflict(new FakeConflictDaemon());
    daemon.help = [helpComment("asg_1")];
    const { push, model } = setup({ daemon });
    await flush();
    expect(model.getSnapshot().read?.help.map((c) => c.id)).toEqual(["cmt_help"]);
    daemon.failComments = daemonError(Code.Unavailable, { reason: "UNAVAILABLE" });
    push(operation("op_1", { changes: [CHANGE] }));
    await flush(MIN_SPACING_MS);
    expect(model.getSnapshot().read?.help.map((c) => c.id)).toEqual(["cmt_help"]);
    expect(model.getSnapshot().read?.conflict).not.toBeNull();
    expect(model.getSnapshot().error?.reason).toBe("UNAVAILABLE");
    daemon.failComments = undefined;
    push(operation("op_2", { changes: [CHANGE] }));
    await flush(MIN_SPACING_MS);
    expect(model.getSnapshot().error).toBeNull();
  });

  it("reads again after a help read no answer came to, with no operation", async () => {
    const daemon = withConflict(new FakeConflictDaemon());
    daemon.help = [helpComment("asg_1")];
    const { push, model } = setup({ daemon });
    await flush();
    daemon.failComments = daemonError(Code.Unavailable, { reason: "UNAVAILABLE" });
    push(operation("op_1", { changes: [CHANGE] }));
    await flush(MIN_SPACING_MS);
    expect(model.getSnapshot().error?.reason).toBe("UNAVAILABLE");
    daemon.failComments = undefined;
    await flush(Backoff.PAGE_MS);
    expect(model.getSnapshot().error).toBeNull();
  });
});
