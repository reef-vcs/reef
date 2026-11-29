// The landing page (R3.34) over an in-memory daemon and the stores the test
// feeds: an open batch with its trial and live job, a bisect, the queue in the
// daemon's order, the last day's batches, the empty page, text that an agent
// wrote rendered as text, and a phone's folded Recent.
import { create } from "@bufbuild/protobuf";
import { timestampFromMs } from "@bufbuild/protobuf/wkt";
import { afterEach, describe, expect, it } from "vitest";
import { AutomaticState, WaitingReason } from "../gen/reef/api/v1/changes_pb";
import { JobState } from "../gen/reef/api/v1/executor_pb";
import {
  BatchMemberResult,
  BatchOutcome,
  BatchState,
  TrialResult,
} from "../gen/reef/api/v1/landing_pb";
import {
  JobPresenceSchema,
  PresenceKind,
  PresenceSchema,
  type Presence,
} from "../gen/reef/api/v1/presence_pb";
import { OperationStore } from "../live/operations";
import { PresenceStore } from "../live/presence";
import type { Live } from "../live/share";
import { immediateFrames, operationsFrame, presenceFrame, settle } from "../test/fakes";
import { narrow } from "../test/narrow";
import {
  FakePipelineDaemon,
  REPO,
  T,
  batch,
  change,
  landing,
  member,
  trial,
} from "../test/pipeline-daemon";
import { act, cleanup, fireEvent, render, screen, within } from "../test/testing-library";
import { Pipeline } from "./Pipeline";

afterEach(() => {
  cleanup();
});

const C = "c".padEnd(32, "0");
const A = "a".padEnd(32, "0");
const B = "b".padEnd(32, "0");

async function flush() {
  await act(async () => {
    await settle(40);
  });
}

function setup({
  daemon = new FakePipelineDaemon(),
  at,
  entries = [],
}: {
  daemon?: FakePipelineDaemon;
  at?: string;
  entries?: Presence[];
} = {}) {
  const operations = new OperationStore(immediateFrames);
  operations.applyFrame(operationsFrame({ live: true, cursor: "c0" }));
  const presence = new PresenceStore(immediateFrames);
  presence.beginResync();
  presence.applyFrame(presenceFrame(entries, true));
  const live = { operations, presence } as unknown as Live;
  render(
    <Pipeline
      repo={REPO}
      at={at ?? ""}
      connection={daemon.connection()}
      live={live}
      frame={immediateFrames}
      onSessionInvalid={() => undefined}
    />,
  );
  return { daemon, presence, live };
}

function jobEntry(state: JobState, extra: { executor?: string } = {}): Presence {
  return create(PresenceSchema, {
    id: "job1",
    kind: PresenceKind.JOB,
    repoId: REPO,
    job: create(JobPresenceSchema, { jobId: "job_1", state, kinds: ["test"], ...extra }),
  });
}

const region = (name: string) => screen.getByRole("region", { name: new RegExp(`^${name}`) });
const rows = (name: string) => within(region(name)).queryAllByRole("listitem");

