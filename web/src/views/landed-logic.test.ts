// R3.47 tests 9 to 12: the landed history's revsets, joins, rows and words,
// with no React and no daemon.
import { describe, expect, it } from "vitest";
import { TransitionActor } from "../gen/reef/api/v1/lifecycle_pb";
import type { ChangeExplanation } from "../gen/reef/api/v1/history_pb";
import { change, explanation, landing } from "../test/landed-daemon";
import {
  askedBy,
  destinationLabel,
  destinationRevset,
  landedRows,
  mergeNewest,
  type LandedRow,
} from "./landed-logic";

const commits = (entries: readonly { commitId: string }[]) => entries.map((c) => c.commitId);

describe("destination revsets", () => {
  it("reads the trunk's first parents, or a bookmark's named exactly and escaped", () => {
    expect(destinationRevset("")).toBe("first_ancestors(trunk()) ~ root()");
    expect(destinationRevset("main")).toBe('first_ancestors(bookmarks(exact:"main")) ~ root()');
    expect(destinationRevset('a"b\\c')).toBe(
      'first_ancestors(bookmarks(exact:"a\\"b\\\\c")) ~ root()',
    );
  });
});

describe("the newest page joins what is held", () => {
  const [c1, c2, c3, c4, c5] = [1, 2, 3, 4, 5].map((n) => change(n));
  it("puts the page's new commits before what is held", () => {
    const joined = mergeNewest([c3!, c2!, c1!], [c5!, c4!, c3!]);
    expect(joined.joined).toBe(true);
    expect(commits(joined.entries)).toEqual(commits([c5!, c4!, c3!, c2!, c1!]));
  });
  it("takes the page alone when it shares nothing, or nothing is held", () => {
    expect(mergeNewest([c2!, c1!], [c5!, c4!])).toEqual({ entries: [c5, c4], joined: false });
    expect(mergeNewest([], [c5!, c4!])).toEqual({ entries: [c5, c4], joined: false });
  });
});

function rowsOf(rows: LandedRow[]): string[] {
  return rows.map((row) =>
    row.kind === "together"
      ? `together(${String(row.count)})`
      : row.kind === "landed"
        ? `landed ${row.change.description.split("\n")[0] ?? ""}`
        : `outside [${row.changes.map((c) => c.description.split("\n")[0] ?? "").join(", ")}]`,
  );
}

describe("rows", () => {
  it("groups a landing's changes and folds the commits from outside Reef", () => {
    const named = (n: number, name: string) => change(n, { description: name });
    const [l5, l4, l3, o2, o1, l0] = [
      named(5, "L5"),
      named(4, "L4"),
      named(3, "L3"),
      named(2, "O2"),
      named(1, "O1"),
      named(16, "L0"),
    ];
    const explained = new Map<string, ChangeExplanation>([
      [l5.commitId, explanation(l5, landing("X"))],
      [l4.commitId, explanation(l4, landing("X"))],
      [l3.commitId, explanation(l3, landing("Y"))],
      [o2.commitId, explanation(o2)],
      [o1.commitId, explanation(o1)],
      [l0.commitId, explanation(l0, landing("Z"))],
    ]);
    const rows = landedRows([l5, l4, l3, o2, o1, l0], explained, "main");
    expect(rowsOf(landedRows([l5, l4, l3, o2, o1, l0], explained, ""))).toEqual([
      "outside [L5, L4, L3, O2, O1, L0]",
    ]);
    expect(rowsOf(rows)).toEqual([
      "together(2)",
      "landed L5",
      "landed L4",
      "landed L3",
      "outside [O2, O1]",
      "landed L0",
    ]);
    expect(rows.map((row) => row.key)).toEqual([
      "t:X",
      `l:${l5.commitId}`,
      `l:${l4.commitId}`,
      `l:${l3.commitId}`,
      `o:${o2.commitId}`,
      `l:${l0.commitId}`,
    ]);
  });
  it("gives a single change of an operation no group", () => {
    const one = change(1);
    const rows = landedRows(
      [one],
      new Map([[one.commitId, explanation(one, landing("X"))]]),
      "main",
    );
    expect(rowsOf(rows)).toEqual(["landed Change 1"]);
  });
  it("counts only landings onto this destination", () => {
    const one = change(1);
    const explained = new Map([[one.commitId, explanation(one, landing("X"))]]);
    expect(rowsOf(landedRows([one], explained, "release"))).toEqual(["outside [Change 1]"]);
    // The trunk is the bookmark its head carries, whatever the label says.
    const head = change(2, { bookmarks: ["agent-fix", "develop", "develop@origin"] });
    const onDevelop = new Map([
      [head.commitId, explanation(head, landing("Y", { destination: "develop" }))],
    ]);
    expect(rowsOf(landedRows([head], onDevelop, ""))).toEqual(["landed Change 2"]);
  });
});

describe("who asked and the label", () => {
  it("names the web UI, a remote token, an agent, a person or an agent", () => {
    expect(askedBy(landing("X", { web: { session: "0123456789abcdef" } }))).toBe(
      "a person in the web UI",
    );
    expect(askedBy(landing("X", { remote: { tokenName: "ci-bot" } }))).toBe("token ci-bot");
    expect(askedBy(landing("X", { agent: "agent@e2e" }))).toBe("agent@e2e");
    expect(askedBy(landing("X", { actor: TransitionActor.HUMAN }))).toBe("a person");
    expect(askedBy(landing("X"))).toBe("an agent");
  });
  it("labels the trunk by its local bookmark", () => {
    const head = change(1, { bookmarks: ["main@origin", "main"] });
    expect(destinationLabel("", [head])).toBe("main");
    expect(destinationLabel("", [change(1)])).toBe("trunk");
    expect(destinationLabel("", [change(1, { bookmarks: ["agent-fix", "main"] })])).toBe("main");
    expect(destinationLabel("", [change(1, { bookmarks: ["agent-fix"] })])).toBe("agent-fix");
    expect(destinationLabel("", [])).toBe("trunk");
    expect(destinationLabel("release", [head])).toBe("release");
  });
});
