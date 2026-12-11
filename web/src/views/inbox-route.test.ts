// R3.35 test 28: where an inbox item opens. A conflict item opens the
// conflict page; a proposal and a workspace keep theirs.
import { create, type MessageInitShape } from "@bufbuild/protobuf";
import { describe, expect, it } from "vitest";
import { InboxItemSchema, InboxReason } from "../gen/reef/api/v1/inbox_pb";
import { REPO } from "../test/conflict-daemon";
import { targetOf } from "./inbox-route";

const CHANGE = "c1".padEnd(32, "0");

function item(
  record: NonNullable<MessageInitShape<typeof InboxItemSchema>["record"]>,
): MessageInitShape<typeof InboxItemSchema> {
  return {
    key: "item",
    repoId: REPO,
    reason: InboxReason.CONFLICT_BLOCKED,
    headline: "A conflict waits for you",
    changeId: CHANGE,
    record,
  };
}

describe("targetOf", () => {
  it("opens a pair at the map, at its first shared file", () => {
    expect(
      targetOf(
        create(InboxItemSchema, {
          ...item({
            case: "overlap",
            value: { paths: ["src/lib.rs"], pathCount: 1 },
          }),
          reason: InboxReason.OVERLAP,
        }),
      ),
    ).toBe(`/repos/${REPO}/map?sel=src%2Flib.rs`);
    expect(
      targetOf(
        create(InboxItemSchema, {
          ...item({ case: "overlap", value: { paths: [], pathCount: 0 } }),
          reason: InboxReason.OVERLAP,
        }),
      ),
    ).toBe(`/repos/${REPO}/map`);
  });

  it("opens a conflict at its page, and the others where they were", () => {
    expect(
      targetOf(
        create(
          InboxItemSchema,
          item({
            case: "assignment",
            value: { id: "asg_1", changeId: CHANGE },
          }),
        ),
      ),
    ).toBe(`/repos/${REPO}/conflicts/${CHANGE}`);
    expect(
      targetOf(
        create(
          InboxItemSchema,
          item({
            case: "proposal",
            value: { changeId: CHANGE },
          }),
        ),
      ),
    ).toBe(`/repos/${REPO}/proposals/${CHANGE}`);
    expect(
      targetOf(
        create(
          InboxItemSchema,
          item({
            case: "workspace",
            value: { id: "ws_1" },
          }),
        ),
      ),
    ).toBe(`/repos/${REPO}/workspaces?workspace=ws_1`);
  });
});
