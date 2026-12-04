// R3.47 test 49: which revert the landed pane offers for each row, and the
// request a touch approves.
import { describe, expect, it } from "vitest";
import type { Change } from "../gen/reef/api/v1/changes_pb";
import type { ChangeExplanation } from "../gen/reef/api/v1/history_pb";
import { TransitionActor } from "../gen/reef/api/v1/lifecycle_pb";
import { change, explanation, landing } from "../test/landed-daemon";
import { CAP } from "./landed-logic";
import type { LandedRead } from "./landed-model";
import type { LandedParams } from "./landed-route";
import { conflictedPaths, revertOffers, revertRequest } from "./revert-logic";

const REPO = "a3dda866c7e8f343";

/** Newest first: a landing alone, two landed together, one from outside. */
function read(): LandedRead {
  const alone = change(4, { bookmarks: ["main", "main@origin"] });
  const upper = change(3);
  const lower = change(2);
  const outside = change(1);
  const explanations = new Map<string, ChangeExplanation>([
    [alone.commitId, explanation(alone, landing("op4"))],
    [upper.commitId, explanation(upper, landing("op3"))],
    [lower.commitId, explanation(lower, landing("op3"))],
  ]);
  return {
    label: "main",
    entries: [alone, upper, lower, outside],
    older: { token: "", at: "" },
    explanations,
    destinations: ["main"],
  };
}

const params = (selected: Change, more: Partial<LandedParams> = {}): LandedParams => ({
  repo: REPO,
  dest: "",
  change: selected.changeId,
  at: "",
  ...more,
});

describe("revertOffers", () => {
  const held = read();
  const [alone, upper, lower, outside] = held.entries as [Change, Change, Change, Change];

  it("a landing alone offers its change", () => {
    expect(revertOffers(held, params(alone))).toEqual({
      kind: "offers",
      destination: "main",
      head: alone.commitId,
      offers: [{ words: "Revert this change", commits: [alone.commitId] }],
    });
  });

  it("a change landed together offers it and the group, newest first", () => {
    for (const selected of [upper, lower]) {
      const offered = revertOffers(held, params(selected));
      expect(offered).toEqual({
        kind: "offers",
        destination: "main",
        head: alone.commitId,
        offers: [
          { words: "Revert this change", commits: [selected.commitId] },
          {
            words: "Revert the 2 changes landed together",
            commits: [upper.commitId, lower.commitId],
          },
        ],
      });
    }
  });

  it("a group cut at the page's end offers no group revert", () => {
    const cut: LandedRead = {
      ...held,
      entries: [alone, upper],
      older: { token: "more", at: "" },
    };
    expect(revertOffers(cut, params(upper))).toEqual({
      kind: "offers",
      destination: "main",
      head: alone.commitId,
      offers: [{ words: "Revert this change", commits: [upper.commitId] }],
    });
  });

  it("a group cut by the page's cap offers no group revert", () => {
    const filler = Array.from({ length: CAP - 3 }, (_, i) => change(0x1000 + i));
    const capped: LandedRead = {
      ...held,
      entries: [alone, ...filler, upper, lower],
      older: { token: "", at: "" },
    };
    expect(capped.entries).toHaveLength(CAP);
    const offered = revertOffers(capped, params(upper));
    expect(offered.kind === "offers" && offered.offers.map((offer) => offer.words)).toEqual([
      "Revert this change",
    ]);
  });

  it("a commit from outside Reef offers the commit", () => {
    expect(revertOffers(held, params(outside))).toEqual({
      kind: "offers",
      destination: "main",
      head: alone.commitId,
      offers: [{ words: "Revert this commit", commits: [outside.commitId] }],
    });
  });

  it("nothing at a past point", () => {
    expect(revertOffers(held, params(alone, { at: "b".repeat(128) }))).toEqual({ kind: "at" });
  });

  it("nothing without a local destination bookmark", () => {
    const bare = {
      ...held,
      label: "trunk",
      entries: held.entries.map((e) => ({ ...e, bookmarks: [] })),
    };
    expect(revertOffers(bare, params(alone))).toEqual({ kind: "no-bookmark" });
    expect(revertOffers(held, params(alone, { dest: "main@origin" }))).toEqual({
      kind: "no-bookmark",
    });
  });

  it("a named destination is the bookmark the page reads", () => {
    const release = {
      ...held,
      label: "release",
      entries: [{ ...alone, bookmarks: ["release"] }, ...held.entries.slice(1)],
    };
    const offered = revertOffers(release, params(alone, { dest: "release" }));
    expect(offered.kind === "offers" && offered.destination).toBe("release");
  });

  it("nothing for a change the page does not hold", () => {
    expect(revertOffers(held, { ...params(alone), change: "d".repeat(32) })).toEqual({
      kind: "none",
    });
  });
});

describe("revertRequest", () => {
  it("is a person's proposal at the head the page read", () => {
    const presence = { credentialId: new Uint8Array([1]) };
    expect(
      revertRequest(
        { repoId: REPO, destination: "main", head: "a".repeat(40), commits: ["b", "c"] },
        presence,
      ),
    ).toEqual({
      repo: REPO,
      destination: "main",
      expectedDestinationCommit: "a".repeat(40),
      commits: ["b", "c"],
      propose: true,
      actor: TransitionActor.HUMAN,
      presence,
    });
  });
});

describe("conflictedPaths", () => {
  it("names the paths and how many more", () => {
    const error = {
      reason: "REVERT_CONFLICTED",
      metadata: { paths: "a,b.txt\nc.txt", path_count: "23" },
    };
    expect(conflictedPaths(error as never)).toEqual({ paths: ["a,b.txt", "c.txt"], more: 21 });
  });
});
