// The Map page in a real browser against a real daemon (R3.36): two
// workspaces on one file, the pair "Same files" names, the mark on the file,
// the detail's workspaces, and the pair gone once one of them stops changing
// the file, without a reload.
import { unlink } from "node:fs/promises";
import { join } from "node:path";
import { expect, noSidewaysScroll, test } from "./reef";

test("the map names two workspaces on one file, and the pair leaves with the file", async ({
  page,
  reef,
}) => {
  const [a, b] = reef.workspaces;
  if (!a || !b) throw new Error("setup made two workspaces");
  await reef.edit(a, { "shared.txt": "a\n", "only-a.txt": "a\n" });
  await reef.edit(b, { "shared.txt": "b\n" });

  const session = await reef.session();
  await page.setViewportSize({ width: 1280, height: 900 });
  await page.goto(session.sessionUrl);
  await page.goto(`${session.url}repos/${reef.repo}/map`);

  const pairs = page.getByRole("region", { name: "Same files" });
  await expect(pairs).toBeVisible();
  await expect(pairs).toContainText(a.id.slice(0, 8));
  await expect(pairs).toContainText(b.id.slice(0, 8));
  await expect(pairs).toContainText("shared.txt");

  const map = page.getByRole("table", { name: "Map" });
  const shared = map.getByRole("row").filter({ hasText: "shared.txt" });
  await expect(shared).toHaveCount(1);
  await expect(map.getByRole("row").filter({ hasText: "only-a.txt" })).toHaveCount(1);
  await expect(shared.getByText("same files")).toHaveCount(1);

  await shared.getByRole("link", { name: "shared.txt" }).click();
  const detail = page.getByRole("complementary", { name: "Selection" });
  await expect(detail).toContainText("Workspaces here");
  await expect(detail).toContainText(a.id.slice(0, 8));
  await expect(detail).toContainText(b.id.slice(0, 8));

  await noSidewaysScroll(page, "map");

  // b's change no longer changes shared.txt: no pair, with no reload.
  await unlink(join(b.path, "shared.txt"));
  await reef.reef(["ws", "snapshot", b.id]);
  await expect(pairs).toHaveCount(0);
});
