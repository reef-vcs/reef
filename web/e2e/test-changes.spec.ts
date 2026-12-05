// A change that edits its own tests, on the proposal page (R3.23): the
// assertion it removes and the skip and focus it adds are called out above
// the files, the destination policy's own test path is named, and every
// view fits at a phone's width, light and dark, with a screenshot for a
// person to look at.
import type { Page } from "@playwright/test";
import { expect, noSidewaysScroll, test, type Reef } from "./reef";

const policy = (identity: string) =>
  `version = 1\n\n[owners]\nidentities = ["${identity}"]\n\n[landing]\nchecks = "proposal"\n\n[[independent_tests]]\nname = "checks"\ncode = ["*.rs"]\ntests = ["*.check"]\n`;
test.use({ policy: { text: policy } });

async function openProposal(page: Page, reef: Reef, change: string) {
  const session = await reef.session();
  await page.goto(session.sessionUrl);
  await page.goto(`${session.url}repos/${reef.repo}/proposals/${change}`);
}

const VIEWS = [
  ["light", 1280],
  ["light", 375],
  ["dark", 1280],
  ["dark", 375],
] as const;

test("a change's removed assertions and added skips are called out", async ({
  page,
  reef,
}, testInfo) => {
  const [ws] = reef.workspaces;
  if (!ws) throw new Error("setup made no workspace");
  await reef.edit(ws, {
    "test_lease.py": "assert lease.renewed == 1\nassert lease.ok\n",
    "lease.check": "check: the lease renews\n",
  });
  await reef.reef(["describe", "--workspace", ws.id, "-m", "Add lease tests"]);
  await reef.reef(["ws", "snapshot", ws.id]);

  // A new change on the first: it removes an assertion and adds a skip and
  // a focus.
  const moved = (await reef.reef(["ws", "move", ws.id, "--new-on", "@"])) as {
    change_id_reverse_hex: string;
  };
  await reef.edit(ws, {
    "test_lease.py": "assert lease.renewed == 1\n",
    "lease.check": "check: the lease renews and is ok\n",
    "lease.test.ts": 'it.skip("later", () => {});\nit.only("now", () => {});\n',
  });
  await reef.reef(["describe", "--workspace", ws.id, "-m", "Skip the lease check"]);
  const head = ((await reef.reef(["ws", "snapshot", ws.id])) as { commit_id: string }).commit_id;
  await reef.reef(["propose", head, "--repo", reef.repo, "-m", "ready"]);

  await openProposal(page, reef, moved.change_id_reverse_hex);
  await expect(page.getByRole("heading", { name: "Tests" })).toBeVisible();
  await expect(
    page.getByText(
      "3 test files changed (1 added, 2 changed): 1 assertion removed, 2 skips added, by pattern.",
      { exact: true },
    ),
  ).toBeVisible();
  const callout = page.getByRole("note", { name: "Removed assertions and skips" });
  await expect(callout).toContainText("test_lease.py:2");
  await expect(callout).toContainText("assert lease.ok");
  await expect(callout).toContainText("skip added");
  await expect(callout).toContainText("focus added: the tests around it stop running");
  const files = page.getByRole("list", { name: "Test files" });
  await expect(files).toContainText("lease.check");
  await expect(files).toContainText("named by the policy's checks");
  await expect(
    page.getByText("Test paths: Reef's conventions and the policy's checks at main."),
  ).toBeVisible();

  for (const [scheme, width] of VIEWS) {
    await page.emulateMedia({ colorScheme: scheme });
    await page.setViewportSize({ width, height: 900 });
    await noSidewaysScroll(page, `${scheme} ${String(width)}`);
    await page.getByRole("heading", { name: "Tests" }).scrollIntoViewIfNeeded();
    await page.screenshot({
      path: testInfo.outputPath(`tests-${scheme}-${String(width)}.png`),
      fullPage: true,
    });
  }
});
