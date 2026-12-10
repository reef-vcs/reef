// R3.36 test 13: the Map page's pure parts.
import { create, type MessageInitShape } from "@bufbuild/protobuf";
import { timestampFromMs } from "@bufbuild/protobuf/wkt";
import { describe, expect, it } from "vitest";
import { PresenceKind, PresenceSchema, type Presence } from "../gen/reef/api/v1/presence_pb";
import { T, mapArea as area, mapped as workspace, overlapOf as overlap } from "../test/map-daemon";
import { MAX_ROWS, heat, isUnder, landedWords, pairs, rows, type Heat } from "./map-logic";

function presence(id: string, init: MessageInitShape<typeof PresenceSchema> = {}): Presence {
  return create(PresenceSchema, {
    id,
    agent: "ann",
    repoId: "a3dda866c7e8f343",
    kind: PresenceKind.EDITING,
    paths: ["a.rs"],
    updatedAt: timestampFromMs(T),
    byDaemon: true,
    ...init,
  });
}

const shape = (found: { path: string; name: string; depth: number }[]) =>
  found.map((row) => `${String(row.depth)} ${row.name === "" ? "<focus>" : row.name}`);

describe("isUnder", () => {
  it("holds for the whole tree, a directory and its contents, and not a prefix that is no component", () => {
    expect(isUnder("a/b.rs", "")).toBe(true);
    expect(isUnder("a/", "a/")).toBe(true);
    expect(isUnder("a", "a/")).toBe(true);
    expect(isUnder("a/b.rs", "a/")).toBe(true);
    expect(isUnder("ab/", "a/")).toBe(false);
    expect(isUnder("ab/c.rs", "a/")).toBe(false);
    expect(isUnder("a/b.rs", "a")).toBe(false);
  });
});

describe("pairs", () => {
  it("merges both lists of one pair, sorted, with the larger count", () => {
    const a = workspace("aaaa00000000000a", {
      overlaps: [overlap("bbbb00000000000b", ["src/x.rs"], { pathCount: 3 })],
    });
    const b = workspace("bbbb00000000000b", {
      overlaps: [overlap("aaaa00000000000a", ["src/x.rs", "src/a.rs"], { pathCount: 2 })],
    });
    const [pair] = pairs([b, a]);
    expect(pair?.a.workspaceId).toBe("aaaa00000000000a");
    expect(pair?.b.workspaceId).toBe("bbbb00000000000b");
    expect(pair?.paths).toEqual(["src/a.rs", "src/x.rs"]);
    expect(pair?.pathCount).toBe(3);
  });

  it("holds a pair one side names and the other does not", () => {
    const a = workspace("aaaa00000000000a", {
      overlaps: [overlap("bbbb00000000000b", ["src/x.rs"])],
    });
    const b = workspace("bbbb00000000000b");
    expect(pairs([a, b])).toHaveLength(1);
    expect(pairs([a, b])[0]?.paths).toEqual(["src/x.rs"]);
  });

  it("leaves out an inactive overlap and one whose workspace is not listed", () => {
    const a = workspace("aaaa00000000000a", {
      overlaps: [
        overlap("bbbb00000000000b", ["src/x.rs"], { active: false }),
        overlap("cccc00000000000c", ["src/y.rs"]),
      ],
    });
    const b = workspace("bbbb00000000000b");
    expect(pairs([a, b])).toEqual([]);
  });

  it("lists each pair of three overlapping workspaces once, newest first", () => {
    const a = workspace("aaaa00000000000a", {
      writtenAt: timestampFromMs(T),
      overlaps: [overlap("bbbb00000000000b", ["a.rs"]), overlap("cccc00000000000c", ["b.rs"])],
    });
    const b = workspace("bbbb00000000000b", {
      writtenAt: timestampFromMs(T + 2_000),
      overlaps: [overlap("cccc00000000000c", ["c.rs"])],
    });
    const c = workspace("cccc00000000000c", { writtenAt: timestampFromMs(T + 1_000) });
    const found = pairs([a, b, c]);
    expect(
      found.map((pair) => `${pair.a.workspaceId.slice(0, 4)} ${pair.b.workspaceId.slice(0, 4)}`),
    ).toEqual(["aaaa bbbb", "bbbb cccc", "aaaa cccc"]);
  });
});

describe("heat", () => {
  it("marks a daemon's entry as observed and a client's as declared, and leaves the rest out", () => {
    const entries = [
      presence("daemon", { paths: ["src/a.rs", "src/b.rs"] }),
      presence("client", { byDaemon: false, paths: ["docs/x.md"] }),
      presence("elsewhere", { repoId: "ffff000000000000" }),
      presence("activity", { kind: PresenceKind.ACTIVITY, paths: [] }),
      presence("no-paths", { paths: [] }),
    ];
    const byEntry = new Map([["daemon", ["ann"]]]);
    const found = heat(entries, "a3dda866c7e8f343", byEntry);
    expect(found.map((spot) => `${spot.path} ${spot.declared ? "declared" : "observed"}`)).toEqual([
      "src/a.rs observed",
      "src/b.rs observed",
      "docs/x.md declared",
    ]);
    expect(found[0]?.agents).toEqual(["ann"]);
    expect(found[0]?.updatedAt).toBe(T);
  });
});

