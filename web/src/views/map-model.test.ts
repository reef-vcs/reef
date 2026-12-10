// R3.36 test 14: the Map page's live read over an in-memory daemon and the
// stores the test feeds.
import { Code } from "@connectrpc/connect";
import { afterEach, describe, expect, it, vi } from "vitest";
import { OperationKind } from "../gen/reef/api/v1/operations_pb";
import { OperationStore } from "../live/operations";
import { MIN_SPACING_MS } from "../live/paced";
import { PresenceStore } from "../live/presence";
import {
  daemonError,
  immediateFrames,
  operation,
  operationsFrame,
  presenceFrame,
  sessionInvalid,
  settle,
} from "../test/fakes";
import { FakeMapDaemon, REPO, TRUNK } from "../test/map-daemon";
import { REPOSITORY_NOT_FOUND } from "./fleet-model";
import { MapModel } from "./map-model";

const T = Date.UTC(2026, 11, 1, 12, 0, 0);
/** The route's repository, a prefix of the full id. */
const ROUTE = "a3dda866";

afterEach(() => {
  vi.useRealTimers();
});

function setup({
  daemon = new FakeMapDaemon(),
  live = true,
  focus = "",
}: { daemon?: FakeMapDaemon; live?: boolean; focus?: string } = {}) {
  daemon.tree = { "src/lib/": {}, "src/web/": {}, "src/main.rs": {} };
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
  vi.setSystemTime(T);
  const operations = new OperationStore(immediateFrames);
  if (live) operations.applyFrame(operationsFrame({ live: true, cursor: "c0" }));
  const presence = new PresenceStore(immediateFrames);
  presence.beginResync();
  presence.applyFrame(presenceFrame([], true));
  const onSessionInvalid = vi.fn();
  const model = new MapModel(
    daemon.connection(),
    operations,
    presence,
    immediateFrames,
    onSessionInvalid,
    ROUTE,
    focus,
  );
  const stop = model.start();
  let cursor = 1;
  const ask = (kind: OperationKind) => {
    operations.applyFrame(
      operationsFrame({
        operations: [operation(`op-${String(cursor)}`, REPO, T, { kind })],
        live: true,
        cursor: `c${String(cursor)}`,
      }),
    );
    cursor += 1;
  };
  const live_ = () => {
    operations.applyFrame(operationsFrame({ live: true, cursor: "c9" }));
  };
  return { daemon, model, stop, ask, live: live_, onSessionInvalid };
}

async function flush(ms = 0) {
  await settle(200);
  vi.advanceTimersByTime(ms);
  await settle(200);
}

describe("MapModel", () => {
  it("reads nothing until the operation stream is live", async () => {
    const { daemon, live } = setup({ live: false });
    await flush();
    expect(daemon.mapCalls).toHaveLength(0);
    live();
    await flush();
    expect(daemon.mapCalls).toHaveLength(1);
  });

  it("reads the map at the full id, then lists the focus's directories at trunk", async () => {
    const { daemon, model } = setup({ focus: "src" });
    await flush();
    expect(daemon.mapCalls[0]).toMatchObject({ repo: REPO, path: "src" });
    expect(daemon.fileCalls[0]).toMatchObject({
      repo: REPO,
      revision: TRUNK,
      path: "src",
      skipSnapshot: true,
      pageSize: 1_000,
    });
    expect(model.getSnapshot().listing).toEqual(["lib", "web"]);
    expect(model.getSnapshot().error).toBeNull();
  });

  it("lists again only when trunk moves", async () => {
    const { daemon, ask } = setup();
    await flush();
    expect(daemon.fileCalls).toHaveLength(1);
    ask(OperationKind.SNAPSHOT);
    await flush(MIN_SPACING_MS);
    expect(daemon.mapCalls).toHaveLength(2);
    expect(daemon.fileCalls).toHaveLength(1);
    daemon.map = { ...daemon.map, trunkCommitId: "d".repeat(32) };
    ask(OperationKind.SNAPSHOT);
    await flush(MIN_SPACING_MS);
    expect(daemon.fileCalls).toHaveLength(2);
    expect(daemon.fileCalls[1]?.revision).toBe("d".repeat(32));
  });

  it("asks on a snapshot, never on a describe, a comment, an assignment, a transition or a publish", async () => {
    const { daemon, ask } = setup();
    await flush();
    expect(daemon.mapCalls).toHaveLength(1);
    for (const kind of [
      OperationKind.DESCRIBE,
      OperationKind.COMMENT,
      OperationKind.CONFLICT_ASSIGNMENT,
      OperationKind.TRANSITION,
      OperationKind.PUBLISH,
    ]) {
      ask(kind);
      await flush(MIN_SPACING_MS);
    }
    expect(daemon.mapCalls).toHaveLength(1);
    ask(OperationKind.SNAPSHOT);
    await flush(MIN_SPACING_MS);
    expect(daemon.mapCalls).toHaveLength(2);
  });

  it("makes a focus no trunk has an empty listing", async () => {
    const { model } = setup({ focus: "gen" });
    await flush();
    expect(model.getSnapshot().listing).toEqual([]);
    expect(model.getSnapshot().error).toBeNull();
  });

  it("ends the page on an invalid session", async () => {
    const { daemon, ask, onSessionInvalid } = setup();
    await flush();
    daemon.failMap = sessionInvalid();
    ask(OperationKind.SNAPSHOT);
    await flush(MIN_SPACING_MS);
    expect(onSessionInvalid).toHaveBeenCalled();
  });

  it("ends the page when the repository is not found", async () => {
    const daemon = new FakeMapDaemon();
    daemon.failRepository = daemonError(
      Code.NotFound,
      { reason: "REPOSITORY_NOT_FOUND" },
      "no such repository",
    );
    const { model } = setup({ daemon });
    await flush();
    expect(model.getSnapshot().fatal?.reason).toBe(REPOSITORY_NOT_FOUND);
    expect(model.getSnapshot().map).toBeUndefined();
  });

  it("keeps the last good map when a read fails, and shows the error", async () => {
    const { daemon, model, ask } = setup();
    await flush();
    const first = model.getSnapshot().map;
    expect(first).toBeDefined();
    daemon.failMap = daemonError(Code.Unavailable, { reason: "DAEMON_BUSY" }, "busy");
    ask(OperationKind.SNAPSHOT);
    await flush(MIN_SPACING_MS);
    expect(model.getSnapshot().map).toBe(first);
    expect(model.getSnapshot().error?.reason).toBe("DAEMON_BUSY");
  });
});