describe("Pipeline", () => {
  it("an open batch, its trial and its job", async () => {
    const daemon = new FakePipelineDaemon();
    daemon.queued = [
      landing("lnd_c", C, { batchId: "bat_1" }),
      landing("lnd_a", A, { batchId: "bat_1" }),
      landing("lnd_b", B, { batchId: "bat_1" }),
    ];
    daemon.batches = [
      batch("bat_1", {
        state: BatchState.TESTING,
        members: [member(1, "lnd_c", C), member(2, "lnd_a", A), member(3, "lnd_b", B)],
        trials: [trial(3, { jobIds: ["job_1"] })],
      }),
    ];
    daemon.changes = [change(C, "c change"), change(A, "a change"), change(B, "b change")];
    const t = setup({ daemon, entries: [jobEntry(JobState.QUEUED)] });
    await flush();
    const flight = region("In flight");
    expect(within(flight).getAllByText("testing").length).toBeGreaterThan(0);
    expect(within(flight).getByText(/Testing prefix 3 of 3/)).toBeTruthy();
    expect(within(flight).getByText("test: waiting for an executor")).toBeTruthy();
    const links = within(flight).getAllByRole("link");
    expect(links.map((link) => link.getAttribute("href"))).toEqual([
      `/repos/${REPO}/proposals/${C}`,
      `/repos/${REPO}/proposals/${A}`,
      `/repos/${REPO}/proposals/${B}`,
    ]);
    const calls = t.daemon.batchCalls.length;
    t.presence.applyFrame(presenceFrame([jobEntry(JobState.RUNNING, { executor: "mini" })], true));
    await flush();
    expect(within(flight).getByText("test: running on mini")).toBeTruthy();
    expect(t.daemon.batchCalls).toHaveLength(calls);
  });

  it("says no executor has claimed its checks after a minute", async () => {
    const daemon = new FakePipelineDaemon();
    daemon.queued = [landing("lnd_c", C, { batchId: "bat_1" })];
    daemon.batches = [
      batch("bat_1", {
        members: [member(1, "lnd_c", C)],
        trials: [trial(1, { jobIds: ["job_1"], createdAt: timestampFromMs(T - 120_000) })],
      }),
    ];
    setup({ daemon, entries: [jobEntry(JobState.QUEUED)] });
    await flush();
    const flight = region("In flight");
    expect(within(flight).getByText(/No executor has claimed its checks yet/)).toBeTruthy();
    expect(within(flight).getByText("reef executor run")).toBeTruthy();
  });

  it("bisecting", async () => {
    const daemon = new FakePipelineDaemon();
    daemon.queued = [
      landing("lnd_c", C, { batchId: "bat_1" }),
      landing("lnd_a", A, { batchId: "bat_1" }),
      landing("lnd_b", B, { batchId: "bat_1" }),
    ];
    daemon.changes = [change(C, "c change"), change(A, "a change"), change(B, "b change")];
    daemon.batches = [
      batch("bat_1", {
        state: BatchState.BISECTING,
        members: [member(1, "lnd_c", C), member(2, "lnd_a", A), member(3, "lnd_b", B)],
        trials: [
          trial(3, { result: TrialResult.FAILED, needs: [{ kind: "test" }] }),
          trial(2, { result: TrialResult.UNSPECIFIED }),
        ],
      }),
    ];
    setup({ daemon });
    await flush();
    const flight = region("In flight");
    expect(within(flight).getByText("bisecting")).toBeTruthy();
    expect(within(flight).getByText("Tested: prefix 3 of 3 failed (test)")).toBeTruthy();
    expect(within(flight).getByText(/Testing prefix 2 of 3/)).toBeTruthy();
    const list = rows("In flight");
    expect(list.map((row) => row.textContent)).toEqual([
      expect.stringContaining("testing"),
      expect.stringContaining("testing"),
      expect.stringContaining("batched"),
    ]);
  });

  it("the queue in the daemon's order", async () => {
    const daemon = new FakePipelineDaemon();
    daemon.queued = Array.from({ length: 60 }, (_, i) =>
      landing(`lnd_${String(i)}`, String(i).padStart(2, "0").padEnd(32, "0"), {
        createdAt: timestampFromMs(T + (60 - i) * 1_000),
        priority: i === 0 ? 100 : 0,
        effectivePriority: i === 0 ? 100 : 0,
        waiting: i === 0 ? [WaitingReason.REQUEST] : [],
        stack: i > 0 && i <= 3 ? "lnd_1" : "",
      }),
    );
    daemon.changes = daemon.queued.flatMap((entry, i) =>
      entry.changes[0] ? [change(entry.changes[0].changeId, `q${String(i)}`)] : [],
    );
    setup({ daemon });
    await flush();
    const queued = region("Queued");
    const list = rows("Queued");
    expect(list).toHaveLength(50);
    expect(list[0]?.textContent).toContain("q0");
    expect(list[0]?.textContent).toContain("priority 100, a person waits: request");
    expect(within(queued).getByText("And 10 more queued.")).toBeTruthy();
    expect(within(queued).getAllByText(/stack of 3/)).toHaveLength(3);
  });

  it("recent batches", async () => {
    const daemon = new FakePipelineDaemon();
    daemon.batches = [
      batch("bat_split", {
        state: BatchState.FINISHED,
        outcome: BatchOutcome.SPLIT,
        landedCount: 1,
        message: "the checks split the batch",
        operationId: "op_abcdef123456",
        finishedAt: timestampFromMs(T),
        members: [
          member(1, "lnd_c", C, { result: BatchMemberResult.LANDED }),
          member(2, "lnd_a", A, { result: BatchMemberResult.CULPRIT }),
          member(3, "lnd_b", B, { result: BatchMemberResult.REQUEUED }),
        ],
      }),
      batch("bat_landed", {
        state: BatchState.FINISHED,
        outcome: BatchOutcome.LANDED,
        landedCount: 1,
        createdAt: timestampFromMs(T - 60_000),
        members: [member(1, "lnd_c", C, { result: BatchMemberResult.LANDED })],
      }),
    ];
    const t = setup({ daemon });
    await flush();
    const recent = region("Recent");
    expect(within(recent).getByText("split")).toBeTruthy();
    expect(within(recent).getByText(/1 of 3 landed/)).toBeTruthy();
    expect(within(recent).getByText("the checks split the batch")).toBeTruthy();
    expect(within(recent).getAllByText("landed").length).toBeGreaterThan(0);
    expect(within(recent).getAllByText("failed checks")).toHaveLength(1);
    expect(within(recent).getByText("requeued")).toBeTruthy();
    const operation = within(recent).getByRole("link", { name: "Operation op_abcdef123" });
    expect(operation.getAttribute("href")).toBe(`/repos/${REPO}/activity?op=op_abcdef123456`);

    t.daemon.batches[0]!.operationCollected = true;
    t.daemon.batches = [...t.daemon.batches];
    // A new page, so the read happens again and sees the collected operation.
    cleanup();
    setup({ daemon });
    await flush();
    expect(within(region("Recent")).queryByRole("link", { name: /^Operation/ })).toBeNull();
  });

  it("empty and live-only", async () => {
    setup({ at: "op1" });
    await flush();
    expect(screen.getByText("No batch is landing.")).toBeTruthy();
    expect(screen.getByText("Nothing is queued.")).toBeTruthy();
    expect(screen.getByText("No batch finished in the last day.")).toBeTruthy();
    expect(
      screen.getByText("The landing pipeline is read live, not at an operation."),
    ).toBeTruthy();
    cleanup();

    const automatic = create(PresenceSchema, {
      id: "auto1",
      kind: PresenceKind.AUTOMATIC,
      repoId: REPO,
      automatic: { state: AutomaticState.WAITING },
    });
    setup({ entries: [automatic, create(PresenceSchema, { ...automatic, id: "auto2" })] });
    await flush();
    expect(
      screen.getByText(/2 proposals wait for their own checks before they can queue\./),
    ).toBeTruthy();
    expect(screen.getByRole("link", { name: "Inbox" }).getAttribute("href")).toBe(
      `/repos/${REPO}/inbox`,
    );
  });

  it("agent text is text", async () => {
    const daemon = new FakePipelineDaemon();
    daemon.changes = [change(C, "<img src=x onerror=alert(1)> a change")];
    daemon.queued = [landing("lnd_c", C)];
    daemon.batches = [
      batch("bat_done", {
        state: BatchState.FINISHED,
        outcome: BatchOutcome.SPLIT,
        message: "<script>alert(2)</script>",
        members: [member(1, "lnd_c", C, { result: BatchMemberResult.CULPRIT })],
      }),
    ];
    setup({ daemon });
    await flush();
    expect(screen.getAllByText("<img src=x onerror=alert(1)> a change").length).toBeGreaterThan(0);
    expect(screen.getByText("<script>alert(2)</script>")).toBeTruthy();
    expect(document.querySelector("img")).toBeNull();
    expect(document.querySelector("script")).toBeNull();
  });

  it("on a phone, Recent is folded", async () => {
    narrow();
    const daemon = new FakePipelineDaemon();
    daemon.batches = [
      batch("bat_done", {
        state: BatchState.FINISHED,
        outcome: BatchOutcome.LANDED,
        members: [member(1, "lnd_c", C, { result: BatchMemberResult.LANDED })],
      }),
    ];
    setup({ daemon });
    await flush();
    const recent = region("Recent");
    const details = recent.querySelector("details");
    expect(details).not.toBeNull();
    expect(details?.open).toBe(false);
    expect(within(recent).getByRole("heading", { name: "Recent" })).toBeTruthy();
    await act(async () => {
      const summary = recent.querySelector("summary");
      if (summary) fireEvent.click(summary);
      await settle(10);
    });
    expect(recent.querySelector("details")?.open).toBe(true);
    expect(region("In flight").querySelector("details")).toBeNull();
    expect(region("Queued").querySelector("details")).toBeNull();
  });
});
