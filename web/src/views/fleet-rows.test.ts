// #639: store-missing covers a store with no build and one a create left
// out because the tree blocks its mount.
import { describe, expect, it } from "vitest";
import { Attention } from "../gen/reef/api/v1/workspaces_pb";
import { ATTENTION_MEANINGS } from "./fleet-rows";

describe("attention meanings", () => {
  it("says a missing store is not mounted", () => {
    expect(ATTENTION_MEANINGS[Attention.STORE_MISSING]).toBe(
      "a shared store it declares is not mounted",
    );
  });
});
