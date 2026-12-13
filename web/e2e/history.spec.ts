// The history views in a real browser against a real daemon (R3.47, #478):
// the landed history explained, live, scrubbed and switched, at a phone's
// width too; an undo from the activity feed with a passkey touch over the
// daemon's challenge, one assertion per undo; the pane's plan refusing later
// work and a landing before any touch (#480); and a revert of a landing from the landed
// history, landed through the gate (R3.47 PR 2), whose refusals cost no
// touch.
import { addPasskey, Authenticator, webAuthn } from "./passkey";
import { describe, land, landPolicy, policy, proposedChange } from "./history";
import { expect, noSidewaysScroll, test } from "./reef";

test.use({ policy: { text: policy } });

test("the landed history: explained, live, scrubbed", async ({ page, reef }) => {
  const first = await land(reef, "parse", "config.txt", "Parse the config");
  const session = await reef.session();
  const { url } = session;
  await page.goto(session.sessionUrl);
  await page.goto(`${url}repos/${reef.repo}/landed`);
  const list = page.locator(".landed-list");
  await expect(list.getByRole("link", { name: "Parse the config" })).toBeVisible();
  await expect(list).toContainText("agent@e2e");
  await expect(list).toContainText("m-1");
  await expect(list.getByText("1 commit landed outside Reef")).toBeVisible();

  await land(reef, "retry", "fetch.txt", "Retry the fetch");
  await expect(list.locator(".inbox-row .name-link").first()).toHaveText("Retry the fetch");

  await list.getByRole("link", { name: "Parse the config" }).click();
  const pane = page.getByRole("complementary", { name: "Selection" });
  await expect(pane.getByText("R3.47")).toBeVisible();
  await expect(pane.getByText(/^main/)).toBeVisible();
  await expect(pane.getByRole("region", { name: "Revert" })).toBeVisible();

  await page.goto(`${url}repos/${reef.repo}/landed?at=${first.operation_id}`);
  await expect(page.getByText("Viewing the past")).toBeVisible();
  await expect(list.getByRole("link", { name: "Parse the config" })).toBeVisible();
  await expect(list.getByRole("link", { name: "Retry the fetch" })).toHaveCount(0);
  const views = page.getByRole("navigation", { name: "History views" });
  await views.getByRole("link", { name: "Operations" }).click();
  await expect(page).toHaveURL(new RegExp(`/activity\\?at=${first.operation_id}$`));
  await views.getByRole("link", { name: "Landed" }).click();
  await expect(page).toHaveURL(new RegExp(`/landed\\?at=${first.operation_id}$`));

  await page.setViewportSize({ width: 375, height: 812 });
  await page.reload();
  await expect(list.getByRole("link", { name: "Parse the config" })).toBeVisible();
  await noSidewaysScroll(page, "the landed history");
  for (const link of await views.getByRole("link").all()) {
    expect((await link.boundingBox())?.height ?? 0).toBeGreaterThanOrEqual(44);
  }
});

test("undo from the activity feed with a passkey", async ({ page, reef, browserName }) => {
  test.skip(
    browserName !== "chromium",
    "passkeys need a virtual authenticator, which only Chromium's CDP WebAuthn domain gives Playwright",
  );
  const [ws] = reef.workspaces;
  if (!ws) throw new Error("setup made no workspace");
  const d1 = await describe(reef, ws.id, "first words");
  const session = await reef.session();
  const { url } = session;
  const cdp = await webAuthn(page);
  const passkey = await Authenticator.add(cdp);
  await page.goto(session.sessionUrl);
  await expect.poll(() => new URL(page.url()).hash).toBe("");

  const undo = page.getByRole("region", { name: "Undo" });
  const button = undo.getByRole("button", { name: "Undo with a passkey" });
  await page.goto(`${url}repos/${reef.repo}/activity?op=${d1}`);
  await expect(undo.getByText(/takes a touch of one of your passkeys/)).toBeVisible();
  await expect(button).toHaveCount(0);

  await page.goto(`${url}passkeys`);
  await addPasskey(page, reef.identity, "Virtual Touch ID");
  await page.goto(`${url}repos/${reef.repo}/activity?op=${d1}`);
  // One assertion for one undo: the count rises by one, and the daemon's
  // challenge is what the passkey signed (#478).
  const before = await passkey.signCount();
  await button.click();
  await expect(undo.getByRole("status")).toHaveText(/^Undone\./);
  expect(await passkey.signCount()).toBe(before + 1);
  const [newest] = (await reef.reef(["op", "log", "--repo", reef.repo, "--limit", "1"])) as {
    id: string;
    kind: string;
    web_session?: string;
  }[];
  expect(newest?.kind).toBe("undo");
  expect(newest?.web_session).toMatch(/^[0-9a-f]{16}$/);

  // Redo it in a terminal, then undo it again from the page: a new start is
  // a new challenge, so the same operation undoes twice. The undo is a
  // person's, so the terminal declares one (R3.26).
  await reef.reef(["undo", newest?.id ?? "", "--repo", reef.repo, "--actor", "human"]);
  expect(await passkey.signCount()).toBe(before + 1);
  await page.goto(`${url}repos/${reef.repo}/activity?op=${d1}`);
  await button.click();
  await expect(undo.getByRole("status")).toHaveText(/^Undone\./);
  expect(await passkey.signCount()).toBe(before + 2);

  const d2 = await describe(reef, ws.id, "second words");
  const d3 = await describe(reef, ws.id, "third words");
  await page.goto(`${url}repos/${reef.repo}/activity?op=${d2}`);
  // The plan names the later work before any touch (#480).
  await expect(undo.getByText(/^Later operations changed what it did\./)).toBeVisible();
  await expect(undo.locator(`a[href*="op=${d3}"]`)).toBeVisible();
  await expect(button).toHaveCount(0);
  expect(await passkey.signCount()).toBe(before + 2);

  const landed = await land(reef, "landed", "landed.txt", "Land a change");
  await page.goto(`${url}repos/${reef.repo}/activity?op=${landed.operation_id}`);
  await expect(undo.getByText(/^Not undone from here/)).toBeVisible();
  await expect(button).toHaveCount(0);
});

