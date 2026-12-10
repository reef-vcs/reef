// R3.36 test 15: the Map page over an in-memory daemon: "Same files" and the
// marks, the detail, heat and the last hour's landings, hostile text, a
// directory area, a read on an operation, and developer mode's commands.
import { create } from "@bufbuild/protobuf";
import { timestampFromMs } from "@bufbuild/protobuf/wkt";
import { MappedWorkspaceSchema } from "../gen/reef/api/v1/workspaces_pb";
import { afterEach, describe, expect, it, vi } from "vitest";
import { OperationKind } from "../gen/reef/api/v1/operations_pb";
import { PresenceEndReason, PresenceKind } from "../gen/reef/api/v1/presence_pb";
import { OperationStore } from "../live/operations";
import { MIN_SPACING_MS } from "../live/paced";
import { PresenceStore } from "../live/presence";
import type { Live } from "../live/share";
import { setDevMode } from "../ui/dev-mode";
import { immediateFrames, operation, operationsFrame, presenceFrame, settle } from "../test/fakes";
import { FakeMapDaemon, REPO, T, TRUNK, mapArea, mapped, overlapOf } from "../test/map-daemon";
import { act, cleanup, fireEvent, render, screen, within } from "../test/testing-library";
import { reverseHex, shortId } from "../ui/ids";
import { useSearch } from "../ui/router";
import { filesHref } from "./files-route";
import { mapHref, mapParams } from "./map-route";
import { WorkspaceMap } from "./WorkspaceMap";

const A = "aaaa00000000000a";
const B = "bbbb00000000000b";

afterEach(() => {
  cleanup();
  setDevMode(false);
  vi.useRealTimers();
});

/** Two workspaces overlapping on `src/lib.rs`. */
function daemonWithPair(): FakeMapDaemon {
  const daemon = new FakeMapDaemon();
  daemon.tree = { "src/": {}, "src/lib.rs": {}, "docs/": {}, "docs/x.md": {} };
  daemon.map = {
    repoId: REPO,
    atOperation: "op-1",
    trunkCommitId: TRUNK,
    workspaces: [
      mapped(A, {
        owner: "ann@host",
        areas: [mapArea("src/a.rs"), mapArea("src/lib.rs")],
        overlaps: [overlapOf(B, ["src/lib.rs"])],
      }),
      mapped(B, {
        owner: "bob@host",
        writtenAt: timestampFromMs(T - 1_000),
        areas: [mapArea("src/lib.rs")],
        overlaps: [overlapOf(A, ["src/lib.rs"])],
      }),
    ],
    workspaceCount: 2,
  };
  return daemon;
}

function setup(query: string, daemon = daemonWithPair()) {
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
  vi.setSystemTime(T);
  window.history.replaceState(null, "", `/repos/${REPO}/map${query}`);
  const operations = new OperationStore(immediateFrames);
  operations.applyFrame(operationsFrame({ live: true, cursor: "c0" }));
  const presence = new PresenceStore(immediateFrames);
  presence.beginResync();
  presence.applyFrame(presenceFrame([], true));
  const live = { operations, presence } as unknown as Live;
  const connection = daemon.connection();
  function Harness() {
    const params = mapParams(REPO, useSearch());
    return (
      <WorkspaceMap
        key={params.path}
        params={params}
        connection={connection}
        live={live}
        frame={immediateFrames}
        onSessionInvalid={() => undefined}
      />
    );
  }
  render(<Harness />);
  let cursor = 1;
  const ask = (kind: OperationKind) => {
    operations.applyFrame(
      operationsFrame({
        operations: [operation(`op${String(cursor)}`, REPO, T, { kind })],
        live: true,
        cursor: `c${String(cursor++)}`,
      }),
    );
  };
  return { daemon, presence, ask };
}

async function flush() {
  await act(async () => {
    await settle(400);
  });
}

/** Past the reads' spacing (live/paced.ts). */
async function later() {
  await act(async () => {
    await vi.advanceTimersByTimeAsync(MIN_SPACING_MS + 50);
    await settle(400);
  });
}

const table = () => screen.getByRole("table", { name: "Map" });

/** The row whose name link reads `name`. */
function row(name: string): HTMLElement | undefined {
  return within(table())
    .getAllByRole("row")
    .find((candidate) =>
      within(candidate)
        .queryAllByRole("link")
        .some((link) => link.textContent === name),
    );
}

/** The row named `name`, which the test expects to be there. */
function mustRow(name: string): HTMLElement {
  const found = row(name);
  if (!found) throw new Error(`no row named ${name}`);
  return found;
}

const detail = () => screen.getByRole("complementary", { name: "Selection" });

