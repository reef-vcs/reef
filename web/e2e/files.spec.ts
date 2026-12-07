// The Files page in a real browser against a real daemon (R3.38): a
// change's tree at the head and at an earlier operation, the file's Audit
// link, and a symbol search over a tree the snapshots already indexed. The
// auto-index path is the in-memory test "indexes a tree its search finds
// unindexed, with progress, then searches again"; this fixture's tree is
// indexed, so it is not exercised here.
import { expect, noSidewaysScroll, test } from "./reef";

test("the files page browses a change's tree at an operation and searches it", async ({
  page,
  reef,
}) => {
  const [ws] = reef.workspaces;
  if (!ws) throw new Error("setup made no workspace");
  await reef.edit(ws, {
    "lib.py": "def parse(x):\n    return x\n",
    "big.txt": `${"x".repeat(99)}\n`.repeat(3_000),
  });
  const [first] = (await reef.reef(["op", "log", "--repo", reef.repo, "--limit", "1"])) as {
    id: string;
  }[];
  if (!first) throw new Error("the op log listed no operation");
  await reef.edit(ws, { "lib.py": "def parse(x):\n    return x.strip()\n" });

  const session = await reef.session();
  await page.goto(session.sessionUrl);
  const files = `${session.url}repos/${reef.repo}/files?rev=${ws.change}`;
  await page.goto(`${files}&path=lib.py`);
  const table = page.getByRole("table", { name: "File" });
  await expect(table.getByText("return x.strip()")).toBeVisible();
  await expect(page.locator(".files-file").getByRole("link", { name: "Audit" })).toHaveAttribute(
    "href",
    /\/audit\?path=lib\.py&rev=/,
  );

  await page.goto(`${files}&path=lib.py&at=${first.id}`);
  await expect(page.getByRole("status")).toContainText("Viewing the past");
  await expect(table.getByText("return x", { exact: true })).toBeVisible();
  await expect(table.getByText(/strip/)).toHaveCount(0);

  await page.goto(`${files}&path=big.txt`);
  const pane = page.locator(".files-code");
  const box = await pane.evaluate((element) => ({
    scroll: element.scrollHeight,
    view: element.clientHeight,
  }));
  expect(box.scroll).toBeGreaterThan(box.view);
  await expect(page.getByText(/Showing the first 256 KiB of 300000 bytes/)).toBeVisible();
  await noSidewaysScroll(page, "files");

  await page.goto(`${files}&symbol=pars`);
  const result = page.getByRole("link", { name: "parse", exact: true });
  await expect(result).toBeVisible({ timeout: 60_000 });
  await expect(result).toHaveAttribute("href", /path=lib\.py&line=1&symbol=pars$/);
});
