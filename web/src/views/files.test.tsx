// R3.38 test 11: the Files page over an in-memory daemon. It lists a tree,
// shows a file with its hidden characters marked, links its Audit page,
// reads at the scrubber's point, and indexes a tree its search finds
// unindexed.
import { create } from "@bufbuild/protobuf";
import { Code } from "@connectrpc/connect";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { EntryType } from "../gen/reef/api/v1/files_pb";
import {
  SymbolIndexState,
  SymbolKind,
  SymbolIndexStatusSchema,
  SymbolOccurrenceSchema,
} from "../gen/reef/api/v1/symbols_pb";
import type { Live } from "../live/share";
import type { OperationWindow } from "../log/window";
import { daemonError, immediateFrames, sessionInvalid, settle } from "../test/fakes";
import { FakeRepoDaemon, REPO, type FakeTree } from "../test/smartlog-daemon";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "../test/testing-library";
import { navigate, useSearch } from "../ui/router";
import { Files } from "./Files";
import { filesHref, filesParams } from "./files-route";

beforeEach(() => {
  // jsdom has no layout, and so no scrollIntoView.
  Element.prototype.scrollIntoView = vi.fn();
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

const LIB = "def parse(x):\n    return x.strip()\n";

/** A window no operation moves; the snapshot is one object, as the real one's is. */
const EMPTY_WINDOW = {
  subscribe: () => () => undefined,
  getSnapshot: () => EMPTY_SNAPSHOT,
} as unknown as OperationWindow;
const EMPTY_SNAPSHOT = { records: [] };

function setup(
  query: string,
  configure?: (daemon: FakeRepoDaemon) => void,
  win?: OperationWindow,
  tree: FakeTree = {
    "lib.py": { content: LIB },
    "src/": {},
    "src/a.py": { content: "x = 1\n" },
  },
) {
  window.history.replaceState(null, "", `/repos/${REPO}/files?${query}`);
  const daemon = new FakeRepoDaemon();
  daemon.tree = tree;
  configure?.(daemon);
  const view = win ?? EMPTY_WINDOW;
  const onSessionInvalid = vi.fn();
  function Harness() {
    const params = filesParams(REPO, useSearch());
    return (
      <Files
        connection={daemon.connection()}
        live={{} as Live}
        frame={immediateFrames}
        onSessionInvalid={onSessionInvalid}
        window={view}
        params={params}
      />
    );
  }
  render(<Harness />);
  return { daemon, onSessionInvalid };
}

async function flush() {
  await act(async () => {
    await settle(60);
  });
}

const names = () =>
  [...document.querySelectorAll(".files-entries li a")].map((link) => link.textContent);

describe("Files", () => {
  it("lists the root with directories first and shows a file's lines", async () => {
    setup("");
    await flush();
    expect(names()).toEqual(["src/", "lib.py"]);
    cleanup();
    setup("path=lib.py");
    await flush();
    const table = screen.getByRole("table", { name: "File" });
    expect(within(table).getByText("def parse(x):")).toBeTruthy();
    expect(
      within(table)
        .getAllByRole("link")
        .map((link) => link.textContent),
    ).toEqual(["1", "2"]);
  });

  it("links the listed directory on the map when live, and not at a point (R3.36)", async () => {
    setup("path=src/");
    await flush();
    expect(screen.getByRole("link", { name: "Show on the map" }).getAttribute("href")).toBe(
      `/repos/${REPO}/map?path=src%2F`,
    );
    cleanup();
    setup("path=src/&at=op00000000000001");
    await flush();
    expect(screen.queryByRole("link", { name: "Show on the map" })).toBeNull();
  });

  it("links the file's Audit page at the commit read, with the selected line", async () => {
    const { daemon } = setup("path=lib.py");
    await flush();
    expect(screen.getByRole("link", { name: "Audit" }).getAttribute("href")).toBe(
      `/repos/${REPO}/audit?path=lib.py&rev=${daemon.treeCommit}`,
    );
    cleanup();
    setup("path=lib.py&line=2");
    await flush();
    expect(screen.getByRole("link", { name: "Audit" }).getAttribute("href")).toBe(
      `/repos/${REPO}/audit?path=lib.py&lines=2&rev=${daemon.treeCommit}`,
    );
  });

  it("selects a line without reading the directory again", async () => {
    const { daemon } = setup("path=lib.py");
    await flush();
    const table = screen.getByRole("table", { name: "File" });
    const calls = daemon.fileCalls.length;
    act(() => {
      fireEvent.click(within(table).getByRole("link", { name: "2" }));
    });
    await flush();
    expect(new URLSearchParams(window.location.search).get("line")).toBe("2");
    expect(daemon.fileCalls).toHaveLength(calls);
    const rows = [...table.querySelectorAll("tr")];
    expect(rows.filter((row) => row.getAttribute("aria-selected") === "true")).toHaveLength(1);
  });

  it("draws content as text and hidden characters as markers", async () => {
    setup("path=evil.py", undefined, undefined, {
      "evil.py": { content: "<script>alert(1)</script>\n<b>x</b> \u202e e\n" },
      "a\u200bb.py": { content: "" },
    });
    await flush();
    expect(screen.getByText("<script>alert(1)</script>")).toBeTruthy();
    expect(screen.getByRole("table", { name: "File" }).textContent).toContain("<b>x</b>");
    expect(document.querySelector("script")).toBeNull();
    expect(document.querySelector("b")).toBeNull();
    const marker = screen.getByTitle("U+202E");
    expect(marker.textContent).toBe("⟨U+202E⟩");
    expect(marker.closest("tr")?.className).toBe("has-hidden");
    cleanup();
    setup("", undefined, undefined, { "a\u200bb.py": { content: "" } });
    await flush();
    expect(screen.getByTitle("U+200B").textContent).toBe("⟨U+200B⟩");
  });

  it("marks hidden characters in a search result, a symlink's target and the listing's directory", async () => {
    setup("symbol=par\u202ese", (daemon) => {
      daemon.searchAnswer = [
        create(SymbolOccurrenceSchema, {
          path: "li\u202eb.py",
          name: "par\u202ese",
          kind: SymbolKind.FUNCTION,
          range: { startLine: 0, startColumn: 0, endLine: 0, endColumn: 5 },
        }),
      ];
    });
    await flush();
    const results = document.querySelector(".files-symbols") as HTMLElement;
    expect(results.textContent).toContain("par⟨U+202E⟩se");
    expect(results.textContent).toContain("li⟨U+202E⟩b.py:1");
    expect(within(results).getAllByTitle("U+202E")).toHaveLength(2);

    cleanup();
    setup("path=link", undefined, undefined, {
      link: { type: EntryType.SYMLINK, content: "tar\u202eget" },
    });
    await flush();
    const pane = document.querySelector(".files-file") as HTMLElement;
    expect(pane.textContent).toContain("Symlink to tar⟨U+202E⟩get");
    expect(within(pane).getByTitle("U+202E")).toBeTruthy();

    cleanup();
    setup(new URLSearchParams({ path: "d\u202e/" }).toString(), undefined, undefined, {
      "d\u202e/": {},
      "d\u202e/f.txt": { content: "x\n" },
    });
    await flush();
    expect(document.querySelector(".files-list h3")?.textContent).toBe("d⟨U+202E⟩/");
  });

  it("shows the revision and search the URL leaves the page reading", async () => {
    setup("rev=main&symbol=pars");
    await flush();
    const revision = screen.getByLabelText<HTMLInputElement>("Revision");
    expect(revision.value).toBe("main");
    expect(screen.getByLabelText<HTMLInputElement>("Find symbol").value).toBe("pars");
    // A draft in one field survives the other field's parameter changing, with its focus.
    fireEvent.change(revision, { target: { value: "draft" } });
    revision.focus();
    act(() => {
      fireEvent.click(screen.getByRole("link", { name: "Clear" }));
    });
    await flush();
    expect(screen.getByLabelText<HTMLInputElement>("Find symbol").value).toBe("");
    const kept = screen.getByLabelText<HTMLInputElement>("Revision");
    expect(kept).toBe(revision);
    expect(kept.value).toBe("draft");
    expect(document.activeElement).toBe(revision);
    act(() => {
      navigate(filesHref({ repo: REPO, rev: "other" }));
    });
    await flush();
    expect(screen.getByLabelText<HTMLInputElement>("Revision").value).toBe("other");
  });

  it("banners the point, reads nothing for a new operation there, and re-reads live", async () => {
    const listeners = new Set<() => void>();
    let snapshot = { records: [{ id: "op00000000000001" }] };
    const win = {
      subscribe: (listener: () => void) => {
        listeners.add(listener);
        return () => listeners.delete(listener);
      },
      getSnapshot: () => snapshot,
    } as unknown as OperationWindow;
    const { daemon } = setup("path=lib.py&at=op00000000000001", undefined, win);
    await flush();
    expect(screen.getByRole("status").textContent).toContain("Viewing the past");
    const calls = daemon.fileCalls.length;
    act(() => {
      snapshot = { records: [{ id: "op00000000000002" }] };
      for (const listener of listeners) listener();
    });
    await flush();
    expect(daemon.fileCalls).toHaveLength(calls);

    cleanup();
    const live = setup("path=lib.py", undefined, win);
    await flush();
    expect(live.daemon.fileCalls).toHaveLength(1);
    act(() => {
      snapshot = { records: [{ id: "op00000000000003" }] };
      for (const listener of listeners) listener();
    });
    await waitFor(() => {
      expect(live.daemon.fileCalls).toHaveLength(2);
    });
  });

  it("names a revision that names nothing at the point", async () => {
    setup("rev=nope&at=op00000000000001", (daemon) => {
      daemon.failFiles = daemonError(
        Code.InvalidArgument,
        { reason: "REVISION_NOT_FOUND" },
        "nope names no commit",
      );
    });
    await flush();
    expect(screen.getByText("names no commit at this point.", { exact: false })).toBeTruthy();
    expect(screen.getByRole("alert")).toBeTruthy();
  });

  it("names a binary file and cuts a large one", async () => {
    setup("path=blob.bin", undefined, undefined, { "blob.bin": { content: "abc\u0000def" } });
    await flush();
    expect(screen.getByText(/Binary file, 7 bytes/)).toBeTruthy();
    cleanup();
    // A few hundred 1 KiB lines, not tens of thousands: 256 KiB of rows is
    // enough to prove the cut, and the whole suite must stay under 5 s a test.
    setup("path=big.txt", undefined, undefined, {
      "big.txt": { content: `${"x".repeat(1023)}\n`.repeat(300) },
    });
    await flush();
    expect(screen.getByText(/Showing the first 256 KiB of 307200 bytes/)).toBeTruthy();
    expect(screen.getByRole("table", { name: "File" }).querySelectorAll("tr")).toHaveLength(256);
  });

  it("keeps the new point's listing when the last point's Show more answers late", async () => {
    let release: () => void = () => undefined;
    const { daemon } = setup("at=op00000000000001", (fake) => {
      fake.tree = { "a.txt": { content: "a\n" }, "b.txt": { content: "b\n" } };
      fake.filePage = 1;
    });
    await flush();
    expect(names()).toEqual(["a.txt"]);
    daemon.holdFiles = new Promise<void>((resolve) => {
      release = resolve;
    });
    act(() => {
      fireEvent.click(screen.getByRole("button", { name: "Show more" }));
    });
    await flush();
    // Another point's listing, read while the old point's next page is held.
    daemon.tree = { "z.txt": { content: "z\n" } };
    daemon.treeCommit = "e".repeat(32);
    act(() => {
      navigate(filesHref({ repo: REPO, at: "op00000000000002" }));
    });
    await waitFor(() => {
      expect(names()).toEqual(["z.txt"]);
    });
    expect(document.querySelector(".files-revision")?.textContent).toContain("eeeeeeee");
    release();
    await flush();
    expect(names()).toEqual(["z.txt"]);
    expect(document.querySelector(".files-revision")?.textContent).toContain("eeeeeeee");
    expect(daemon.fileCalls).toHaveLength(3);
  });

  it("lists a search's results and links each to its line", async () => {
    setup("symbol=pars", (daemon) => {
      daemon.searchAnswer = [
        create(SymbolOccurrenceSchema, {
          path: "lib.py",
          name: "parse",
          kind: SymbolKind.FUNCTION,
          range: { startLine: 0, startColumn: 4, endLine: 0, endColumn: 9 },
        }),
      ];
    });
    await flush();
    const link = screen.getByRole("link", { name: "parse" });
    expect(link.getAttribute("href")).toBe(`/repos/${REPO}/files?path=lib.py&line=1&symbol=pars`);
    expect(screen.getByText(/function · lib\.py:1/)).toBeTruthy();
  });

  it("indexes a tree its search finds unindexed, with progress, then searches again", async () => {
    let release: () => void = () => undefined;
    const indexing = create(SymbolIndexStatusSchema, {
      state: SymbolIndexState.INDEXING,
      files: 7n,
      filesIndexed: 3n,
    });
    const complete = create(SymbolIndexStatusSchema, { state: SymbolIndexState.COMPLETE });
    const { daemon } = setup("symbol=pars", (daemon) => {
      daemon.failSearch = daemonError(
        Code.FailedPrecondition,
        { reason: "SYMBOLS_NOT_INDEXED", metadata: { commit_id: daemon.treeCommit, missing: "7" } },
        "not indexed",
      );
      daemon.indexStatuses = [indexing, complete];
      daemon.holdIndex = new Promise<void>((resolve) => {
        release = resolve;
      });
      daemon.onIndex = (call) => {
        if (call > 1) daemon.failSearch = undefined;
      };
      daemon.searchAnswer = [
        create(SymbolOccurrenceSchema, {
          path: "lib.py",
          name: "parse",
          kind: SymbolKind.FUNCTION,
          range: { startLine: 0, startColumn: 4, endLine: 0, endColumn: 9 },
        }),
      ];
    });
    await flush();
    expect(daemon.indexCalls).toHaveLength(2);
    expect(screen.getByText("Indexing symbols for this tree: 3 of 7 files")).toBeTruthy();
    release();
    await waitFor(() => {
      expect(screen.getByRole("link", { name: "parse" })).toBeTruthy();
    });
    expect(daemon.searchCalls).toHaveLength(2);
    expect(daemon.indexCalls[0]).toMatchObject({
      revision: daemon.treeCommit,
      skipSnapshot: true,
      wait: { seconds: 2n },
    });
  });

  it("gives up after two minutes and offers Search again", async () => {
    let clock = 1_000_000;
    vi.spyOn(Date, "now").mockImplementation(() => clock);
    const indexing = create(SymbolIndexStatusSchema, { state: SymbolIndexState.INDEXING });
    const { daemon } = setup("symbol=pars", (daemon) => {
      daemon.failSearch = daemonError(
        Code.FailedPrecondition,
        { reason: "SYMBOLS_NOT_INDEXED", metadata: { commit_id: daemon.treeCommit } },
        "not indexed",
      );
      daemon.indexStatuses = [indexing];
      daemon.onIndex = () => {
        clock += 60_000;
      };
    });
    await flush();
    expect(screen.getByText("Still indexing after 2 minutes.", { exact: false })).toBeTruthy();
    const calls = daemon.indexCalls.length;
    act(() => {
      fireEvent.click(screen.getByRole("button", { name: "Search again" }));
    });
    await waitFor(() => {
      expect(daemon.indexCalls.length).toBeGreaterThan(calls);
    });
  });

  it("hands an invalid session's indexing error to onSessionInvalid", async () => {
    const { onSessionInvalid } = setup("symbol=pars", (daemon) => {
      daemon.failSearch = daemonError(
        Code.FailedPrecondition,
        { reason: "SYMBOLS_NOT_INDEXED", metadata: { commit_id: daemon.treeCommit, missing: "7" } },
        "not indexed",
      );
      daemon.failIndex = sessionInvalid();
    });
    await flush();
    expect(onSessionInvalid).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole("button", { name: "Search again" })).toBeNull();
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("indexes on a search, never on opening a directory or a file", async () => {
    const root = setup("");
    await flush();
    expect(root.daemon.indexCalls).toHaveLength(0);
    cleanup();
    const file = setup("path=lib.py");
    await flush();
    expect(file.daemon.indexCalls).toHaveLength(0);
    expect(file.daemon.searchCalls).toHaveLength(0);
  });

  it("says symbol search is off when the daemon has it disabled", async () => {
    setup("symbol=pars", (daemon) => {
      daemon.failSearch = daemonError(
        Code.FailedPrecondition,
        { reason: "SYMBOLS_DISABLED" },
        "disabled",
      );
    });
    await flush();
    expect(screen.getByText(/Symbol search is off in this daemon's configuration/)).toBeTruthy();
  });
});
