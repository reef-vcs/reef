// R3.47 tests 13 and 14, #478 test 15: which operations the page never
// offers to undo, in words, the read of later work on an operation's
// changes, and the calls an undo makes: the daemon's challenge, then the
// touch over it.
import { create, type MessageInitShape } from "@bufbuild/protobuf";
import { timestampFromMs } from "@bufbuild/protobuf/wkt";
import { describe, expect, it } from "vitest";
import { refusalError, type ReefError } from "../api/errors";
import { ErrorDetailSchema, ErrorKind } from "../gen/reef/api/v1/error_pb";
import { LifecycleState, TransitionCause } from "../gen/reef/api/v1/lifecycle_pb";
import { OperationKind, OperationSchema, type Operation } from "../gen/reef/api/v1/operations_pb";
import { base64url } from "../sign/bytes";
import { pageRpId } from "../sign/passkey";
import { passkey } from "../test/identity-daemon";
import { ASSERTION_CHALLENGE, FakeOplog, T } from "../test/oplog-daemon";
import { installAuthenticator, removeAuthenticator } from "../test/webauthn";
import { laterRequest, planWords, runUndo, undoRefusal } from "./undo-logic";

const REPO = "a3dda866c7e8f343";

function op(init: MessageInitShape<typeof OperationSchema> = {}): Operation {
  return create(OperationSchema, {
    id: "ab".repeat(64),
    repoId: REPO,
    parentIds: ["cd".repeat(64)],
    endedAt: timestampFromMs(1_800_000_000_000),
    ...init,
  });
}

const transition = (cause: TransitionCause, to = LifecycleState.PROPOSED) =>
  op({ kind: OperationKind.TRANSITION, transitions: [{ changeId: "c1", cause, to }] });

describe("refusals", () => {
  it("names why for each operation the daemon never undoes", () => {
    const cases: [Operation, string][] = [
      [op({ parentIds: [] }), "It is the root operation."],
      [op({ parentIds: ["a", "b"] }), "It merges concurrent operations."],
      [op({ kind: OperationKind.CREATE_WORKSPACE }), "It adds or forgets a workspace"],
      [op({ kind: OperationKind.RELEASE_WORKSPACE }), "It adds or forgets a workspace"],
      [op({ kind: OperationKind.MOVE_WORKSPACE }), "It moves a workspace"],
      [op({ kind: OperationKind.LAND }), "A landing moved its destination"],
      [op({ kind: OperationKind.BATCH }), "The landing service owns trial commits"],
      [op({ kind: OperationKind.PUBLISH }), "A publish pushed to a git remote"],
      [op({ kind: OperationKind.FETCH }), "A fetch records what the git remote has"],
      [op({ kind: OperationKind.IMPORT_REFS }), "It changed git refs or git's HEAD."],
      [op({ kind: OperationKind.COMMENT }), "It records comments"],
      [op({ kind: OperationKind.CONFLICT_ASSIGNMENT }), "It records conflict assignments"],
      [transition(TransitionCause.OBSERVED), "It records a landing seen on the destination"],
      [
        transition(TransitionCause.LANDING, LifecycleState.QUEUED),
        "The landing service queued the change",
      ],
      [
        transition(TransitionCause.LANDING, LifecycleState.LANDED),
        "A landing moved its destination",
      ],
      [
        transition(TransitionCause.LANDING, LifecycleState.PROPOSED),
        "The landing service returned the change to proposed",
      ],
    ];
    for (const [operation, words] of cases) {
      expect(undoRefusal(operation), OperationKind[operation.kind]).toMatch(
        new RegExp(`^${words.replace(/[.()?']/g, "\\$&")}`),
      );
    }
  });

  it("offers every other operation", () => {
    expect(undoRefusal(op({ kind: OperationKind.MOVE_WORKSPACE, isSnapshot: true }))).toBeNull();
    for (const kind of [
      OperationKind.DESCRIBE,
      OperationKind.SNAPSHOT,
      OperationKind.EDIT,
      OperationKind.ABANDON,
      OperationKind.REBASE,
      OperationKind.UNDO,
      OperationKind.EXTERNAL,
    ]) {
      expect(undoRefusal(op({ kind })), OperationKind[kind]).toBeNull();
    }
    expect(undoRefusal(transition(TransitionCause.REQUEST))).toBeNull();
  });
});

