// R3.35 tests 10 to 13: the conflict page's rules, words and events.
import { create, type MessageInitShape } from "@bufbuild/protobuf";
import { describe, expect, it } from "vitest";
import {
  ConflictAssignmentEventSchema,
  ConflictAssignmentReason,
  ConflictAssignmentState,
  ConflictTier,
  ConflictTierDecisionSchema,
} from "../gen/reef/api/v1/assignments_pb";
import {
  ConflictAssignmentSchema,
  ConflictAttribution,
  ConflictFileKind,
  ConflictFileSchema,
  ConflictSchema,
  IntentSignalKind,
  IntentSignalSchema,
  ConflictSideProvenanceSchema,
  ConflictSourceSchema,
  ConflictTermRole,
  ConflictTermSchema,
  type ConflictAssignment,
} from "../gen/reef/api/v1/conflicts_pb";
import { ProvenanceContextSchema, ProvenanceRecordSchema } from "../gen/reef/api/v1/provenance_pb";
import { ChangeSchema } from "../gen/reef/api/v1/changes_pb";
import {
  assignmentStage,
  actionsFor,
  changeHexOf,
  instructionChanges,
  lines,
  newestEvents,
  termName,
} from "./conflict-logic";
import {
  ATTRIBUTION_WORDS,
  buttonWords,
  FILE_KIND_WORDS,
  REASON_WORDS,
  signalWords,
  STATE_WORDS,
  TIER_WORDS,
  statusWords,
  tierWords,
} from "./conflict-words";

const HEX = "0123456789abcdef";

function conflict(arity: number, init: MessageInitShape<typeof ConflictSchema> = {}) {
  return create(ConflictSchema, { id: "cfl_1", arity, ...init });
}

function assignment(
  init: MessageInitShape<typeof ConflictAssignmentSchema> = {},
): ConflictAssignment {
  return create(ConflictAssignmentSchema, {
    id: "asg_1",
    changeId: HEX.repeat(2),
    state: ConflictAssignmentState.ASSIGNED,
    reason: ConflictAssignmentReason.DEFAULT,
    attempts: 0,
    attemptLimit: 3,
    ...init,
  });
}

function numbered(count: number) {
  return Array.from({ length: count }, (_, index) =>
    create(ConflictAssignmentEventSchema, { id: `cae_${String(index)}`, seq: BigInt(index) }),
  );
}

describe("the change a conflict is about", () => {
  it("names the assignment's change, then the conflict's, then the route's", () => {
    const assigned = assignment({ changeId: "aa".repeat(16) });
    const conflicted = conflict(2, {
      change: create(ChangeSchema, { changeId: "bb".repeat(16) }),
    });
    expect(changeHexOf({ assignment: assigned, conflict: conflicted }, "cc")).toBe("aa".repeat(16));
    expect(changeHexOf({ assignment: null, conflict: conflicted }, "zz")).toBe("bb".repeat(16));
    expect(changeHexOf(null, "cc")).toBe("cc");
    expect(changeHexOf({ assignment: null, conflict: null }, "zyxw")).toBe("0123");
    expect(changeHexOf(null, "not an id")).toBe("not an id");
  });
});

describe("term names", () => {
  it("names a two-sided conflict's terms", () => {
    const two = conflict(2);
    expect([0, 1, 2].map((index) => termName(two, index))).toEqual(["Side 1", "Base", "Side 2"]);
  });

  it("numbers a three-sided conflict's bases", () => {
    const three = conflict(3);
    expect([0, 1, 2, 3, 4].map((index) => termName(three, index))).toEqual([
      "Side 1",
      "Base 1",
      "Side 2",
      "Base 2",
      "Side 3",
    ]);
  });
});

