// The Audit page in a real browser against a real daemon (R3.37): a landed
// change's file shows the lines it wrote, and the selected change's card
// shows the landing that put it on main.
import { expect, test } from "./reef";

const policy = (identity: string) => `version = 1

[owners]
identities = ["${identity}"]

[landing]
checks = "proposal"
`;

test.use({ policy: { text: policy } });

test("the audit page names the change behind a landed line", async ({ page, reef }) => {
  const [ws] = reef.workspaces;
  if (!ws) throw new Error("setup made no workspace");
  await reef.edit(ws, { "lib.py": "def parse(x):\n    return x.strip()\n" });
  await reef.reef(["describe", "--workspace", ws.id, "-m", "strip the input"]);
  const described = ((await reef.reef(["ws", "snapshot", ws.id])) as { commit_id: string })
    .commit_id;
  await reef.reef(["propose", described, "--repo", reef.repo, "-m", "ready"]);
  expect(JSON.stringify(await reef.reef(["land", described, "--repo", reef.repo]))).toContain(
    "landed",
  );

  const session = await reef.session();
  await page.goto(session.sessionUrl);
  await page.goto(`${session.url}repos/${reef.repo}/audit?path=lib.py&rev=trunk()`);
  const lines = page.getByRole("table", { name: "Lines" });
  await expect(lines.getByText("strip the input")).toBeVisible();
  await expect(lines.getByText(/return x\.strip\(\)/)).toBeVisible();
  const card = page.locator(".audit-card");
  await expect(card.getByText("landed", { exact: false })).toBeVisible();
  await expect(card.getByText(/^main/)).toBeVisible();
});
