// The Tests section's words (R3.23): the totals in one sentence, the
// call-out's line, and the words every scan, source, kind and policy state
// gets. Never an all-clear, and what was not read is always named.
import { create } from "@bufbuild/protobuf";
import { describe, expect, it } from "vitest";
import { FileChangeKind } from "../gen/reef/api/v1/files_pb";
import {
  TestChangesSchema,
  TestFileChangeSchema,
  TestLineKind,
  TestPathSource,
  TestPolicySchema,
  TestPolicyState,
  TestScan,
} from "../gen/reef/api/v1/diff_pb";
import {
  calloutWords,
  kindWords,
  linePath,
  lineWords,
  policyWords,
  scanWords,
  sourceWords,
  summaryWords,
} from "./proposal-tests";

/** The brief's example totals: one changed, one deleted, one inline. */
const example = create(TestChangesSchema, {
  filesTotal: 3,
  modified: 1,
  deleted: 1,
  inline: 1,
  assertionsRemoved: 4,
  assertionsAdded: 1,
  skipsAdded: 1,
});

describe("summaryWords", () => {
  it("counts test files by kind", () => {
    expect(summaryWords(example)).toBe(
      "3 test files changed (1 changed, 1 deleted, inline tests in 1 file): 4 assertions removed, 1 added, 1 skip added, by pattern.",
    );
  });

  it("never reads as an all-clear", () => {
    const quiet = create(TestChangesSchema, { filesTotal: 2, modified: 2 });
    expect(summaryWords(quiet)).toContain("no assertion removed, by pattern");
    const tooLarge = create(TestChangesSchema, { diffTooLarge: true });
    expect(summaryWords(tooLarge)).toBe(
      "More than 1,000 files changed, so the tests were not looked at.",
    );
  });

  it("names what was not read", () => {
    const unread = create(TestChangesSchema, {
      filesTotal: 3,
      modified: 3,
      notScanned: 2,
      inlineUnread: 1,
    });
    const words = summaryWords(unread);
    expect(words).toContain("3 files were not read; see below.");
    expect(words).toContain("1 Rust file was not read for inline tests.");
  });

  it("says a change touched no test at all", () => {
    expect(summaryWords(create(TestChangesSchema, {}))).toBe(
      "No test file or inline test changed, by Reef's test paths.",
    );
  });
});

describe("calloutWords", () => {
  it("names the removed assertions and the newly skipped tests", () => {
    expect(calloutWords(example)).toBe(
      "4 assertions removed and not added back elsewhere in the change, by pattern; 1 test newly skipped.",
    );
  });
});

describe("every state has words", () => {
  it("each scan", () => {
    for (const scan of [
      TestScan.TOO_LARGE,
      TestScan.BINARY,
      TestScan.NOT_A_FILE,
      TestScan.CUT,
      TestScan.NO_RULES,
    ]) {
      expect(scanWords(scan), String(scan)).toBeTruthy();
    }
    expect(scanWords(TestScan.SCANNED)).toBeUndefined();
    expect(scanWords(TestScan.UNSPECIFIED)).toBeUndefined();
  });

  it("each source and kind", () => {
    for (const source of [
      TestPathSource.CONVENTION,
      TestPathSource.POLICY,
      TestPathSource.INLINE,
    ]) {
      const file = create(TestFileChangeSchema, {
        path: "tests/a.rs",
        source,
        pattern: "checks",
        oldPath: "tests/old.rs",
      });
      expect(sourceWords(file), String(source)).toBeTruthy();
      expect(kindWords(file), String(source)).toBeTruthy();
    }
    for (const kind of [
      FileChangeKind.ADDED,
      FileChangeKind.MODIFIED,
      FileChangeKind.DELETED,
      FileChangeKind.RENAMED,
      FileChangeKind.COPIED,
    ]) {
      const file = create(TestFileChangeSchema, { path: "tests/a.rs", kind });
      expect(kindWords(file), String(kind)).toBeTruthy();
    }
  });

  it("each policy state", () => {
    for (const state of [
      TestPolicyState.NO_POLICY,
      TestPolicyState.NO_ENTRIES,
      TestPolicyState.LOADED,
      TestPolicyState.INVALID,
    ]) {
      const policy = create(TestPolicySchema, {
        state,
        commitId: "a".repeat(40),
        entries: ["checks"],
      });
      expect(policyWords(policy, "main"), String(state)).toContain("Test paths:");
    }
  });

  it("escapes the policy's entries and the destination", () => {
    const policy = create(TestPolicySchema, {
      state: TestPolicyState.LOADED,
      commitId: "a".repeat(40),
      entries: ["ch\u202Ecks"],
    });
    const words = policyWords(policy, "ma\u202Ein");
    expect(words).toContain("ch\\u{202E}cks");
    expect(words).toContain("ma\\u{202E}in");
  });

  it("labels a removed assertion with the old path of a rename", () => {
    const file = create(TestFileChangeSchema, {
      path: "src/old.rs",
      kind: FileChangeKind.RENAMED,
      oldPath: "tests/old.rs",
    });
    expect(linePath(file, true)).toBe("tests/old.rs");
    expect(linePath(file, false)).toBe("src/old.rs");
    const copy = create(TestFileChangeSchema, {
      path: "src/new.rs",
      kind: FileChangeKind.COPIED,
      oldPath: "tests/new.rs",
    });
    expect(linePath(copy, true)).toBe("tests/new.rs");
  });

  it("each line kind", () => {
    expect(lineWords(TestLineKind.ASSERTION)).toBe("removed");
    expect(lineWords(TestLineKind.SKIP)).toBe("skip added");
    expect(lineWords(TestLineKind.ONLY)).toContain("focus added");
  });
});