test("the feed says why before it offers Undo", async ({ page, reef, browserName }) => {
  test.skip(
    browserName !== "chromium",
    "passkeys need a virtual authenticator, which only Chromium's CDP WebAuthn domain gives Playwright",
  );
  const session = await reef.session();
  const { url } = session;
  const cdp = await webAuthn(page);
  const passkey = await Authenticator.add(cdp);
  await page.goto(session.sessionUrl);
  await expect.poll(() => new URL(page.url()).hash).toBe("");
  await page.goto(`${url}passkeys`);
  await addPasskey(page, reef.identity, "Virtual Touch ID");

  // The describe that made the commit main holds (#480): the plan refuses
  // it, and no touch is spent learning that.
  const landed = await land(reef, "plan", "config.txt", "Parse the config");
  expect(landed.operation_id).toMatch(/^[0-9a-f]{128}$/);
  const workspace = reef.workspaces[reef.workspaces.length - 1];
  if (!workspace) throw new Error("the landing made no workspace");
  const operations = (await reef.reef([
    "op",
    "log",
    "--repo",
    reef.repo,
    "--kind",
    "describe",
    "--workspace",
    workspace.id,
    "-o",
    "json",
  ])) as { id: string; kind: string; workspace_id?: string }[];
  const described = operations.find(
    (operation) => operation.kind === "describe" && operation.workspace_id === workspace.id,
  );
  if (!described) throw new Error("the workspace's describe is not in the log");
  const touches = await passkey.signCount();

  const undo = page.getByRole("region", { name: "Undo" });
  await page.goto(`${url}repos/${reef.repo}/activity?op=${described.id}`);
  await expect(
    undo.getByText(/^Not undone from here: It would take back what landed on main/),
  ).toBeVisible();
  await expect(undo.getByRole("button", { name: "Undo with a passkey" })).toHaveCount(0);
  expect(await passkey.signCount()).toBe(touches);
});

test("land a revert from the landed history", async ({ page, reef, browserName }) => {
  test.skip(
    browserName !== "chromium",
    "passkeys need a virtual authenticator, which only Chromium's CDP WebAuthn domain gives Playwright",
  );
  const session = await reef.session();
  const { url } = session;
  const cdp = await webAuthn(page);
  const passkey = await Authenticator.add(cdp);
  await page.goto(session.sessionUrl);
  await expect.poll(() => new URL(page.url()).hash).toBe("");
  await page.goto(`${url}passkeys`);
  const card = await addPasskey(page, reef.identity, "Virtual Touch ID");
  // A revert lands only on a touch of a passkey main pins (S-354).
  await card.getByRole("button", { name: "Confirm a passkey to pin" }).click();
  const pins = (await card.locator("pre").textContent()) ?? "";
  await landPolicy(reef, `${policy(reef.identity)}\n${pins}`);
  await land(reef, "parse", "config.txt", "Parse the config");
  await land(reef, "retry", "fetch.txt", "Retry the fetch");

  const list = page.locator(".landed-list");
  const revert = page.getByRole("region", { name: "Revert" });
  await page.goto(`${url}repos/${reef.repo}/landed`);
  await list.getByRole("link", { name: "Parse the config" }).click();
  await revert.getByRole("button", { name: "Revert this change" }).click();
  await expect(revert.getByRole("status")).toHaveText(/^Proposed Revert "Parse the config"/);
  const link = revert.getByRole("link", { name: 'Revert "Parse the config"' });
  const hex = await proposedChange(link);

  await link.click();
  await expect(page).toHaveURL(new RegExp(`/proposals/${hex}$`));
  await expect(page.getByText('Revert "Parse the config"').first()).toBeVisible();
  await expect(page.getByText("config.txt").first()).toBeVisible();
  await page.getByRole("button", { name: /^Accept/ }).click();
  await expect(page.getByRole("status")).toHaveText(/^Signed off and (queued to land|landed)/);
  await page.goBack();
  await expect(list.locator(".inbox-row .name-link").first()).toHaveText(
    'Revert "Parse the config"',
  );

  await land(reef, "one", "same.txt", "One");
  await land(reef, "two", "same.txt", "Two");
  await list.getByRole("link", { name: "One", exact: true }).click();
  // StartRevert answers the conflict before the prompt, so no touch is
  // spent (#478).
  const touches = await passkey.signCount();
  await revert.getByRole("button", { name: "Revert this change" }).click();
  await expect(revert.getByText(/^It no longer reverts cleanly on main/)).toBeVisible();
  await expect(revert.getByText("same.txt")).toBeVisible();
  expect(await passkey.signCount()).toBe(touches);

  await page.setViewportSize({ width: 375, height: 812 });
  await list.getByRole("link", { name: "Parse the config", exact: true }).click();
  await page.reload();
  const button = revert.getByRole("button", { name: "Revert this change" });
  await expect(button).toBeVisible();
  await noSidewaysScroll(page, "the landed pane's revert");
  expect((await button.boundingBox())?.height ?? 0).toBeGreaterThanOrEqual(44);
});
