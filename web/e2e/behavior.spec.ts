// A behavioral diff's outcome changes on the proposal page (R3.22), with
// screenshots at a computer's and a phone's width, light and dark, for a
// person to look at.
import { createHash, generateKeyPairSync, sign } from "node:crypto";
import { writeFile } from "node:fs/promises";
import { join } from "node:path";
import { expect, noSidewaysScroll, test } from "./reef";

const policy = (identity: string) =>
  `version = 1\n\n[owners]\nidentities = ["${identity}"]\n\n[landing]\nchecks = "proposal"\n`;
test.use({ policy: { text: policy } });

const TYPE = "application/vnd.in-toto+json";

test("a behavioral diff shows what newly fails, was removed and was added", async ({
  page,
  reef,
}, testInfo) => {
  const [ws] = reef.workspaces;
  if (!ws) throw new Error("setup made no workspace");
  await reef.edit(ws, { "lib.txt": "changed\n" });
  await reef.reef(["describe", "--workspace", ws.id, "-m", "Change the parser"]);
  const head = ((await reef.reef(["ws", "snapshot", ws.id])) as { commit_id: string }).commit_id;
  await reef.reef(["propose", head, "--repo", reef.repo, "-m", "ready"]);
  const treeOf = async (revision: string) =>
    ((await reef.reef(["show", revision, "--repo", reef.repo])) as { tree_id: string }).tree_id;
  const tree = await treeOf(head);
  const base = await treeOf(`${head}-`);
  const long = "reef-lib::jj_writes::".concat("x".repeat(120));
  const now = new Date().toISOString().replace(/\.\d+Z$/, "Z");
  const payload = JSON.stringify({
    _type: "https://in-toto.io/Statement/v1",
    subject: [{ name: "tree", digest: { gitTree: tree } }],
    predicateType: "urn:reef-vcs:evidence:v1",
    predicate: {
      kind: "behavioral-diff",
      result: "fail",
      startedOn: now,
      finishedOn: now,
      behavior: {
        baseTree: base,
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
  const envelopePath = join(reef.root, "behavior.json");
  const keyPath = join(reef.root, "behavior.pub");
  await writeFile(envelopePath, JSON.stringify(envelope));
  await writeFile(keyPath, publicKey.export({ type: "spki", format: "pem" }));
  await reef.reef([
    "evidence",
    "add",
    "--repo",
    reef.repo,
    "-r",
    head,
    "--envelope",
    envelopePath,
    "--public-key",
    keyPath,
  ]);

  const session = await reef.session();
  await page.goto(session.sessionUrl);
  await page.goto(`${session.url}repos/${reef.repo}/proposals/${ws.change}`);
  const changes = page.getByRole("list", { name: "Test outcome changes" });
  await expect(
    page.getByText(
      /^Against tree [0-9a-f]{8}: 1 newly failing, 1 removed, 1 newly passing, 3 added, 409 unchanged\.$/,
    ),
  ).toBeVisible();
  await expect(changes.getByRole("listitem")).toHaveCount(4);
  await expect(changes).toContainText("now fails");
  await expect(changes).toContainText("removed");
  await expect(page.getByText("and 2 more in its report")).toBeVisible();

  for (const scheme of ["light", "dark"] as const) {
    await page.emulateMedia({ colorScheme: scheme });
    for (const width of [1280, 375]) {
      await page.setViewportSize({ width, height: 900 });
      await noSidewaysScroll(page, `${scheme} ${String(width)}`);
      await page.getByRole("heading", { name: "Evidence" }).scrollIntoViewIfNeeded();
      await page.screenshot({
        path: testInfo.outputPath(`behavior-${scheme}-${String(width)}.png`),
        fullPage: true,
      });
    }
  }
});