describe("WorkspaceMap", () => {
  it("names a pair in Same files, marks it, and its detail links both workspaces", async () => {
    const { daemon } = setup("");
    await flush();
    const region = screen.getByRole("region", { name: "Same files" });
    expect(
      within(region)
        .getByRole("link", { name: shortId(A) })
        .getAttribute("href"),
    ).toBe(`/repos/${REPO}/workspaces?workspace=${A}`);
    expect(
      within(region)
        .getByRole("link", { name: shortId(B) })
        .getAttribute("href"),
    ).toBe(`/repos/${REPO}/workspaces?workspace=${B}`);
    expect(within(region).getByRole("link", { name: "src/lib.rs" }).getAttribute("href")).toBe(
      mapHref({ repo: REPO, path: "", sel: "src/lib.rs" }),
    );
    expect(within(mustRow("src/")).getByText("same files")).toBeTruthy();
    expect(within(mustRow("lib.rs")).getByText("same files")).toBeTruthy();

    await act(async () => {
      fireEvent.click(within(mustRow("lib.rs")).getByRole("link", { name: "lib.rs" }));
      await settle(400);
    });
    const links = within(detail())
      .getAllByRole("link")
      .map((link) => link.getAttribute("href"));
    for (const workspace of daemon.map.workspaces ?? []) {
      expect(links).toContain(`/repos/${REPO}/workspaces?workspace=${workspace.workspaceId}`);
      expect(links).toContain(
        filesHref({
          repo: REPO,
          path: "src/lib.rs",
          rev: reverseHex(workspace.changeId ?? ""),
        }),
      );
    }
    expect(within(detail()).getByRole("heading", { name: "Workspaces here" })).toBeTruthy();
  });

  it("names the repository on the root's focus row", async () => {
    setup("");
    await flush();
    const first = mustRow("reef");
    expect(first).toBe(within(table()).getAllByRole("row")[1]);
    expect(within(first).getByRole("link", { name: "reef" }).getAttribute("title")).toBe("reef");
  });

  it("names the detail's workspace by identity and short id alone", async () => {
    setup("?sel=src/lib.rs");
    await flush();
    const line = (detail().querySelector(".map-here") as HTMLElement).querySelector(
      "li",
    ) as HTMLElement;
    expect(within(line).getByRole("link", { name: shortId(A) }).textContent).toBe(shortId(A));
    expect(line.textContent).not.toContain("(ann@host)");
  });

  it("shows no Same files region without a pair", async () => {
    const daemon = daemonWithPair();
    daemon.map = {
      ...daemon.map,
      workspaces: (daemon.map.workspaces ?? []).map((workspace) =>
        create(MappedWorkspaceSchema, { ...workspace, overlaps: [] }),
      ),
    };
    setup("", daemon);
    await flush();
    expect(screen.queryByRole("region", { name: "Same files" })).toBeNull();
  });

  it("paints editing from presence, a declared edit with no change, and the entry's end", async () => {
    const { presence } = setup("?sel=");
    await flush();
    await act(async () => {
      presence.applyFrame(
        presenceFrame(
          [
            {
              id: "p1",
              agent: "ann",
              repoId: REPO,
              workspaceId: A,
              kind: PresenceKind.EDITING,
              paths: ["src/a.rs"],
              byDaemon: true,
              updatedAt: timestampFromMs(T),
            },
            {
              id: "p2",
              agent: "cleo",
              repoId: REPO,
              workspaceId: B,
              kind: PresenceKind.EDITING,
              paths: ["docs/x.md"],
              byDaemon: false,
              updatedAt: timestampFromMs(T),
            },
          ],
          true,
        ),
      );
      await settle(400);
    });
    expect(row("a.rs")?.textContent).toContain("editing");
    expect(row("src/")?.textContent).toContain("editing");
    expect(row("x.md")?.textContent).toContain("about to edit");
    await act(async () => {
      fireEvent.click(within(mustRow("x.md")).getByRole("link", { name: "x.md" }));
      await settle(400);
    });
    expect(within(detail()).getByText("Editing now, with no change here")).toBeTruthy();
    expect(detail().textContent).toContain("docs/x.md");
    expect(detail().textContent).toContain("cleo");

    await act(async () => {
      presence.applyFrame(
        presenceFrame(
          [
            {
              id: "p2",
              agent: "cleo",
              repoId: REPO,
              workspaceId: B,
              kind: PresenceKind.EDITING,
              paths: ["docs/x.md"],
              byDaemon: false,
              ended: true,
              endReason: PresenceEndReason.CLEARED,
            },
          ],
          true,
        ),
      );
      await settle(400);
    });
    expect(row("x.md")).toBeUndefined();
    expect(detail().textContent).not.toContain("Editing now, with no change here");
  });

  it("marks the last hour's landings by shape and word, and links the landed history", async () => {
    const { daemon, ask } = setup("");
    await flush();
    daemon.map = { ...daemon.map, landed: [mapArea("README.md")], landedCommitCount: 1 };
    ask(OperationKind.SNAPSHOT);
    await later();
    const landed = row("README.md");
    expect(landed?.textContent).toContain("landed");
    expect(landed?.querySelector("svg rect")).toBeTruthy();
    expect(document.querySelector(".map-status")?.textContent).toContain(
      "1 commit landed in the last hour",
    );
    expect(document.querySelector(".map-status")?.textContent).toContain(
      "2 workspaces change files here",
    );
    await act(async () => {
      fireEvent.click(within(landed ?? table()).getByRole("link", { name: "README.md" }));
      await settle(400);
    });
    expect(within(detail()).getByText("Landed in the last hour")).toBeTruthy();
    expect(
      within(detail()).getByRole("link", { name: "which change landed what" }).getAttribute("href"),
    ).toBe(`/repos/${REPO}/landed`);
  });

  it("draws a path, an owner and an activity text as text, with markers", async () => {
    const daemon = daemonWithPair();
    daemon.map = {
      ...daemon.map,
      workspaces: [
        mapped(A, {
          owner: "ann\u202e@host",
          areas: [mapArea("src/\u202ex.rs")],
          purpose: "",
        }),
      ],
      workspaceCount: 1,
    };
    const { presence } = setup("", daemon);
    await flush();
    await act(async () => {
      presence.applyFrame(
        presenceFrame(
          [
            {
              id: "p1",
              agent: "ann",
              repoId: REPO,
              workspaceId: A,
              kind: PresenceKind.ACTIVITY,
              activity: "<b>x</b>\u202e",
              updatedAt: timestampFromMs(T),
            },
          ],
          true,
        ),
      );
      await settle(400);
    });
    expect(screen.getAllByTitle("U+202E").length).toBeGreaterThan(0);
    expect(within(detail()).getByText(/<b>x<\/b>/)).toBeTruthy();
    expect(document.querySelector("b")).toBeNull();
    const owner = detail().querySelector(".map-here .identity") as HTMLElement;
    expect(owner.textContent).toContain("⟨U+202E⟩");
    expect(owner.getAttribute("title")).toContain("⟨U+202E⟩");
    const avatar = mustRow("reef").querySelector(".avatar-stack [title]") as HTMLElement;
    expect(avatar.getAttribute("title")).toContain("⟨U+202E⟩");
  });

  it("counts the overlaps the detail does not list", async () => {
    const daemon = daemonWithPair();
    daemon.map = {
      ...daemon.map,
      workspaces: [
        mapped(A, {
          areas: [mapArea("src/a.rs")],
          overlaps: [overlapOf(B, ["src/lib.rs"]), overlapOf("cccc00000000000c", ["docs/x.md"])],
          overlapCount: 12,
        }),
      ],
      workspaceCount: 1,
    };
    setup("?sel=src/a.rs", daemon);
    await flush();
    expect(within(detail()).getByText("and 10 more overlaps")).toBeTruthy();
  });

  it("shows a directory area's count and focuses it from the detail", async () => {
    const daemon = daemonWithPair();
    daemon.map = {
      ...daemon.map,
      workspaces: [mapped(A, { areas: [mapArea("gen/", 150)] })],
      workspaceCount: 1,
    };
    setup("", daemon);
    await flush();
    expect(row("gen/")?.textContent).toContain("(150 files)");
    await act(async () => {
      fireEvent.click(within(mustRow("gen/")).getByRole("link", { name: "gen/" }));
      await settle(400);
    });
    await act(async () => {
      fireEvent.click(within(detail()).getByRole("link", { name: "Show only this directory" }));
      await settle(400);
    });
    expect(daemon.mapCalls.at(-1)?.path).toBe("gen");
    expect(daemon.fileCalls.at(-1)?.path).toBe("gen");
  });

  it("shows a landed directory's own count when no change reaches it", async () => {
    const daemon = daemonWithPair();
    daemon.map = {
      ...daemon.map,
      workspaces: [],
      workspaceCount: 0,
      landed: [mapArea("src/", 2)],
      landedCommitCount: 1,
    };
    setup("", daemon);
    await flush();
    expect(row("src/")?.textContent).toContain("(2 files)");
    expect(within(detail()).getByText(/src\/ \(2 files\)/)).toBeTruthy();
  });

  it("reads again on a new operation and never on a selection", async () => {
    const { daemon, ask } = setup("");
    await flush();
    const reads = daemon.mapCalls.length;
    await act(async () => {
      fireEvent.click(within(mustRow("lib.rs")).getByRole("link", { name: "lib.rs" }));
      await settle(400);
    });
    expect(daemon.mapCalls.length).toBe(reads);
    ask(OperationKind.SNAPSHOT);
    await later();
    expect(daemon.mapCalls.length).toBe(reads + 1);
  });

  it("shows developer mode's commands", async () => {
    setDevMode(true);
    setup("?sel=src/lib.rs");
    await flush();
    expect(screen.getAllByText(`reef ws map src/lib.rs --repo ${REPO}`).length).toBeGreaterThan(0);
    for (const id of [A, B]) {
      const change = id.slice(0, 8) + "0".repeat(24);
      expect(screen.getAllByText(`reef diff -r ${reverseHex(change)}`).length).toBeGreaterThan(0);
    }
  });
});
