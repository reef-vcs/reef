// Screenshots of the history views for a reviewer to look at (R3.47): the
// landed history, the activity pane's Undo and the landed pane's Revert in
// each state, at 1280 and 375 px, light and dark. It asserts little and is
// not part of CI's pass.
import type { Page } from "@playwright/test";
import { addPasskey, Authenticator, webAuthn } from "./passkey";
import { describe, land, landPolicy, policy, proposedChange } from "./history";
import { expect, noSidewaysScroll, test } from "./reef";

test.skip(
  ({ browserName }) => browserName !== "chromium" || !process.env.REEF_SCREENS,
  "screenshots on request: REEF_SCREENS=1 just web-e2e --project=chromium history-screens.spec.ts",
);

test.use({ policy: { text: policy } });

const SIZES = [
  { name: "1280", width: 1280, height: 800 },
  { name: "375", width: 375, height: 812 },
];
const SCHEMES = ["light", "dark"] as const;
const DIR = "test-results/r347-screens";

/** `name` at each size and scheme, whole page; at 375 nothing scrolls sideways. */
async function shoot(page: Page, name: string) {
  for (const size of SIZES) {
    await page.setViewportSize({ width: size.width, height: size.height });
    if (size.width < 600) await noSidewaysScroll(page, name);
    for (const scheme of SCHEMES) {
      await page.emulateMedia({ colorScheme: scheme });
      await page.screenshot({
        path: `${DIR}/${name}-${size.name}-${scheme}.png`,
        fullPage: true,
        animations: "disabled",
      });
    }
  }
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.emulateMedia({ colorScheme: "light" });
}

test("the history views' screens", async ({ page, reef }) => {
  test.setTimeout(300_000);
  await land(reef, "parse", "config.txt", "Parse the config");
  const second = await land(reef, "retry", "fetch.txt", "Retry the fetch");
  const third = await land(reef, "cache", "cache.txt", "Explain the cache");
  const session = await reef.session();
  const { url } = session;
  const cdp = await webAuthn(page);
  await Authenticator.add(cdp);
  await page.goto(session.sessionUrl);
  await expect.poll(() => new URL(page.url()).hash).toBe("");
  const landed = `${url}repos/${reef.repo}/landed`;
  const pane = page.getByRole("complementary", { name: "Selection" });

  await page.goto(landed);
  await expect(page.getByRole("link", { name: "Explain the cache" })).toBeVisible();
  await shoot(page, "landed");

  await page.getByRole("link", { name: "Retry the fetch" }).click();
  await expect(pane.getByRole("region", { name: "Revert" })).toBeVisible();
  await shoot(page, "landed-selected");

  await page.goto(`${landed}?at=${second.operation_id}`);
  await expect(page.getByText("Viewing the past")).toBeVisible();
  await shoot(page, "landed-at");

  // An id no operation has; all zeros would name the root operation.
  await page.goto(`${landed}?at=ffffffffffffffff`);
  await expect(page.getByRole("alert")).toBeVisible();
  await shoot(page, "landed-error");

  const other = await reef.registerAnother("other");
  // A repository's git refs reach jj with its first workspace.
  await reef.workspace("other", other);
  await page.goto(`${url}repos/${other}/landed`);
  await expect(page.getByText(/^Nothing has landed through Reef/)).toBeVisible();
  await shoot(page, "landed-outside-only");

  const [ws] = reef.workspaces;
  if (!ws) throw new Error("setup made no workspace");
  const d1 = await describe(reef, ws.id, "first words");
  const undo = page.getByRole("region", { name: "Undo" });
  const activity = (op: string) => `${url}repos/${reef.repo}/activity?op=${op}`;
  await page.goto(activity(d1));
  await expect(undo.getByRole("link", { name: "Add a passkey" })).toBeVisible();
  await shoot(page, "undo-no-passkey");

  await page.goto(`${url}passkeys`);
  const card = await addPasskey(page, reef.identity, "Virtual Touch ID");
  await page.goto(activity(d1));
  const button = undo.getByRole("button", { name: "Undo with a passkey" });
  await expect(button).toBeVisible();
  await shoot(page, "undo-ready");

  await button.click();
  await expect(undo.getByRole("status")).toHaveText(/^Undone\./);
  await shoot(page, "undo-done");

  const d2 = await describe(reef, ws.id, "second words");
  await describe(reef, ws.id, "third words");
  await page.goto(activity(d2));
  await button.click();
  await expect(undo.getByText(/^Later operations changed what it did/)).toBeVisible();
  await shoot(page, "undo-superseded");

  await page.goto(activity(third.operation_id));
  await expect(undo.getByText(/^Not undone from here/)).toBeVisible();
  await shoot(page, "undo-landing");

  // A revert lands only on a touch of a passkey main pins (S-354).
  await page.goto(`${url}passkeys`);
  await card.getByRole("button", { name: "Confirm a passkey to pin" }).click();
  const pins = (await card.locator("pre").textContent()) ?? "";
  await landPolicy(reef, `${policy(reef.identity)}\n${pins}`);

  const revert = page.getByRole("region", { name: "Revert" });
  await page.goto(landed);
  await page.getByRole("link", { name: "Retry the fetch" }).click();
  const revertButton = revert.getByRole("button", { name: "Revert this change" });
  await expect(revertButton).toBeVisible();
  await shoot(page, "revert-ready");

  await revertButton.click();
  await expect(revert.getByRole("status")).toHaveText(/^Proposed/);
  await shoot(page, "revert-done");

  const link = revert.getByRole("link", { name: 'Revert "Retry the fetch"' });
  await proposedChange(link);
  await link.click();
  await expect(page.getByText('Revert "Retry the fetch"').first()).toBeVisible();
  await shoot(page, "revert-proposal");

  await page.getByRole("button", { name: /^Accept/ }).click();
  await expect(page.getByRole("status")).toHaveText(/^Signed off and (queued to land|landed)/);
  await page.goto(landed);
  await expect(page.locator(".landed-list .inbox-row .name-link").first()).toHaveText(
    'Revert "Retry the fetch"',
  );
  await shoot(page, "revert-landed");

  await land(reef, "one", "same.txt", "One");
  await land(reef, "two", "same.txt", "Two");
  await page.goto(landed);
  await page.getByRole("link", { name: "One", exact: true }).click();
  await revertButton.click();
  await expect(revert.getByText(/^It no longer reverts cleanly/)).toBeVisible();
  await shoot(page, "revert-conflicted");
});
