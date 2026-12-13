import { describe, expect, it } from "vitest";
import { target } from "./push-target";

describe("a notification's target", () => {
  const origin = "https://mac.example:7470";
  it("opens a page of this origin", () => {
    expect(target("/repos/a3dda866/items/proposal:abc", origin)).toBe(
      "https://mac.example:7470/repos/a3dda866/items/proposal:abc",
    );
  });
  it("opens the start page for another origin", () => {
    expect(target("https://evil.example/steal", origin)).toBe(`${origin}/`);
    expect(target("//evil.example/steal", origin)).toBe(`${origin}/`);
  });
  it("opens the start page for nothing", () => {
    expect(target(undefined, origin)).toBe(`${origin}/`);
    expect(target(7, origin)).toBe(`${origin}/`);
    expect(target("http://[", origin)).toBe(`${origin}/`);
  });
});