describe("actions per state", () => {
  it("names each button, and only the go-ahead's count one", () => {
    const goAhead = "This is your go-ahead: an agent may attempt it.";
    expect(buttonWords("take", false)).toEqual({ label: "Take it over", attempts: false });
    expect(buttonWords("queue", false)).toEqual({
      label: "Queue it for a resolver",
      title: goAhead,
      attempts: false,
    });
    expect(buttonWords("allow", true)).toEqual({
      label: "Allow more attempts",
      title: goAhead,
      attempts: true,
    });
    expect(buttonWords("allow", false)).toEqual({
      label: "Let an agent try",
      title: goAhead,
      attempts: false,
    });
    expect(buttonWords("give-back", false)).toEqual({ label: "Give it back", attempts: false });
  });

  it("offers each row's buttons in order", () => {
    const ask = { state: ConflictAssignmentState.BLOCKED, reason: ConflictAssignmentReason.ASK };
    const out = {
      state: ConflictAssignmentState.BLOCKED,
      reason: ConflictAssignmentReason.ATTEMPTS,
    };
    expect(actionsFor(assignment({ state: ConflictAssignmentState.ASSIGNED }))).toEqual(["take"]);
    expect(actionsFor(assignment({ state: ConflictAssignmentState.QUEUED }))).toEqual(["take"]);
    expect(actionsFor(assignment({ state: ConflictAssignmentState.UNOWNED }))).toEqual([
      "queue",
      "take",
    ]);
    expect(actionsFor(assignment(ask))).toEqual(["allow", "take"]);
    expect(actionsFor(assignment(out))).toEqual(["allow", "take"]);
    expect(actionsFor(assignment({ state: ConflictAssignmentState.TAKEN }))).toEqual(["give-back"]);
    expect(actionsFor(assignment({ state: ConflictAssignmentState.CLOSED }))).toEqual([]);
    expect(actionsFor(null)).toEqual([]);
  });
});

describe("stages and words", () => {
  it("has words for every value", () => {
    const values = (enumObject: object) =>
      Object.values(enumObject).filter((value): value is number => typeof value === "number");
    // A table is a `Record<Enum, string>`; the number is one of its keys.
    const hasWords = (table: object, value: number) =>
      ((table as unknown as Record<number, string>)[value] ?? "") !== "";
    for (const value of values(ConflictAssignmentState)) {
      expect(hasWords(STATE_WORDS, value)).toBe(true);
    }
    for (const value of values(ConflictAssignmentReason)) {
      expect(hasWords(REASON_WORDS, value)).toBe(true);
    }
    for (const value of values(ConflictTier)) expect(hasWords(TIER_WORDS, value)).toBe(true);
    for (const value of values(ConflictAttribution)) {
      expect(hasWords(ATTRIBUTION_WORDS, value)).toBe(true);
    }
    for (const value of values(ConflictFileKind)) {
      expect(hasWords(FILE_KIND_WORDS, value)).toBe(true);
    }
  });

  it("reads a closed resolution as ended", () => {
    expect(
      assignmentStage(
        assignment({
          state: ConflictAssignmentState.CLOSED,
          reason: ConflictAssignmentReason.RESOLVED,
        }),
      ),
    ).toEqual({ state: "ended", label: "resolved" });
    expect(
      assignmentStage(
        assignment({
          state: ConflictAssignmentState.CLOSED,
          reason: ConflictAssignmentReason.UNSPECIFIED,
        }),
      ),
    ).toEqual({ state: "ended", label: "closed" });
  });

  it("says where a tier came from", () => {
    const ruled = assignment({
      tier: create(ConflictTierDecisionSchema, {
        tier: ConflictTier.ASK,
        rule: 0,
        policySha256: "abc",
      }),
    });
    expect(tierWords(ruled)).toContain("[[conflicts.rule]] #1");
    const defaults = assignment({
      tier: create(ConflictTierDecisionSchema, { tier: ConflictTier.APPROVE }),
    });
    expect(tierWords(defaults)).toContain("the defaults");
  });

  it("counts out the attempts a blocked one used", () => {
    const out = assignment({
      state: ConflictAssignmentState.BLOCKED,
      reason: ConflictAssignmentReason.ATTEMPTS,
      attempts: 3,
      attemptLimit: 3,
    });
    expect(text(statusWords(out))).toContain("out of attempts (3 of 3)");
  });

  // R3.29 test 21: an escalation's own sentence, and the word a reason gets.
  it("says an escalated conflict waits for an answer", () => {
    const asked = assignment({
      state: ConflictAssignmentState.BLOCKED,
      reason: ConflictAssignmentReason.INTENT,
    });
    expect(text(statusWords(asked))).toBe(
      "Its resolver asked a person what to build. Answering its question below lets it go on.",
    );
    expect(REASON_WORDS[ConflictAssignmentReason.INTENT]).toBe("its resolver asked what to build");
  });

  it("words each intent signal as the CLI does", () => {
    const file = create(ConflictFileSchema, {
      path: "tests/limits.rs",
      kind: ConflictFileKind.CONTENT,
    });
    expect(
      signalWords(
        create(IntentSignalSchema, {
          kind: IntentSignalKind.ASSERTIONS,
          hunk: 1,
          terms: [0, 2],
        }),
        file,
      ),
    ).toBe("sides 0 and 1 change the same assertion differently (hunk 1)");
    expect(
      signalWords(
        create(IntentSignalSchema, {
          kind: IntentSignalKind.REMOVAL,
          hunk: 2,
          terms: [2, 0],
        }),
        file,
      ),
    ).toBe("side 1 removes what side 0 changes (hunk 2)");
    expect(
      signalWords(
        create(IntentSignalSchema, { kind: IntentSignalKind.REMOVAL, terms: [0, 2] }),
        create(ConflictFileSchema, {
          path: "src/legacy.rs",
          kind: ConflictFileKind.MODIFY_DELETE,
        }),
      ),
    ).toBe("side 0 deletes the file side 1 changes");
  });
});

