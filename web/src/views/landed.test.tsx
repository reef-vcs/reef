// R3.47 tests 22 to 29: the landed history page over an in-memory daemon:
// its rows newest first with what Reef recorded, groups and the outside run,
// a selection's card, the switch, destinations, its states, agent text as
// text, and a point in the past.
import { Code } from "@connectrpc/connect";
import { afterEach, describe, expect, it } from "vitest";
import { create } from "@bufbuild/protobuf";
import { ConflictSideProvenanceSchema } from "../gen/reef/api/v1/conflicts_pb";
import { ExplainedInstructionSchema } from "../gen/reef/api/v1/history_pb";
import { OperationKind } from "../gen/reef/api/v1/operations_pb";
import { OperationStore } from "../live/operations";
import { PresenceStore } from "../live/presence";
import type { Live } from "../live/share";
import {
  daemonError,
  immediateFrames,
  operation,
  operationsFrame,
  presenceFrame,
  settle,
} from "../test/fakes";
import { FakeLandedDaemon, REPO, T, change, explanation, landing } from "../test/landed-daemon";
import { act, cleanup, fireEvent, render, screen, within } from "../test/testing-library";
import { useSearch } from "../ui/router";
import { CAP } from "./landed-logic";
import { Landed } from "./Landed";
import { landedParams } from "./landed-route";

afterEach(cleanup);

async function flush() {
  await act(async () => {
    await settle(200);
  });
}

function setup(query: string, daemon: FakeLandedDaemon) {
  window.history.replaceState(null, "", `/repos/${REPO}/landed${query ? `?${query}` : ""}`);
  const operations = new OperationStore(immediateFrames);
  operations.applyFrame(operationsFrame({ live: true, cursor: "c0" }));
  const presence = new PresenceStore(immediateFrames);
  presence.beginResync();
  presence.applyFrame(presenceFrame([], true));
  const live = { operations, presence } as unknown as Live;
  function Harness() {
    const params = landedParams(REPO, useSearch());
    return (
      <Landed
        key={`${params.at}\n${params.dest}`}
        params={params}
        connection={daemon.connection()}
        live={live}
        frame={immediateFrames}
        onSessionInvalid={() => undefined}
      />
    );
  }
  render(<Harness />);
  return { daemon };
}

/** Two landings on main, newest first, and the fixture's commit from outside. */
function twoLandings(): FakeLandedDaemon {
  const daemon = new FakeLandedDaemon();
  const newest = change(3, { description: "Explain the cache\n\nwhy", bookmarks: ["main"] });
  const older = change(2, { description: "Parse the config" });
  const fixture = change(1, { description: "fixture" });
  daemon.history = [newest, older, fixture];
  daemon.explained.set(
    newest.changeId,
    explanation(newest, landing("op3", { web: { session: "0123456789abcdef" } })),
  );
  daemon.explained.set(older.changeId, explanation(older, landing("op2", { agent: "agent@e2e" })));
  daemon.landings = [landing("op3"), landing("op2")];
  return daemon;
}

const rowTexts = () =>
  [...document.querySelectorAll(".landed-list > li")].map((li) => li.textContent);

