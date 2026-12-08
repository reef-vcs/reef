// The landing pipeline (R3.34) against a real daemon and a real repository:
// two agents' changes wait ten minutes for a batch, a person's change forms
// it at once, a failed head bisects, the culprit returns and the rest land.
// The page is opened once and never reloaded until the phone's width.
import type { Page } from "@playwright/test";
import { expect, noSidewaysScroll, test, type Reef, type Workspace } from "./reef";

const AGENT = "claude@e2e";

const policy = (identity: string) => `version = 1

[owners]
identities = ["${identity}"]

[attestors.mine]
identities = ["${identity}"]
actors = ["human", "agent", "executor"]
self = "allow"

[[require]]
name = "tests"
kinds = ["test"]
attestors = ["mine"]

[landing]
checks = "batch"
batch_max = 8
batch_wait = "10m"
`;

test.use({ policy: { text: policy } });

const REVERSE = "zyxwvutsrqponmlk";
const HEX = "0123456789abcdef";

/** A change id as the URL spells it, from `reef ws create`'s reverse hex. */
function hexOf(reverse: string): string {
  let out = "";
  for (const character of reverse) {
    const index = REVERSE.indexOf(character);
    out += index < 0 ? character : (HEX[index] ?? character);
  }
  return out;
}

const region = (page: Page, name: string) =>
  page.getByRole("region", { name: new RegExp(`^${name}`) });
const row = (page: Page, regionName: string, text: string) =>
  region(page, regionName).locator(".pipeline-row").filter({ hasText: text }).first();

/**
 * A workspace's change, described, with passing evidence on its tree, then
 * proposed. Evidence first: a proposal with none has the automatic service
 * ask executors for it, and a land that finds that job still open waits.
 */
async function ready(
  reef: Reef,
  ws: Workspace,
  file: string,
  description: string,
  actor: "agent" | "human",
) {
  await reef.edit(ws, { [file]: `${description}\n` });
  await reef.reef(["describe", "--workspace", ws.id, "-m", description], { agent: AGENT });
  // A machine check, not a person's pass: since #477 a human's pass binds to
  // the diff of the commit it was given on, and a batch's tested tree has no
  // link, so a human `test` pass never counts there. The attestor set admits
  // agents.
  await reef.reef(
    [
      "evidence",
      "add",
      "--kind",
      "test",
      "--result",
      "pass",
      "--actor",
      "agent",
      "--workspace",
      ws.id,
    ],
    { agent: AGENT },
  );
  await reef.reef(["propose", "@", "--workspace", ws.id, "-m", "ready", "--actor", actor], {
    agent: AGENT,
  });
}

async function land(reef: Reef, ws: Workspace, actor: "agent" | "human") {
  const landed = (await reef.reef(
    ["land", "@", "--workspace", ws.id, "--no-wait", "--actor", actor],
    { agent: AGENT },
  )) as { id?: string };
  return landed.id ?? "";
}

/** The open batch's trial at `prefix`, once it has one. */
async function trialCommit(reef: Reef, prefix: number): Promise<string> {
  let commit = "";
  await expect
    .poll(
      async () => {
        const listed = (await reef.reef(["landing", "batches", "--open", "--repo", reef.repo])) as
          { id: string }[] | { batches: { id: string }[] };
        const batches = Array.isArray(listed) ? listed : listed.batches;
        for (const batch of batches) {
          const one = (await reef.reef(["landing", "batch", batch.id, "--repo", reef.repo])) as {
            trials?: { prefix: number; commit_id?: string; result?: string | null }[];
          };
          const trial = (one.trials ?? []).find(
            (candidate) => candidate.prefix === prefix && !candidate.result,
          );
          if (trial?.commit_id) {
            commit = trial.commit_id;
            return commit;
          }
        }
        return "";
      },
      { timeout: 30_000 },
    )
    .not.toBe("");
  return commit;
}

