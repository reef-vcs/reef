// A behavioral diff's words (R3.22): the sentence's order, its left-out
// zeros and whether policy counts the diff, each transition's words, the
// report picked by media type, and the earlier version an object on an
// earlier tree is about.
import { create } from "@bufbuild/protobuf";
import { describe, expect, it } from "vitest";
import {
  EvidenceBehaviorSchema,
  EvidenceSchema,
  EvidenceTestChangeSchema,
  TestOutcome,
} from "../gen/reef/api/v1/evidence_pb";
import { PolicyEarlierVersionSchema, PolicyRuleResultSchema } from "../gen/reef/api/v1/policy_pb";
import {
  BEHAVIORAL_DIFF_MEDIA,
  behaviorSentence,
  changeWords,
  earlierFrom,
  reportDigest,
  shownName,
  type DiffBase,
} from "./proposal-behavior";

const BASE = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

const example = create(EvidenceBehaviorSchema, {
  baseTreeId: BASE,
  tests: 414,
  baseTests: 412,
  newlyFailing: 1,
  newlyPassing: 1,
  newlySkipped: 0,
  added: 3,
  removed: 1,
  unchanged: 409,
  changesTotal: 6,
});

describe("behaviorSentence", () => {
  const parent: DiffBase = { kind: "parent", tree: BASE };

  it("leaves out the categories that are zero, most important first", () => {
    expect(behaviorSentence(example, parent)).toBe(
      "Against the change's parent: 1 newly failing, 1 removed, 1 newly passing, 3 added, 409 unchanged.",
    );
  });

  it("says the run gave no outcomes when both reports are empty", () => {
    expect(behaviorSentence(create(EvidenceBehaviorSchema, { baseTreeId: BASE }), parent)).toBe(
      "Against the change's parent: the run gave no test outcomes.",
    );
  });

  it("with one category, keeps unchanged and groups digits", () => {
    const b = create(EvidenceBehaviorSchema, {
      baseTreeId: BASE,
      tests: 1_200,
      baseTests: 1_201,
      removed: 1,
      unchanged: 1_200,
      changesTotal: 1,
    });
    expect(behaviorSentence(b, parent)).toBe(
      "Against the change's parent: 1 removed, 1,200 unchanged.",
    );
  });

  it("puts removed before newly skipped, and newly skipped before newly passing", () => {
    const b = create(EvidenceBehaviorSchema, {
      baseTreeId: BASE,
      tests: 14,
      baseTests: 16,
      removed: 2,
      newlySkipped: 3,
      newlyPassing: 1,
      unchanged: 10,
      changesTotal: 6,
    });
    expect(behaviorSentence(b, parent)).toBe(
      "Against the change's parent: 2 removed, 3 newly skipped, 1 newly passing, 10 unchanged.",
    );
  });

  it("says policy does not count a diff against another tree, or for a change with no base", () => {
    expect(behaviorSentence(example, { kind: "parent", tree: "c1".repeat(20) })).toBe(
      "Against tree 4b825dc6, not the change's parent, so policy does not count it: 1 newly failing, 1 removed, 1 newly passing, 3 added, 409 unchanged.",
    );
    expect(
      behaviorSentence(create(EvidenceBehaviorSchema, { baseTreeId: BASE }), { kind: "none" }),
    ).toBe(
      "Against tree 4b825dc6; policy counts no behavioral diff for this change: the run gave no test outcomes.",
    );
  });

  it("names the base tree plainly when the parent was not read", () => {
    expect(behaviorSentence(example, { kind: "unread" })).toMatch(
      /^Against tree 4b825dc6: 1 newly failing,/,
    );
  });

  it("names the earlier version an object is about", () => {
    expect(
      behaviorSentence(example, { kind: "earlier", from: "earlier version 1a2b3c4d" }),
    ).toMatch(/^On earlier version 1a2b3c4d, against tree 4b825dc6: 1 newly failing,/);
    expect(
      behaviorSentence(create(EvidenceBehaviorSchema, { baseTreeId: BASE }), {
        kind: "earlier",
        from: "earlier tree c1c1c1c1",
      }),
    ).toBe("On earlier tree c1c1c1c1, against tree 4b825dc6: the run gave no test outcomes.");
  });
});

describe("changeWords", () => {
  const { PASS, FAIL, SKIP, ABSENT } = TestOutcome;
  it.each([
    [PASS, FAIL, "now fails"],
    [PASS, ABSENT, "removed"],
    [PASS, SKIP, "now skipped"],
    [FAIL, PASS, "now passes"],
    [ABSENT, PASS, "added, passes"],
    [ABSENT, FAIL, "added, fails"],
    [ABSENT, SKIP, "added, skipped"],
  ])("%s to %s reads %s", (before, after, words) => {
    expect(changeWords(create(EvidenceTestChangeSchema, { test: "t", before, after }))).toBe(words);
  });
});