describe("Landed", () => {
  it("rows, newest first, with what Reef recorded", async () => {
    setup("", twoLandings());
    await flush();
    expect(
      screen.getByText("On main · 2 landings by Reef · 1 commit from outside Reef · newest first"),
    ).toBeTruthy();
    const rows = rowTexts();
    expect(rows).toHaveLength(3);
    expect(rows[0]).toMatch(/^landedExplain the cache/);
    expect(rows[0]).toContain("agent@e2e · m-1 · 2 evidence objects pinned");
    expect(rows[0]).toContain("asked by a person in the web UI");
    expect(rows[1]).toMatch(/Parse the config/);
    expect(rows[1]).toContain("asked by agent@e2e");
    expect(rows[2]).toContain("1 commit landed outside Reef");
    const time = within(document.querySelector(".landed-list > li")!).getAllByRole("link")[1]!;
    expect(time.getAttribute("href")).toBe(`/repos/${REPO}/activity?op=op3`);
  });

  it("landed together and the outside run", async () => {
    const daemon = new FakeLandedDaemon();
    const a = change(100, { description: "First of two", bookmarks: ["main"] });
    const b = change(99, { description: "Second of two" });
    const outside = Array.from({ length: 25 }, (_, i) =>
      change(98 - i, { description: `Outside ${String(i)}` }),
    );
    daemon.history = [a, b, ...outside];
    daemon.explained.set(a.changeId, explanation(a, landing("opX", { id: "lnd_a" })));
    daemon.explained.set(b.changeId, explanation(b, landing("opX", { id: "lnd_b" })));
    setup("", daemon);
    await flush();
    const rows = rowTexts();
    expect(rows[0]).toMatch(/^2 changes landed together/);
    expect(rows[1]).toContain("First of two");
    expect(rows[2]).toContain("Second of two");
    expect(rows[3]).toContain("25 commits landed outside Reef");
    const run = document.querySelector(".landed-outside")!;
    expect(run.querySelectorAll("ul.activity > li")).toHaveLength(21);
    expect(within(run as HTMLElement).getByText("and 5 more")).toBeTruthy();
  });

  it("a selection opens the change's card", async () => {
    const daemon = twoLandings();
    setup("", daemon);
    await flush();
    fireEvent.click(screen.getByRole("link", { name: "Parse the config" }));
    await flush();
    const hex = daemon.history[1]!.changeId;
    expect(window.location.search).toBe(`?change=${hex}`);
    const pane = screen.getByRole("complementary", { name: "Selection" });
    expect(within(pane).getByText("R3.47")).toBeTruthy();
    expect(within(pane).getByRole("link", { name: "Open in the smartlog" })).toBeTruthy();
    expect(
      within(pane)
        .getByRole("link", { name: "Show the repository at this landing" })
        .getAttribute("href"),
    ).toBe(`/repos/${REPO}/activity?op=op2&at=op2`);
    expect(within(pane).getByRole("region", { name: "Revert" })).toBeTruthy();
  });

  it("the switch", async () => {
    setup("", twoLandings());
    await flush();
    const views = screen.getByRole("navigation", { name: "History views" });
    const [operations, landed] = within(views).getAllByRole("link");
    expect(operations?.textContent).toBe("Operations");
    expect(landed?.getAttribute("aria-current")).toBe("page");
    expect(operations?.getAttribute("aria-current")).toBeNull();
    cleanup();
    const daemon = twoLandings();
    const point = "a".repeat(128);
    daemon.operations.set(point, operation(point, REPO, T, { kind: OperationKind.LAND }));
    setup(`at=${point}`, daemon);
    await flush();
    expect(
      within(screen.getByRole("navigation", { name: "History views" }))
        .getByRole("link", { name: "Operations" })
        .getAttribute("href"),
    ).toBe(`/repos/${REPO}/activity?at=${point}`);
  });

  it("destinations", async () => {
    const daemon = twoLandings();
    daemon.landings = [landing("op3"), landing("op9", { destination: "release" })];
    setup("", daemon);
    await flush();
    const select = screen.getByLabelText<HTMLSelectElement>("Destination");
    expect([...select.options].map((o) => [o.value, o.textContent])).toEqual([
      ["", "main"],
      ["release", "release"],
    ]);
    fireEvent.change(select, { target: { value: "release" } });
    await flush();
    expect(window.location.search).toBe("?dest=release");
    cleanup();
    setup("", twoLandings());
    await flush();
    expect(screen.queryByLabelText("Destination")).toBeNull();
  });

  it("states", async () => {
    const empty = new FakeLandedDaemon();
    setup("", empty);
    expect(screen.getByText("Reading the landed history.")).toBeTruthy();
    await flush();
    expect(screen.getByText("Nothing is on trunk yet.")).toBeTruthy();
    cleanup();

    const outsideOnly = new FakeLandedDaemon();
    outsideOnly.history = [change(1, { bookmarks: ["main"] })];
    setup("", outsideOnly);
    await flush();
    expect(screen.getByText(/^Nothing has landed through Reef on main yet\./)).toBeTruthy();
    cleanup();

    const failing = new FakeLandedDaemon();
    failing.failList = daemonError(
      Code.NotFound,
      { reason: "REPOSITORY_NOT_FOUND" },
      "no repository is a3dd",
    );
    setup("", failing);
    await flush();
    expect(screen.getByRole("alert").textContent).toContain("no repository is a3dd");
    expect(document.querySelector(".landed-list")).toBeNull();
    cleanup();

    const long = new FakeLandedDaemon();
    long.history = Array.from({ length: CAP + 50 }, (_, i) => change(CAP + 50 - i));
    setup("", long);
    await flush();
    for (let i = 0; i < (CAP - 50) / 50; i++) {
      fireEvent.click(screen.getByRole("button", { name: "Show 50 older" }));
      await flush();
    }
    expect(screen.getByText(/^Loaded the newest 1,000 commits on trunk/)).toBeTruthy();
  });

  it("agent text is text", async () => {
    const hostile = "<img src=x onerror=alert(1)>";
    const daemon = new FakeLandedDaemon();
    const landed = change(2, { description: hostile, bookmarks: ["main"] });
    const said = explanation(landed, landing("op2", { agent: hostile, message: hostile }));
    said.provenance = create(ConflictSideProvenanceSchema, {
      changeId: landed.changeId,
      latestRecord: { agent: hostile },
    });
    said.instructions = [
      create(ExplainedInstructionSchema, {
        sha256: "a".repeat(64),
        records: 1,
        comment: { text: hostile },
      }),
    ];
    daemon.history = [landed];
    daemon.explained.set(landed.changeId, said);
    setup(`change=${landed.changeId}`, daemon);
    await flush();
    expect(screen.getAllByText(hostile).length).toBeGreaterThan(2);
    expect(rowTexts()[0]).toContain(`asked by ${hostile}`);
    expect(document.querySelector("img")).toBeNull();
  });

  it("at a point", async () => {
    const daemon = twoLandings();
    const point = "b".repeat(128);
    daemon.operations.set(point, operation(point, REPO, T, { kind: OperationKind.LAND }));
    daemon.at.set(point, daemon.history.slice(1));
    setup(`at=${point}`, daemon);
    await flush();
    expect(screen.getByText("Viewing the past")).toBeTruthy();
    expect(screen.getByRole("link", { name: "Back to live" }).getAttribute("href")).toBe(
      `/repos/${REPO}/landed`,
    );
    expect(screen.queryByText("Explain the cache")).toBeNull();
    expect(screen.getByText("Parse the config")).toBeTruthy();
  });
});
