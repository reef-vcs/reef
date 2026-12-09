// R3.36 test 17: the Map page's parameters, apart from the page.
import { describe, expect, it } from "vitest";
import { mapHref, mapParams } from "./map-route";

const REPO = "a3dda866c7e8f343";

describe("mapParams", () => {
  it("reads the focus as a directory ending in `/`, empty at the root", () => {
    expect(mapParams(REPO, "?path=/").path).toBe("");
    expect(mapParams(REPO, "?path=/src").path).toBe("src/");
    expect(mapParams(REPO, "?path=src").path).toBe("src/");
    expect(mapParams(REPO, "?path=src/").path).toBe("src/");
    expect(mapParams(REPO, "").path).toBe("");
  });

  it("keeps the selection and the repository", () => {
    expect(mapParams(REPO, "?path=src/&sel=src/a.rs")).toEqual({
      repo: REPO,
      path: "src/",
      sel: "src/a.rs",
    });
    expect(mapHref({ repo: REPO, path: "src/", sel: "src/a.rs" })).toBe(
      `/repos/${REPO}/map?path=src%2F&sel=src%2Fa.rs`,
    );
  });
});