describe("shownName", () => {
  it("shows direction controls and line separators as escapes, and leaves other text alone", () => {
    expect(shownName("evil\u2069\u202Etset")).toBe("evil\\u{2069}\\u{202E}tset");
    expect(shownName("a\u061Cb\u200Fc\u2066d")).toBe("a\\u{61C}b\\u{200F}c\\u{2066}d");
    expect(shownName("a now passes\u2028b\u2029c")).toBe("a now passes\\u{2028}b\\u{2029}c");
    expect(shownName("اختبار::<b>x</b>")).toBe("اختبار::<b>x</b>");
  });

  it("shows invisible characters as escapes, so a look-alike name differs from the removed one", () => {
    const hidden = [
      0x200b, 0x200d, 0x2060, 0xfeff, 0xad, 0x34f, 0xe0061, 0x115f, 0x1160, 0x3164, 0xffa0, 0x3000,
      0xa0, 0xfff9, 0x206a, 0x180e, 0xfe0f, 0x0a, 0xe000, 0xf0000, 0x378, 0xfdd0, 0xffff, 0x2800,
      0xfffc,
    ];
    for (const point of hidden) {
      const hex = point.toString(16).toUpperCase();
      expect(shownName(`unicode${String.fromCodePoint(point)}`), hex).toBe(`unicode\\u{${hex}}`);
    }
    expect(shownName("parser tests unicode")).toBe("parser tests unicode");
  });

  it("shows a leading, trailing or repeated space as an escape, since a page collapses it", () => {
    expect(shownName("a  b")).toBe("a \\u{20}b");
    expect(shownName("a   b")).toBe("a \\u{20}\\u{20}b");
    expect(shownName(" parser::tests::unicode")).toBe("\\u{20}parser::tests::unicode");
    expect(shownName("parser::tests::unicode ")).toBe("parser::tests::unicode\\u{20}");
    expect(shownName("a b")).toBe("a b");
    expect(shownName("a  b")).not.toBe(shownName("a b"));
  });

  it("shows a backslash as an escape, so a spelled-out escape differs from the character", () => {
    expect(shownName("a\\u{A0}b")).toBe("a\\u{5C}u{A0}b");
    expect(shownName("a\\u{A0}b")).not.toBe(shownName("a\u00A0b"));
  });

  it("shows nonspacing marks after the second in a run as escapes, and musical stems always", () => {
    expect(shownName("helper\u030D\u0352\u0346\u030D")).toBe("helper\u030D\u0352\\u{346}\\u{30D}");
    for (const name of ["e\u0323\u0302::kiểm_tra", "กิ่ง", "नमस्ते", "العَرَبِيَّة", "ကြို"]) {
      expect(shownName(name)).toBe(name);
    }
    expect(shownName("ကြို့")).toBe("ကြို\\u{1037}");
    expect(shownName("helper\u030D\u1CF7\u030D\u1CF7\u030D\u1CF7")).toBe(
      "helper\u030D\u1CF7\u030D\u1CF7\\u{30D}\u1CF7",
    );
    expect(shownName("x\u{1D165}\u{1D165}")).toBe("x\\u{1D165}\\u{1D165}");
  });

  it("shows the code points of a grapheme past the tenth as escapes, keeping real clusters", () => {
    expect(shownName(`a${"\u0903".repeat(12)}`)).toBe(
      `a${"\u0903".repeat(9)}\\u{903}\\u{903}\\u{903}`,
    );
    expect(shownName("\u1100".repeat(12))).toBe(`${"\u1100".repeat(10)}\\u{1100}\\u{1100}`);
    expect(shownName(`a${"\u{1F3FB}".repeat(11)}`)).toBe(
      `a${"\u{1F3FB}".repeat(9)}\\u{1F3FB}\\u{1F3FB}`,
    );
    for (const name of ["न्त्र्य", "ကျော်", "\u1112\u1161\u11AB\u1100\u1173\u11AF", "👍🏽"]) {
      expect(shownName(name)).toBe(name);
    }
  });
});

describe("reportDigest", () => {
  it("finds the report by media type, not by name", () => {
    const evidence = create(EvidenceSchema, {
      artifacts: [
        { name: "behavioral-diff.json", sha256: "a".repeat(64), mediaType: "application/json" },
        { name: "diff", sha256: "b".repeat(64), mediaType: BEHAVIORAL_DIFF_MEDIA },
      ],
    });
    expect(reportDigest(evidence)).toBe("b".repeat(64));
    expect(reportDigest(create(EvidenceSchema, {}))).toBeUndefined();
  });
});

describe("earlierFrom", () => {
  const evidence = create(EvidenceSchema, { evidenceId: "e1", treeId: "c1".repeat(20) });
  const version = (commit: string) =>
    create(PolicyEarlierVersionSchema, { commitId: commit.repeat(5), treeId: "c1".repeat(20) });

  it("names the version a rule carried the object from", () => {
    const rule = create(PolicyRuleResultSchema, {
      transferred: [{ evidenceId: "e1", commitId: "9f8e7d6c".repeat(5) }],
    });
    expect(earlierFrom(evidence, [rule], [version("1a2b3c4d"), version("5e5e5e5e")])).toBe(
      "earlier version 9f8e7d6c",
    );
  });

  it("names the one version at its tree, and else the tree", () => {
    expect(earlierFrom(evidence, [], [version("1a2b3c4d")])).toBe("earlier version 1a2b3c4d");
    expect(earlierFrom(evidence, [], [version("1a2b3c4d"), version("5e5e5e5e")])).toBe(
      "earlier tree c1c1c1c1",
    );
    expect(earlierFrom(evidence, [], [])).toBe("earlier tree c1c1c1c1");
  });
});
