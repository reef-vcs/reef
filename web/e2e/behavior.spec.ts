// A behavioral diff's outcome changes on the proposal page (R3.22), with
// screenshots at a computer's and a phone's width, light and dark, for a
// person to look at; and test names the change's own agent wrote to hide a
// removed test or to paint over the counts.
import { createHash, generateKeyPairSync, sign } from "node:crypto";
import { writeFile } from "node:fs/promises";
import { join } from "node:path";
import type { Page } from "@playwright/test";
import { expect, noSidewaysScroll, settledScreenshot, test, type Reef } from "./reef";

const policy = (identity: string) =>
  `version = 1\n\n[owners]\nidentities = ["${identity}"]\n\n[landing]\nchecks = "proposal"\n`;
test.use({ policy: { text: policy } });

const TYPE = "application/vnd.in-toto+json";

type Outcome = "pass" | "fail" | "skip" | "absent";

interface Behavior {
  baseTree: string;
  tests: number;
  baseTests: number;
  newlyFailing?: number;
  newlyPassing?: number;
  newlySkipped?: number;
  added?: number;
  removed?: number;
  unchanged: number;
  changes: { test: string; before: Outcome; after: Outcome }[];
  changesTotal: number;
}

/** The workspace's change, proposed, with its commit, its tree and its parent's tree. */
async function proposed(reef: Reef) {
  const [ws] = reef.workspaces;
  if (!ws) throw new Error("setup made no workspace");
  await reef.edit(ws, { "lib.txt": "changed\n" });
  await reef.reef(["describe", "--workspace", ws.id, "-m", "Change the parser"]);
  const head = ((await reef.reef(["ws", "snapshot", ws.id])) as { commit_id: string }).commit_id;
  await reef.reef(["propose", head, "--repo", reef.repo, "-m", "ready"]);
  const treeOf = async (revision: string) =>
    ((await reef.reef(["show", revision, "--repo", reef.repo])) as { tree_id: string }).tree_id;
  return { change: ws.change, head, tree: await treeOf(head), parent: await treeOf(`${head}-`) };
}

/** Signs a behavioral diff of the change's tree with a new key and adds it. */
async function addDiff(
  reef: Reef,
  at: { head: string; tree: string },
  name: string,
  behavior: Behavior,
) {
  const now = new Date().toISOString().replace(/\.\d+Z$/, "Z");
  const payload = JSON.stringify({
    _type: "https://in-toto.io/Statement/v1",
    subject: [{ name: "tree", digest: { gitTree: at.tree } }],
    predicateType: "urn:reef-vcs:evidence:v1",
    predicate: {
      kind: "behavioral-diff",
      result: behavior.newlyFailing ? "fail" : "pass",
      startedOn: now,
      finishedOn: now,
      behavior: {
        newlyFailing: 0,
        newlyPassing: 0,
        newlySkipped: 0,
        added: 0,
        removed: 0,
        ...behavior,
      },
    },
  });
  const { publicKey, privateKey } = generateKeyPairSync("ed25519");
  const spki = publicKey.export({ type: "spki", format: "der" });
  const pae = Buffer.concat([
    Buffer.from(`DSSEv1 ${TYPE.length} ${TYPE} ${Buffer.byteLength(payload)} `),
    Buffer.from(payload),
  ]);
  const envelope = {
    payload: Buffer.from(payload).toString("base64"),
    payloadType: TYPE,
    signatures: [
      {
        keyid: createHash("sha256").update(spki).digest("hex"),
        sig: sign(null, pae, privateKey).toString("base64"),
      },
    ],
  };
  const envelopePath = join(reef.root, `${name}.json`);
  const keyPath = join(reef.root, `${name}.pub`);
  await writeFile(envelopePath, JSON.stringify(envelope));
  await writeFile(keyPath, publicKey.export({ type: "spki", format: "pem" }));
  await reef.reef([
    "evidence",
    "add",
    "--repo",
    reef.repo,
    "-r",
    at.head,
    "--envelope",
    envelopePath,
    "--public-key",
    keyPath,
  ]);
}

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

async function screenshots(page: Page, path: (name: string) => string, prefix: string) {
  for (const [scheme, width] of VIEWS) {
    await page.emulateMedia({ colorScheme: scheme });
    await page.setViewportSize({ width, height: 900 });
    await noSidewaysScroll(page, `${scheme} ${String(width)}`);
    await page.getByRole("heading", { name: "Evidence" }).scrollIntoViewIfNeeded();
    await page.screenshot({
      path: path(`${prefix}-${scheme}-${String(width)}.png`),
      fullPage: true,
    });
  }
}

test("a behavioral diff shows what newly fails, was removed and was added", async ({
  page,
  reef,
}, testInfo) => {
  const at = await proposed(reef);
  const long = "reef-lib::jj_writes::".concat("x".repeat(120));
  await addDiff(reef, at, "behavior", {
    baseTree: at.parent,
    tests: 414,
    baseTests: 412,
    newlyFailing: 1,
    newlyPassing: 1,
    newlySkipped: 0,
    added: 3,
    removed: 1,
    unchanged: 409,
    changes: [
      { test: "reef-lib::parser::tests::empty_input", before: "pass", after: "fail" },
      { test: long, before: "pass", after: "absent" },
      { test: "reef-lib::parser::tests::unicode", before: "fail", after: "pass" },
      { test: "reef-lib::parser::tests::nested", before: "absent", after: "pass" },
    ],
    changesTotal: 6,
  });

  await openProposal(page, reef, at.change);
  const changes = page.getByRole("list", { name: "Test outcome changes" });
  await expect(
    page.getByText(
      "Against the change's parent: 1 newly failing, 1 removed, 1 newly passing, 3 added, 409 unchanged.",
      { exact: true },
    ),
  ).toBeVisible();
  await expect(changes.getByRole("listitem")).toHaveCount(4);
  await expect(changes).toContainText("now fails");
  await expect(changes).toContainText("removed");
  await expect(page.getByText("and 2 more in its report")).toBeVisible();

  await screenshots(page, (name) => testInfo.outputPath(name), "behavior");
});

