// R3.26: an undone-operation mark on the conflict page: who undid what and
// when, both operations linked, and the undoer's agent name rendered as
// text (S-370).
import { timestampFromMs } from "@bufbuild/protobuf/wkt";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ConflictKind } from "../gen/reef/api/v1/conflicts_pb";
import { TransitionActor } from "../gen/reef/api/v1/lifecycle_pb";
import { OperationStore } from "../live/operations";
import { PresenceStore } from "../live/presence";
import type { Live } from "../live/share";
import { immediateFrames, operationsFrame, presenceFrame, settle } from "../test/fakes";
import { FakeConflictDaemon, REPO, T, assignment, conflict } from "../test/conflict-daemon";
import { act, cleanup, render, screen } from "../test/testing-library";
import { reverseHex } from "../ui/ids";
import { ConflictPage } from "./Conflict";

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

const CHANGE = "c1".padEnd(32, "0");
const BELOW = "c2".padEnd(32, "0");
const UNDONE = "op_undone0000000001";
const UNDO = "op_undo000000000001";
const REV = reverseHex(CHANGE);
const AGENT = "<b>agent-a</b>";

async function flush() {
  await act(async () => {
    await settle(400);
  });
}

/** A page reading a mark: `undone` is the conflict's message. */
function setup(agent = "agent-a") {
  const daemon = new FakeConflictDaemon();
  daemon.assignment = assignment("asg_1", { kind: ConflictKind.UNDONE_OPERATION });
  daemon.conflicts.set(
    REV,
    conflict(CHANGE, {
      kind: ConflictKind.UNDONE_OPERATION,
      undone: {
        undoId: "und_0123456789abcdef",
        operationId: UNDONE,
        undoOperationId: UNDO,
        belowChangeId: BELOW,
        fromCommitId: "f".repeat(40),
        toCommitId: "e".repeat(40),
        conflicted: false,
        actor: TransitionActor.AGENT,
        agent,
        web: false,
        undoneAt: timestampFromMs(T),
      },
    }),
  );
  const operations = new OperationStore(immediateFrames);
  operations.applyFrame(operationsFrame({ live: true, cursor: "c0" }));
  const presence = new PresenceStore(immediateFrames);
  presence.beginResync();
  presence.applyFrame(presenceFrame([], true));
  const live = { operations, presence } as unknown as Live;
  render(
    <ConflictPage
      repo={REPO}
      change={CHANGE}
      at=""
      connection={daemon.connection()}
      live={live}
      frame={immediateFrames}
      onSessionInvalid={() => undefined}
    />,
  );
  return daemon;
}

describe("undone operation", () => {
  it("names who undid what and links both operations", async () => {
    setup();
    await flush();
    const card = screen.getByRole("region", { name: "Undone" });
    expect(card.textContent).toContain("which was undone by agent-a");
    expect(card.textContent).toContain("It was rebased onto");
    expect(card.textContent).toContain("Its owner clears this by proposing it again.");
    const links = Array.from(card.querySelectorAll("a")).map((link) => link.getAttribute("href"));
    expect(links).toContain(`/repos/${REPO}/activity?op=${UNDONE}`);
    expect(links).toContain(`/repos/${REPO}/activity?op=${UNDO}`);
    expect(screen.queryByRole("region", { name: "Sides" })).toBeNull();
    expect(screen.queryByRole("region", { name: "Files" })).toBeNull();
  });

  it("renders an agent name holding markup as text", async () => {
    setup(AGENT);
    await flush();
    const card = screen.getByRole("region", { name: "Undone" });
    expect(card.textContent).toContain(AGENT);
    expect(document.querySelector("b")).toBeNull();
  });
});
