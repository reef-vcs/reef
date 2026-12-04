// What the history views' browser tests share (R3.47): the audit spec's
// policy, and a landing by an agent with its provenance.
import type { Locator } from "@playwright/test";
import { expect, type Reef } from "./reef";

export const AGENT = "agent@e2e";

export const policy = (identity: string) => `version = 1

[owners]
identities = ["${identity}"]

[landing]
checks = "proposal"
`;

export interface Landed {
  id: string;
  operation_id: string;
}

/** An agent's change writing `file`, described, proposed and landed; its landing. */
export async function land(
  reef: Reef,
  purpose: string,
  file: string,
  description: string,
): Promise<Landed> {
  const created = (await reef.reef(
    [
      "ws",
      "create",
      "--repo",
      reef.repo,
      "--purpose",
      purpose,
      "--model",
      "m-1",
      "--task",
      "R3.47",
    ],
    { agent: AGENT },
  )) as { id: string; change_id_reverse_hex: string; path: string };
  const ws = { id: created.id, change: created.change_id_reverse_hex, path: created.path };
  reef.workspaces.push(ws);
  await reef.edit(ws, { [file]: `${description}\n` });
  await reef.reef(["describe", "--workspace", ws.id, "-m", description], { agent: AGENT });
  const { commit_id: commit } = (await reef.reef(["ws", "snapshot", ws.id])) as {
    commit_id: string;
  };
  await reef.reef(["propose", commit, "--repo", reef.repo, "-m", "ready"]);
  const landed = (await reef.reef(["land", commit, "--repo", reef.repo])) as Landed & {
    outcome: string;
  };
  expect(landed.outcome, `${description} landed`).toBe("landed");
  expect(landed.operation_id).toMatch(/^[0-9a-f]{128}$/);
  return landed;
}

/** `reef describe` of `ws` as an agent; the describe's operation id. */
export async function describe(reef: Reef, wsId: string, words: string): Promise<string> {
  const described = (await reef.reef(["describe", "--workspace", wsId, "-m", words], {
    agent: AGENT,
  })) as { operation?: { id: string } };
  const id = described.operation?.id ?? "";
  expect(id, "reef describe printed its operation").toMatch(/^[0-9a-f]{128}$/);
  return id;
}

/** A change id in hex as jj's reverse hex, which `reef` revisions take. */
export function reverseHex(hex: string): string {
  return hex.replace(/[0-9a-f]/g, (digit) => "zyxwvutsrqponmlk"[parseInt(digit, 16)] ?? digit);
}

/** The change hex a proposal link names. */
export async function proposedChange(link: Locator): Promise<string> {
  const target = (await link.getAttribute("href")) ?? "";
  const hex = target.split("/proposals/")[1] ?? "";
  expect(hex, "the proposal link names a change").toMatch(/^[0-9a-f]{32}$/);
  return hex;
}