function text(parts: ReturnType<typeof statusWords>): string {
  return parts.map((part) => (typeof part === "string" ? part : "when")).join("");
}

describe("events and instructions", () => {
  it("cuts the history newest first", () => {
    const events = numbered(5);
    expect(newestEvents(events, 2, false).map((event) => event.seq)).toEqual([4n, 3n]);
    expect(newestEvents(events, 2, true)).toHaveLength(5);
  });

  it("lists each verified side's instruction once, and no base or label", () => {
    const instructions = (sha: string) =>
      create(ConflictSideProvenanceSchema, {
        latestRecord: create(ProvenanceRecordSchema, {
          context: create(ProvenanceContextSchema, { instructionSha256: sha }),
        }),
      });
    const term = (
      index: number,
      role: ConflictTermRole,
      changeId: string,
      attribution: ConflictAttribution,
      sha: string,
    ) =>
      create(ConflictTermSchema, {
        index,
        role,
        source: create(ConflictSourceSchema, { changeId, attribution }),
        provenance: attribution === ConflictAttribution.VERIFIED ? instructions(sha) : undefined,
      });
    const three = conflict(3, {
      terms: [
        term(0, ConflictTermRole.SIDE, "c1", ConflictAttribution.VERIFIED, "sha-1"),
        term(1, ConflictTermRole.BASE, "cB", ConflictAttribution.VERIFIED, "sha-b"),
        term(2, ConflictTermRole.SIDE, "c1", ConflictAttribution.VERIFIED, "sha-1"),
        term(3, ConflictTermRole.BASE, "cB2", ConflictAttribution.VERIFIED, "sha-b2"),
        term(4, ConflictTermRole.SIDE, "c2", ConflictAttribution.LABEL, "sha-2"),
      ],
    });
    expect(instructionChanges(three)).toEqual(["c1"]);
    expect(lines("one\ntwo\n")).toEqual(["one", "two"]);
    expect(lines("")).toEqual([]);
  });
});