describe("landedWords", () => {
  it("counts one, none, many, and a cut list at 200", () => {
    expect(landedWords(1, false)).toBe("1 commit landed");
    expect(landedWords(0, false)).toBe("0 commits landed");
    expect(landedWords(2, false)).toBe("2 commits landed");
    expect(landedWords(200, true)).toBe("200+ commits landed");
    expect(landedWords(3, true)).toBe("3+ commits landed");
  });
});

describe("rows", () => {
  it("puts the focus first, then directories and files by name at every level", () => {
    const w = workspace("aaaa00000000000a", {
      areas: [area("src/b.rs"), area("src/a.rs"), area("top.md")],
    });
    const found = rows("", [w], [], ["docs"], [], []).rows;
    expect(found.map((row) => row.path)).toEqual([
      "",
      "docs/",
      "src/",
      "src/a.rs",
      "src/b.rs",
      "top.md",
    ]);
    expect(found.map((row) => row.depth)).toEqual([0, 1, 1, 2, 2, 1]);
    expect(found[1]).toMatchObject({ cold: true, name: "docs", files: 0 });
    expect(found[2]).toMatchObject({ cold: false, files: 2, workspaces: ["aaaa00000000000a"] });
    expect(found[0]?.files).toBe(3);
  });

  it("joins a chain of one-child directories and stops at a second child", () => {
    const only = workspace("aaaa00000000000a", { areas: [area("web/src/a.ts")] });
    expect(shape(rows("", [only], [], [], [], []).rows)).toEqual([
      "0 <focus>",
      "1 web/src",
      "2 a.ts",
    ]);
    const two = workspace("aaaa00000000000a", {
      areas: [area("web/src/a.ts"), area("web/b.ts")],
    });
    expect(shape(rows("", [two], [], [], [], []).rows)).toEqual([
      "0 <focus>",
      "1 web",
      "2 src",
      "3 a.ts",
      "2 b.ts",
    ]);
  });

  it("keeps a nested rolled directory inside the outermost one", () => {
    const w = workspace("aaaa00000000000a", { areas: [area("a/b/c/", 130)] });
    const painted: Heat[] = [
      {
        path: "a/b/c/x.rs",
        declared: false,
        agents: ["ann"],
        workspaceId: w.workspaceId,
        updatedAt: T,
      },
    ];
    const found = rows("", [w], [area("a/b/", 120)], [], painted, []).rows;
    expect(found.map((row) => row.path)).toEqual(["", "a/b/"]);
    expect(found[1]).toMatchObject({
      path: "a/b/",
      files: 130,
      rolled: 120,
      workspaces: ["aaaa00000000000a"],
      now: "editing",
      also: ["landed"],
    });
  });

  it("marks a pair's path without adding a row for it", () => {
    const a = workspace("aaaa00000000000a", {
      areas: [area("src/", 150)],
      overlaps: [overlap("bbbb00000000000b", ["src/a.rs"])],
    });
    const b = workspace("bbbb00000000000b", {
      areas: [area("src/", 150)],
      overlaps: [overlap("aaaa00000000000a", ["src/a.rs"])],
    });
    const found = rows("src/", [a, b], [], [], [], pairs([a, b])).rows;
    expect(found.map((row) => row.path)).toEqual(["src/"]);
    expect(found[0]?.marked).toBe(true);
  });

  it("shows a directory area as one row with its count and no children", () => {
    const rolled = workspace("aaaa00000000000a", { areas: [area("gen/", 150)] });
    const file = workspace("bbbb00000000000b", { areas: [area("gen/007/f.rs")] });
    const found = rows("", [rolled, file], [], [], [], []).rows;
    expect(found.map((row) => row.path)).toEqual(["", "gen/"]);
    expect(found[1]).toMatchObject({ rolled: 150, files: 151, dir: true });
    expect(found[1]?.workspaces).toEqual(["aaaa00000000000a", "bbbb00000000000b"]);
  });

  it("shows a heat path no change touches, with the first word that applies and the rest in also", () => {
    const w = workspace("aaaa00000000000a", { areas: [area("src/b.rs")] });
    const painted: Heat[] = [
      {
        path: "src/a.rs",
        declared: false,
        agents: ["ann"],
        workspaceId: w.workspaceId,
        updatedAt: T,
      },
      {
        path: "src/a.rs",
        declared: true,
        agents: ["bob"],
        workspaceId: w.workspaceId,
        updatedAt: T,
      },
    ];
    const found = rows("", [w], [], [], painted, []).rows;
    expect(found.map((row) => row.path)).toContain("src/a.rs");
    const file = found.find((row) => row.path === "src/a.rs");
    expect(file).toMatchObject({ now: "about to edit", also: ["editing"] });
    expect(found.find((row) => row.path === "src/")?.now).toBe("about to edit");
    expect(found.find((row) => row.path === "")?.now).toBe("about to edit");
  });

  it("puts editing before landed when a daemon's entry names a path in a landed directory", () => {
    const painted: Heat[] = [
      {
        path: "src/a.rs",
        declared: false,
        agents: ["ann"],
        workspaceId: "aaaa00000000000a",
        updatedAt: T,
      },
    ];
    const found = rows("", [], [area("src/", 2)], [], painted, []).rows;
    expect(found.find((row) => row.path === "src/")).toMatchObject({
      path: "src/",
      now: "editing",
      also: ["landed"],
    });
  });

  it("marks the landings of the last hour, a landed directory holding a file row too", () => {
    const landed = [area("README.md"), area("src/", 2)];
    const found = rows("", [], landed, [], [], []).rows;
    expect(found.map((row) => row.path)).toEqual(["", "src/", "README.md"]);
    expect(found[1]).toMatchObject({ now: "landed", rolled: 2 });
    expect(found[2]).toMatchObject({ now: "landed", dir: false });
    const marked = rows("", [], [area("src/", 2)], [], [], []).rows;
    expect(marked.find((row) => row.path === "")?.now).toBe("landed");
  });

  it("marks a pair's listed file and the directories above it", () => {
    const a = workspace("aaaa00000000000a", {
      areas: [area("src/x.rs")],
      overlaps: [overlap("bbbb00000000000b", ["src/x.rs"])],
    });
    const b = workspace("bbbb00000000000b", { areas: [area("src/x.rs")] });
    const found = rows("", [a, b], [], [], [], pairs([a, b])).rows;
    expect(found.map((row) => [row.path, row.marked])).toEqual([
      ["", true],
      ["src/", true],
      ["src/x.rs", true],
    ]);
    expect(found[0]?.workspaces).toEqual(["aaaa00000000000a", "bbbb00000000000b"]);
  });

  it("builds at most MAX_ROWS rows and counts the rest", () => {
    const many = Array.from({ length: MAX_ROWS }, (_, at) =>
      area(`f${String(at).padStart(4, "0")}.rs`),
    );
    const w = workspace("aaaa00000000000a", { areas: many });
    const found = rows("", [w], [], [], [], []);
    expect(found.rows).toHaveLength(MAX_ROWS);
    expect(found.rows[0]?.path).toBe("");
    expect(found.more).toBe(1);
  });

  it("reads the read's caps in one pass and stops building rows at MAX_ROWS", () => {
    const many = Array.from({ length: 200 }, (_, at) => {
      const id = `${String(at).padStart(15, "0")}a`;
      return workspace(id, {
        areas: Array.from({ length: 100 }, (_, index) => area(`gen/${id}/${String(index)}/f.rs`)),
      });
    });
    // The read's caps: 200 workspaces of 100 areas, 20,000 areas in all.
    const start = performance.now();
    const found = rows("", many, [], ["gen", "docs"], [], []);
    const ms = performance.now() - start;
    expect(found.rows).toHaveLength(MAX_ROWS);
    expect(found.more).toBeGreaterThan(0);
    expect(ms, `rows() at the read's caps took ${ms.toFixed(0)} ms`).toBeLessThan(1_000);
  }, 5_000);

  it("gives the same rows in the same order for the same input in another order", () => {
    const a = workspace("aaaa00000000000a", {
      areas: [area("src/x.rs"), area("docs/d.md")],
      overlaps: [overlap("bbbb00000000000b", ["src/x.rs"])],
    });
    const b = workspace("bbbb00000000000b", { areas: [area("src/x.rs")] });
    const painted: Heat[] = [
      {
        path: "docs/d.md",
        declared: true,
        agents: ["ann"],
        workspaceId: b.workspaceId,
        updatedAt: T,
      },
    ];
    const landed = [area("README.md")];
    const one = rows("", [a, b], landed, ["bin"], painted, pairs([a, b]));
    const other = rows("", [b, a], [...landed], ["bin"], [...painted].reverse(), pairs([b, a]));
    expect(other).toEqual(one);
  });

  it("reads a focus's rows from its own level and keeps the focus row's areas", () => {
    const rolled = workspace("aaaa00000000000a", {
      areas: [area("src/a.rs"), area("src/", 3)],
    });
    const found = rows("src/", [rolled], [], [], [], []).rows;
    expect(found[0]).toMatchObject({ path: "src/", depth: 0, rolled: 3, files: 4 });
    const deep = workspace("aaaa00000000000a", { areas: [area("src/lib/b.rs")] });
    expect(shape(rows("src/", [deep], [], [], [], []).rows)).toEqual(["0 src", "1 lib", "2 b.rs"]);
  });
});
