// The conflict view (R3.35) at 1280 px and 375 px against a real daemon: the
// Conflicts tab's row, a blocked conflict's sides and files, a help request that arrives live, the
// page's go-ahead, its takeover and give-back, and the resolution it then
// reads at its last conflicted commit. Policy gives the conflict `ask` and
// two attempts, so it waits for a person first.
import { expect, noSidewaysScroll, test, type Reef } from "./reef";

const AGENT = "claude@e2e";

const policy = (identity: string) => `version = 1

[owners]
identities = ["${identity}"]

[conflicts]
tier = "ask"
attempts = 2
`;

test.use({ policy: { text: policy } });

/** B's assignment as the CLI prints it, once the daemon made it. */
async function assignment(reef: Reef, change: string): Promise<{ state?: string }> {
  try {
    const { assignment: row } = (await reef.reef(
      ["conflict", "assignment", change, "--repo", reef.repo],
      { quiet: true },
    )) as { assignment: { state?: string } };
    return row;
  } catch {
    // No assignment yet: the follower has not looked at the rebase.
    return {};
  }
}

test("the conflict view: sides, go-ahead, takeover, give-back, resolution", async ({
  page,
  reef,
}) => {
  const [a, b] = reef.workspaces;
  if (!a || !b) throw new Error("setup made two workspaces");
  await reef.edit(a, { "conflict.txt": "one\nfrom a\nthree\n" });
  await reef.edit(b, { "conflict.txt": "one\nfrom b\nthree\n" });
  await reef.reef(["describe", "--workspace", a.id, "-m", "A: change line two"], { agent: AGENT });
  await reef.reef(["describe", "--workspace", b.id, "-m", "B: change line two"], { agent: AGENT });
  await reef.reef(["rebase", "--workspace", b.id, "--onto", a.change, "--no-fetch"], {
    agent: AGENT,
  });
  await expect
    .poll(async () => (await assignment(reef, b.change)).state ?? "", { timeout: 30_000 })
    .toBe("blocked");

  const session = await reef.session();
  const conflictUrl = `${session.url}repos/${reef.repo}/conflicts/${b.change}`;
  await page.goto(session.sessionUrl);

  await test.step("the Conflicts tab lists it and opens its page", async () => {
    await page.goto(`${session.url}repos/${reef.repo}/conflicts`);
    const nav = page.getByRole("navigation", { name: "Repository" });
    await expect(nav.getByRole("link", { name: "Conflicts" })).toHaveAttribute(
      "aria-current",
      "page",
    );
    const row = page.getByRole("listitem").filter({ hasText: "B: change line two" });
    await expect(row.getByText("waits for a person")).toBeVisible();
    await row.getByRole("link", { name: "B: change line two" }).click();
    // Links name the change in hex; the page reads either form.
    await expect(page).toHaveURL(new RegExp(`/repos/${reef.repo}/conflicts/[0-9a-f]{32}$`));
    await expect(page.getByText("waits for a person", { exact: true })).toBeVisible();
  });

  const sides = page.getByRole("region", { name: "Sides" });
  const files = page.getByRole("region", { name: "Files" });
  const who = page.getByRole("region", { name: "Who resolves it" });

  await test.step("the blocked conflict, its sides and its files", async () => {
    await expect(page.getByText("waits for a person", { exact: true })).toBeVisible();
    await expect(who.getByText(/It waits for a person's go-ahead/)).toBeVisible();
    await expect(who.getByText(/ask: a person gives the go-ahead first/)).toBeVisible();
    await expect(who.getByText("0 of 2", { exact: true })).toBeVisible();
    await expect(sides.getByText("Side 1 (rebase destination)")).toBeVisible();
    await expect(sides.getByText(/A: change line two/)).toBeVisible();
    await expect(
      sides.getByText(/verified: this commit holds the side's content/).first(),
    ).toBeVisible();
    await expect(sides.getByText("Agent", { exact: true }).first()).toBeVisible();
    await expect(sides.getByRole("heading", { name: /^Base/ })).toBeVisible();
    await expect(sides.getByText("Side 2 (rebased revision)")).toBeVisible();
    await expect(sides.getByText(/B: change line two/)).toBeVisible();
    await expect(files.getByText("conflict.txt", { exact: true })).toBeVisible();
    await expect(files.getByText("from a")).toBeVisible();
    await expect(files.getByText("from b")).toBeVisible();
    await expect(files.getByText("Side 1 · lines 1 to 3")).toBeVisible();
    await expect(files.getByText("Side 2 · lines 1 to 3")).toBeVisible();
  });

  await test.step("a help request arrives live", async () => {
    await reef.reef(
      [
        "ask",
        "--workspace",
        b.id,
        "--reason",
        "conflict",
        "--while-blocked",
        "--tried",
        "Nothing: the tier is ask.",
        "-m",
        "Which line wins?",
      ],
      { agent: AGENT },
    );
    await expect(who.getByText("Which line wins?", { exact: true })).toBeVisible();
    await expect(who.getByLabel("Your answer")).toBeVisible();
  });

  await test.step("the go-ahead, recorded with the page's session", async () => {
    await page.getByRole("button", { name: "Let an agent try" }).click();
    await expect(page.getByText("An agent may try it now.")).toBeVisible();
    await expect(page.getByText("assigned", { exact: true })).toBeVisible();
    await expect(who.getByText(/1 of 2/)).toBeVisible();
    await expect
      .poll(async () => {
        const { events } = (await reef.reef(
          ["conflict", "assignment", b.change, "--repo", reef.repo],
          { quiet: true },
        )) as { events: { by_actor?: string; by_web_session?: string | null }[] };
        return events.at(-1)?.by_actor ?? "";
      })
      .toBe("human");
    const { events } = (await reef.reef(["conflict", "assignment", b.change, "--repo", reef.repo], {
      quiet: true,
    })) as { events: { by_web_session?: string | null }[] };
    expect(events.at(-1)?.by_web_session ?? "").toMatch(/^[0-9a-f]{16}$/);
  });

  await test.step("a takeover and its give-back", async () => {
    await page.getByRole("button", { name: "Take it over" }).click();
    await expect(page.getByText("You took it over.", { exact: false })).toBeVisible();
    await expect(page.getByText("taken over", { exact: true })).toBeVisible();
    await expect(who.getByText(/reef ws create --repo \S+ --change/)).toBeVisible();
    await page.getByRole("button", { name: "Give it back" }).click();
    await expect(page.getByText("queued", { exact: true })).toBeVisible();
    await expect(who.getByText("#1").first()).toBeVisible();
  });

  await test.step("the resolution, shown at its last conflicted commit", async () => {
    await reef.edit(b, { "conflict.txt": "one\nfrom a and b\nthree\n" });
    await expect(page.getByText(/Resolved in/)).toBeVisible();
    await expect(page.getByText(/needs a person's sign-off/)).toBeVisible();
    await expect(sides.getByText("Side 1 (rebase destination)")).toBeVisible();
    await expect(sides.getByText("Side 2 (rebased revision)")).toBeVisible();
    await page.goto(`${session.url}repos/${reef.repo}/conflicts`);
    await expect(page.getByText("No conflict is open.")).toBeVisible();
    await page.goto(conflictUrl);
    await expect(page.getByText(/Resolved in/)).toBeVisible();
  });

  await test.step("at a phone's width", async () => {
    await page.setViewportSize({ width: 375, height: 812 });
    await page.reload();
    await noSidewaysScroll(page, "the conflict page");
    const summaries = page.locator("details.conflict-file > summary");
    // The read lands after the reload; the first summary waits for it.
    await expect(summaries.first()).toBeVisible();
    const count = await summaries.count();
    expect(count).toBeGreaterThan(0);
    for (let index = 0; index < count; index++) {
      const box = await summaries.nth(index).boundingBox();
      expect(box?.height ?? 0).toBeGreaterThanOrEqual(44);
    }
    await expect(page.getByRole("navigation", { name: "Repository" })).toBeVisible();
    await expect(
      page.getByRole("navigation", { name: "Repository" }).getByRole("link", { name: "Conflicts" }),
    ).toHaveCount(0);
  });
});
