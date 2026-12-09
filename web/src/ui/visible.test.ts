// R3.38 test 8: what a reader cannot see drawn as markers (S-361).
import { describe, expect, it } from "vitest";
import { hasHidden, parts, visibleText } from "./visible";

describe("visible", () => {
  it("splits text into runs and hidden characters, keeping tab", () => {
    expect(parts("a\u202eb\tc")).toEqual(["a", { hidden: "U+202E" }, "b\tc"]);
    expect(parts("plain")).toEqual(["plain"]);
    expect(parts("")).toEqual([]);
  });

  it("draws the same text as one string for a title, with markers and no markup", () => {
    expect(visibleText("a\u202eb")).toBe("a⟨U+202E⟩b");
    expect(visibleText("plain")).toBe("plain");
    expect(visibleText("a\tb")).toBe("a\tb");
    expect(visibleText("")).toBe("");
  });

  it("marks controls and format characters and the line separators, not tab or a no-break space", () => {
    expect(parts("x\u200by")).toEqual(["x", { hidden: "U+200B" }, "y"]);
    expect(parts("x\ufeffy")).toEqual(["x", { hidden: "U+FEFF" }, "y"]);
    expect(parts("x\u2028y")).toEqual(["x", { hidden: "U+2028" }, "y"]);
    expect(parts("x\u0000y")).toEqual(["x", { hidden: "U+0000" }, "y"]);
    expect(parts("x\u001by")).toEqual(["x", { hidden: "U+001B" }, "y"]);
    expect(hasHidden("\u200b")).toBe(true);
    expect(hasHidden("\t")).toBe(false);
    expect(hasHidden("a\tb")).toBe(false);
    expect(hasHidden("\u00a0")).toBe(false);
  });
});