describe("the plan", () => {
  const refusal = (init: MessageInitShape<typeof ErrorDetailSchema>): ReefError =>
    refusalError(
      create(ErrorDetailSchema, {
        kind: ErrorKind.INVALID_ARGUMENT,
        chain: ["the daemon's message"],
        ...init,
      }),
    );

  it("says what the daemon would decide, one row per case", () => {
    expect(planWords(null)).toEqual({ kind: "go" });
    expect(
      planWords(
        refusal({
          reason: "OPERATION_NOT_UNDOABLE",
          metadata: { bookmark: "main", moved_off: "false" },
          hint: "Land a change that reverses what landed on main instead.",
        }),
      ),
    ).toEqual({
      kind: "refused",
      words:
        "It would take back what landed on main, and a landing is never undone. Land a change that reverses it instead.",
    });
    expect(
      planWords(
        refusal({
          reason: "OPERATION_NOT_UNDOABLE",
          metadata: { bookmark: "release", moved_off: "true" },
        }),
      ),
    ).toEqual({
      kind: "refused",
      words:
        "release no longer holds what this operation made: it was moved back or abandoned by hand after it landed, and a landing is never undone. Make the change again in a workspace.",
    });
    expect(planWords(refusal({ reason: "OPERATION_SUPERSEDED" }))).toEqual({ kind: "later" });
    expect(
      planWords(
        refusal({
          reason: "OPERATION_NOT_IN_HISTORY",
          hint: "Undo it where it was recorded.",
        }),
      ),
    ).toEqual({ kind: "refused", words: "Undo it where it was recorded." });
    expect(planWords(refusal({ reason: "OPERATION_NOT_OWNED" }))).toEqual({
      kind: "refused",
      words: "the daemon's message",
    });
  });
});

describe("the calls", () => {
  it("an undo starts, then signs the daemon's challenge", async () => {
    const authenticator = installAuthenticator();
    const oplog = new FakeOplog();
    oplog.passkeys = [passkey(oplog.identity, "MacBook Touch ID", 1)];
    const operation = oplog.add({ endedAt: T, kind: OperationKind.DESCRIBE, agent: "ann" });
    const steps: string[] = [];
    await runUndo(oplog.connection(), { operation }, (step) => steps.push(step));
    // StartUndo once, over the repository and the operation; the old
    // `ListPasskeys` round trip is gone (#478).
    expect(oplog.startUndoCalls).toHaveLength(1);
    expect(oplog.startUndoCalls[0]?.repo).toBe(oplog.repo);
    expect(oplog.startUndoCalls[0]?.operationId).toBe(operation.id);
    expect(oplog.listPasskeysCalls).toBe(0);
    expect(steps).toEqual(["touching", "sending"]);
    const asked = authenticator.gets[0]!;
    expect(base64url(new Uint8Array(asked.challenge as ArrayBuffer))).toBe(
      base64url(ASSERTION_CHALLENGE),
    );
    expect(asked.rpId).toBe(pageRpId());
    expect(asked.allowCredentials?.map((id) => new Uint8Array(id.id as ArrayBuffer))).toEqual([
      oplog.passkeys[0]!.credentialId,
    ]);
    const call = oplog.undoCalls[0]!;
    expect(call.repo).toBe(oplog.repo);
    expect(call.operationId).toBe(operation.id);
    expect(call.challenge).toEqual(new Uint8Array(32).fill(7));
    expect(call.presence?.credentialId).toEqual(oplog.passkeys[0]!.credentialId);
    removeAuthenticator();
  });
});

describe("later work", () => {
  it("asks for operations on the changes after this one", () => {
    const operation = op({
      kind: OperationKind.TRANSITION,
      effects: { changes: [{ changeId: "c1" }, { changeId: "c2" }, { changeId: "c1" }] },
      transitions: [{ changeId: "c3" }],
    });
    expect(laterRequest(REPO, operation)).toEqual({
      repo: REPO,
      filter: { changes: ["c1", "c2", "c3"] },
      endedAfter: operation.endedAt,
      pageSize: 20,
    });
    expect(laterRequest(REPO, op())).toBeNull();
  });
});