test("the landing pipeline: queued, batched, testing, bisecting, landed", async ({
  page,
  reef,
}) => {
  const session = await reef.session();
  const [a, b] = reef.workspaces;
  if (!a || !b) throw new Error("setup made two workspaces");
  const c = await reef.workspace("pipeline");
  // The session hand-off once, then the page, which is not reloaded until the
  // phone's width.
  await page.goto(session.sessionUrl);
  await page.goto(`${session.url}repos/${reef.repo}/landing`);

  await test.step("queued, live", async () => {
    const flight = region(page, "In flight");
    const queued = region(page, "Queued");
    await expect(flight.getByText("No batch is landing.")).toBeVisible();
    await ready(reef, a, "a.txt", "A: the first change", "agent");
    await ready(reef, b, "b.txt", "B: the second change", "agent");
    const aId = await land(reef, a, "agent");
    const bId = await land(reef, b, "agent");
    await expect(queued.getByRole("link", { name: "A: the first change" })).toBeVisible({
      timeout: 30_000,
    });
    await expect(queued.getByRole("link", { name: "B: the second change" })).toBeVisible();
    const links = await queued.getByRole("link", { name: /^[AB]: the/ }).all();
    expect(await Promise.all(links.map((link) => link.textContent()))).toEqual([
      "A: the first change",
      "B: the second change",
    ]);
    await expect(queued.getByRole("heading", { name: /^Queued/ })).toContainText("(2)");
    await expect(queued.getByText("queued").first()).toBeVisible();
    await expect(queued.getByText("claude@e2e").first()).toBeVisible();
    await expect(flight.getByText("No batch is landing.")).toBeVisible();

    const ordered = (await reef.reef(["landing", "list", "--queue", "--repo", reef.repo])) as {
      id: string;
    }[];
    expect(ordered.map((one) => one.id)).toEqual([aId, bId]);
  });

  await test.step("a person's change forms the batch at once, first", async () => {
    const flight = region(page, "In flight");
    const queued = region(page, "Queued");
    await ready(reef, c, "c.txt", "C: a person's change", "human");
    await land(reef, c, "human");
    await expect(flight.getByText("Testing prefix 3 of 3")).toBeVisible({ timeout: 30_000 });
    await expect(flight.getByText("testing").first()).toBeVisible();
    const links = await flight.locator("a.name-link").all();
    expect(await Promise.all(links.map((link) => link.textContent()))).toEqual([
      "C: a person's change",
      "A: the first change",
      "B: the second change",
    ]);
    await expect(row(page, "In flight", "C: a person's change")).toContainText("a person waits");
    await expect(flight.getByText("test: waiting for an executor")).toBeVisible({
      timeout: 30_000,
    });
    await expect(queued.getByText("Nothing is queued.")).toBeVisible();
  });

  await test.step("bisecting", async () => {
    const flight = region(page, "In flight");
    const three = await trialCommit(reef, 3);
    await reef.reef(
      [
        "evidence",
        "add",
        "--kind",
        "test",
        "--result",
        "fail",
        "--actor",
        "human",
        "--repo",
        reef.repo,
        "-r",
        three,
      ],
      { agent: AGENT },
    );
    await expect(flight.getByText("bisecting")).toBeVisible({ timeout: 30_000 });
    await expect(flight.getByText("prefix 3 of 3 failed (test)")).toBeVisible();
    await expect(flight.getByText("Testing prefix 2 of 3")).toBeVisible({ timeout: 30_000 });
    // The bisect tries the midpoint, prefix 1, first; C's own evidence passes
    // it, so C is at or below the highest passed prefix.
    await expect(row(page, "In flight", "C: a person's change")).toContainText("passed");
    await expect(row(page, "In flight", "A: the first change")).toContainText("testing");
    await expect(row(page, "In flight", "B: the second change")).toContainText("batched");
  });

  await test.step("split", async () => {
    const flight = region(page, "In flight");
    const recent = region(page, "Recent");
    const two = await trialCommit(reef, 2);
    await reef.reef(
      [
        "evidence",
        "add",
        "--kind",
        "test",
        "--result",
        "fail",
        "--actor",
        "human",
        "--repo",
        reef.repo,
        "-r",
        two,
      ],
      { agent: AGENT },
    );
    const split = recent.locator(".pipeline-batch").filter({ hasText: "split" }).first();
    await expect(split).toBeVisible({ timeout: 30_000 });
    await expect(split.getByText("split")).toBeVisible();
    await expect(row(page, "Recent", "C: a person's change")).toContainText("landed");
    await expect(row(page, "Recent", "A: the first change")).toContainText("failed checks");
    await expect(row(page, "Recent", "B: the second change")).toContainText("requeued");
    const aLink = split.getByRole("link", { name: "A: the first change" });
    expect(await aLink.getAttribute("href")).toBe(
      `/repos/${reef.repo}/proposals/${hexOf(a.change)}`,
    );
    await expect(flight.getByText("Testing prefix 1 of 1")).toBeVisible({ timeout: 30_000 });
    await expect(flight.locator("a.name-link")).toHaveCount(1);
    await expect(flight.locator("a.name-link").first()).toHaveText("B: the second change");
  });

  await test.step("landed", async () => {
    const flight = region(page, "In flight");
    const queued = region(page, "Queued");
    const recent = region(page, "Recent");
    const one = await trialCommit(reef, 1);
    await reef.reef(
      [
        "evidence",
        "add",
        "--kind",
        "test",
        "--result",
        "pass",
        "--actor",
        "agent",
        "--repo",
        reef.repo,
        "-r",
        one,
      ],
      { agent: AGENT },
    );
    await expect(flight.getByText("No batch is landing.")).toBeVisible({ timeout: 30_000 });
    await expect(queued.getByText("Nothing is queued.")).toBeVisible();
    const first = recent.locator(".pipeline-batch").first();
    await expect(first.getByText("landed").first()).toBeVisible({ timeout: 30_000 });
    await expect(row(page, "Recent", "B: the second change")).toContainText("landed");
  });

  await test.step("at a phone's width", async () => {
    await page.setViewportSize({ width: 375, height: 812 });
    await page.reload();
    await noSidewaysScroll(page, "the landing page");
    const tabs = page.getByRole("navigation", { name: "Repository" }).getByRole("link");
    await expect(tabs.nth(1)).toHaveText("Landing");
    await expect(tabs.nth(1)).toBeInViewport({ ratio: 1 });
    const recent = region(page, "Recent");
    await expect(recent.locator("details")).not.toHaveAttribute("open");
    await recent.locator("summary").click();
    await expect(recent.locator(".pipeline-batch").first()).toBeVisible();
    const rows = page.locator(".pipeline-row");
    const count = await rows.count();
    expect(count).toBeGreaterThan(0);
    for (let index = 0; index < count; index++) {
      const box = await rows.nth(index).locator("a.name-link").boundingBox();
      expect(box?.height ?? 0, `row ${String(index)}`).toBeGreaterThanOrEqual(44);
    }
  });
});
