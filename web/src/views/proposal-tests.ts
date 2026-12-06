// The proposal view's Tests section, as data (R3.23): one sentence over the
// report's totals, the call-out naming the assertions a change removes and
// the skips it adds, and the words every file, scan and policy state gets.
// Nothing here reads the daemon, and every name is escaped by `shownName`
// where the page renders it.
import { FileChangeKind } from "../gen/reef/api/v1/files_pb";
import {
  TestLineKind,
  TestPathSource,
  TestPolicyState,
  TestScan,
  type TestChanges,
  type TestFileChange,
  type TestPolicy,
} from "../gen/reef/api/v1/diff_pb";
import { plural } from "../ui/words";
import { shownName } from "./proposal-behavior";

/** Whether a file has something to call out. */
export function callsOut(file: TestFileChange): boolean {
  return file.removedAssertions.length > 0 || file.skips.length > 0;
}

/** One sentence over the report's totals; never an all-clear. */
export function summaryWords(tests: TestChanges): string {
  if (tests.diffTooLarge) {
    return "More than 1,000 files changed, so the tests were not looked at.";
  }
  if (tests.filesTotal === 0) {
    return "No test file or inline test changed, by Reef's test paths.";
  }
  const kinds: string[] = [];
  if (tests.added > 0) kinds.push(`${String(tests.added)} added`);
  if (tests.modified > 0) kinds.push(`${String(tests.modified)} changed`);
  if (tests.deleted > 0) kinds.push(`${String(tests.deleted)} deleted`);
  if (tests.renamed > 0) kinds.push(`${String(tests.renamed)} renamed`);
  if (tests.inline > 0) kinds.push(`inline tests in ${plural(tests.inline, "file")}`);
  const removed =
    tests.assertionsRemoved === 0
      ? "no assertion removed"
      : `${plural(tests.assertionsRemoved, "assertion")} removed`;
  const counts = [removed];
  if (tests.assertionsAdded > 0) counts.push(`${String(tests.assertionsAdded)} added`);
  if (tests.skipsAdded > 0) counts.push(`${plural(tests.skipsAdded, "skip")} added`);
  let words = `${plural(tests.filesTotal, "test file")} changed (${kinds.join(", ")}): ${counts.join(", ")}, by pattern.`;
  const unread = tests.notScanned + tests.inlineUnread;
  if (unread > 0) {
    words += ` ${plural(unread, "file")} ${unread === 1 ? "was" : "were"} not read; see below.`;
  }
  if (tests.inlineUnread > 0) {
    words += ` ${plural(tests.inlineUnread, "Rust file")} ${
      tests.inlineUnread === 1 ? "was" : "were"
    } not read for inline tests.`;
  }
  return words;
}

/** The call-out's first line: what was removed and what was newly skipped. */
export function calloutWords(tests: TestChanges): string {
  const parts: string[] = [];
  if (tests.assertionsRemoved > 0) {
    parts.push(
      `${plural(tests.assertionsRemoved, "assertion")} removed and not added back elsewhere in the change, by pattern`,
    );
  }
  if (tests.skipsAdded > 0) {
    parts.push(`${plural(tests.skipsAdded, "test")} newly skipped`);
  }
  return `${parts.join("; ")}.`;
}

/** What a listed line is. */
export function lineWords(kind: TestLineKind): string {
  switch (kind) {
    case TestLineKind.ASSERTION:
      return "removed";
    case TestLineKind.ONLY:
      return "focus added: the tests around it stop running";
    default:
      return "skip added";
  }
}

/** How a file differs, in words; a rename's or copy's old path follows it. */
export function kindWords(file: TestFileChange): string {
  if (file.source === TestPathSource.INLINE) return "inline tests";
  switch (file.kind) {
    case FileChangeKind.ADDED:
      return "added";
    case FileChangeKind.DELETED:
      return "deleted";
    case FileChangeKind.RENAMED:
      return "renamed from";
    case FileChangeKind.COPIED:
      return "copied from";
    default:
      return "changed";
  }
}

/** Whether the file's old path names where it came from. */
export function hasOldPath(file: TestFileChange): boolean {
  return file.kind === FileChangeKind.RENAMED || file.kind === FileChangeKind.COPIED;
}

/** The path a listed line is in: a removed assertion's is the old side's. */
export function linePath(file: TestFileChange, removed: boolean): string {
  return removed && hasOldPath(file) ? file.oldPath : file.path;
}

/** Why a file is a test path. */
export function sourceWords(file: TestFileChange): string {
  switch (file.source) {
    case TestPathSource.CONVENTION:
      return `by convention ${shownName(file.pattern)}`;
    case TestPathSource.POLICY:
      return `named by the policy's ${shownName(file.pattern)}`;
    case TestPathSource.INLINE:
      return "tests inside a code file";
    default:
      return "";
  }
}

/** Why a file's lines were not read. */
export function scanWords(scan: TestScan): string | undefined {
  switch (scan) {
    case TestScan.TOO_LARGE:
      return "not read: a side is over 1 MiB";
    case TestScan.BINARY:
      return "not read: binary";
    case TestScan.NOT_A_FILE:
      return "not read: not a file on one side";
    case TestScan.CUT:
      return "not read: the read limit was reached";
    case TestScan.NO_RULES:
      return "no assertion patterns for this language";
    default:
      return undefined;
  }
}

/** The policy that named test paths, and whether it loaded. */
export function policyWords(policy: TestPolicy | undefined, destination: string): string {
  const at = shownName(destination || "the destination");
  if (!policy) return "Test paths: Reef's conventions.";
  switch (policy.state) {
    case TestPolicyState.LOADED:
      return `Test paths: Reef's conventions and the policy's ${policy.entries.map(shownName).join(", ")} at ${at}.`;
    case TestPolicyState.NO_POLICY:
      return `Test paths: Reef's conventions; ${at} has no reef-policy.toml.`;
    case TestPolicyState.NO_ENTRIES:
      return `Test paths: Reef's conventions; ${at}'s policy names no test paths.`;
    case TestPolicyState.INVALID:
      return `Test paths: Reef's conventions; ${at}'s policy does not load.`;
    default:
      return "Test paths: Reef's conventions.";
  }
}