test("a test name cannot hide a removed test or paint over the counts, nor a diff its base", async ({
  page,
  reef,
}, testInfo) => {
  const at = await proposed(reef);
  // Marks stacked above the first name and below the fourth.
  // Spacing marks (U+1CF7) between the marks above must not reset their count.
  const above = "reef-lib::parser::tests::helper" + "\u030D\u0352\u1CF7".repeat(30);
  const below = "reef-lib::parser::tests::y" + "\u0329\u0353\u0347".repeat(36);
  await addDiff(reef, at, "marks", {
    baseTree: at.parent,
    tests: 14,
    baseTests: 11,
    newlyFailing: 1,
    added: 4,
    removed: 1,
    unchanged: 9,
    changes: [
      { test: above, before: "absent", after: "pass" },
      { test: "reef-lib::parser::tests::empty_input", before: "pass", after: "fail" },
      { test: "reef-lib::parser::tests::nested", before: "pass", after: "absent" },
      { test: below, before: "absent", after: "pass" },
      // One grapheme no line can break, unless its tail is escaped.
      { test: `reef-lib::parser::tests::z${"\u0903".repeat(74)}`, before: "absent", after: "pass" },
    ],
    changesTotal: 6,
  });
  const removed = "reef-lib::parser::tests::unicode";
  await addDiff(reef, at, "lookalike", {
    baseTree: at.parent,
    tests: 13,
    baseTests: 11,
    added: 3,
    removed: 1,
    unchanged: 10,
    changes: [
      { test: removed, before: "pass", after: "absent" },
      { test: `${removed}\u200B`, before: "absent", after: "pass" },
      { test: `${removed}\u{E0065}`, before: "absent", after: "pass" },
      { test: removed.replace("::tests", "\u00A0::tests"), before: "absent", after: "pass" },
    ],
    changesTotal: 4,
  });
  await addDiff(reef, at, "own-tree", {
    baseTree: at.tree,
    tests: 7,
    baseTests: 7,
    unchanged: 7,
    changes: [],
    changesTotal: 0,
  });

  await openProposal(page, reef, at.change);
  await expect(
    page.getByText(
      /^Against tree [0-9a-f]{8}, not the change's parent, so policy does not count it: 7 unchanged\.$/,
    ),
  ).toBeVisible();

  const lookalike = page
    .getByRole("listitem")
    .filter({ has: page.getByText(/^Against the change's parent: 1 removed, 3 added,/) })
    .getByRole("list", { name: "Test outcome changes" });
  await expect(lookalike.getByRole("listitem")).toHaveText([
    `${removed} removed`,
    `${removed}\\u{200B} added, passes`,
    `${removed}\\u{E0065} added, passes`,
    "reef-lib::parser\\u{A0}::tests::unicode added, passes",
  ]);

  // The row looks the same, outside its names' own box, with the names drawn
  // and hidden: no mark paints over the counts or the line below them. The
  // shot covers the whole row, since WebKit draws a name's overflowing marks
  // only when the area it paints holds the name. The viewport holds the
  // whole page, so a shot stays inside it and the browser does not resize
  // the page between measuring the row and shooting it.
  const sentence = page.getByText(/^Against the change's parent: 1 newly failing, 1 removed,/);
  const row = page.getByRole("listitem").filter({ has: sentence });
  // By its tag: a hidden list leaves the accessibility tree.
  const names = row.locator("ul");
  const times = row.locator("time");
  await expect(names).toHaveAccessibleName("Test outcome changes");
  await expect(row.getByText("and 1 more in its report")).toBeVisible();
  const shot = () => settledScreenshot(page, row, { mask: [names] });
  for (const [scheme, width] of VIEWS) {
    await page.emulateMedia({ colorScheme: scheme });
    await page.setViewportSize({ width, height: 900 });
    const height = await page.evaluate(() => document.documentElement.scrollHeight);
    await page.setViewportSize({ width, height: height + 400 });
    const where = `${scheme}-${String(width)}`;
    // Hide the relative time's glyphs inside a box as wide as they are, so a
    // minute tick's longer label neither paints nor reflows the line. A mask
    // would follow the new label's width instead of keeping the box, and a
    // mark from a hostile name that paints over the box still shows.
    await times.evaluateAll((els) => {
      for (const el of els) {
        el.style.whiteSpace = "nowrap";
        el.style.display = "inline-block";
        el.style.width = `${el.getBoundingClientRect().width}px`;
        el.style.visibility = "hidden";
      }
    });
    const drawn = await shot();
    // The same DOM change a minute tick makes when the evidence is at least a
    // minute old: the shot comparison must not depend on the relative time.
    await times.evaluate((t) => (t.textContent = "59 min ago"));
    await names.evaluate((list) => (list.style.visibility = "hidden"));
    const hidden = await shot();
    await names.evaluate((list) => (list.style.visibility = ""));
    await times.evaluateAll((els) => {
      for (const el of els) {
        el.style.whiteSpace = "";
        el.style.display = "";
        el.style.width = "";
        el.style.visibility = "";
      }
    });
    if (!drawn.equals(hidden)) {
      await writeFile(testInfo.outputPath(`row-drawn-${where}.png`), drawn);
      await writeFile(testInfo.outputPath(`row-hidden-${where}.png`), hidden);
    }
    expect(drawn.equals(hidden), where).toBe(true);
  }

  await screenshots(page, (name) => testInfo.outputPath(name), "hostile");
});
