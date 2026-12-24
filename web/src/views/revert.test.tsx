// R3.47 test 50: Revert in the landed pane over an in-memory daemon and a
// fake authenticator: no passkey, one touch and one call, a conflicted, an
// empty and a stale revert, a past point, the places that only read, the
// group's button, and agent text as text.
import { create } from "@bufbuild/protobuf";
import { Code } from "@connectrpc/connect";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { DEVICE_READS } from "../device";
import { ChangeSchema, RevertChangeResponseSchema } from "../gen/reef/api/v1/changes_pb";
import { TransitionActor } from "../gen/reef/api/v1/lifecycle_pb";
import { OperationStore } from "../live/operations";
import { PresenceStore } from "../live/presence";
import type { Live } from "../live/share";
import { base64url } from "../sign/bytes";
import { NO_SUPPORT } from "../sign/passkey";
import {
  daemonError,
  immediateFrames,
  operation,
  operationsFrame,
  presenceFrame,
  settle,
} from "../test/fakes";
import { passkey } from "../test/identity-daemon";
import {
  FakeLandedDaemon,
  REPO,
  change,
  explanation,
  landing,
  unavailable,
} from "../test/landed-daemon";
import { ASSERTION_CHALLENGE } from "../test/oplog-daemon";
import { paired } from "../test/paired";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "../test/testing-library";
import { CREDENTIAL_ID, installAuthenticator, removeAuthenticator } from "../test/webauthn";
import { useSearch } from "../ui/router";
import { Landed } from "./Landed";
import { landedParams } from "./landed-route";

beforeEach(() => {
  window.history.replaceState(null, "", `/repos/${REPO}/landed`);
});

afterEach(() => {
  cleanup();
  removeAuthenticator();
});

async function flush() {
  await act(async () => {
    await settle(300);
  });
}

/** A landing alone, two landed together, and a commit from outside, on main. */
function history(): FakeLandedDaemon {
  const daemon = new FakeLandedDaemon();
  const alone = change(4, { description: "Retry the fetch", bookmarks: ["main"] });
  const upper = change(3, { description: "Two" });
  const lower = change(2, { description: "One" });
  const outside = change(1, { description: "Merge pull request #7" });
  daemon.history = [alone, upper, lower, outside];
  daemon.explained.set(alone.changeId, explanation(alone, landing("op4")));
  daemon.explained.set(upper.changeId, explanation(upper, landing("op3")));
  daemon.explained.set(lower.changeId, explanation(lower, landing("op3")));
  daemon.landings = [landing("op4"), landing("op3")];
  return daemon;
}

async function setup(daemon: FakeLandedDaemon, selected: number, query = "") {
  const hex = daemon.history[selected]!.changeId;
  window.history.replaceState(
    null,
    "",
    `/repos/${REPO}/landed?change=${hex}${query ? `&${query}` : ""}`,
  );
  const operations = new OperationStore(immediateFrames);
  operations.applyFrame(operationsFrame({ live: true, cursor: "c0" }));
  const presence = new PresenceStore(immediateFrames);
  presence.beginResync();
  presence.applyFrame(presenceFrame([], true));
  const live = { operations, presence } as unknown as Live;
  const connection = daemon.connection();
  function Harness() {
    const params = landedParams(REPO, useSearch());
    return (
      <Landed
        key={`${params.at}\n${params.dest}`}
        params={params}
        connection={connection}
        live={live}
        frame={immediateFrames}
        onSessionInvalid={() => undefined}
      />
    );
  }
  render(<Harness />);
  await flush();
}

const section = () => screen.getByRole("region", { name: "Revert" });
const button = (name: string) => within(section()).queryByRole("button", { name });

async function click(name: string) {
  fireEvent.click(button(name)!);
  await waitFor(() => {
    expect(within(section()).queryByRole("status")?.textContent ?? "").not.toMatch(
      /^(Touch your passkey|Making the revert)/,
    );
  });
  await flush();
}

const withPasskey = (daemon: FakeLandedDaemon) => {
  daemon.passkeys = [passkey(daemon.identity, "MacBook Touch ID", 1)];
  return daemon;
};

describe("Revert", () => {
  it("no passkey", async () => {
    installAuthenticator();
    const daemon = history();
    await setup(daemon, 0);
    expect(within(section()).getByText(/takes a touch of one of your passkeys/)).toBeTruthy();
    expect(
      within(section()).getByRole("link", { name: "Add a passkey" }).getAttribute("href"),
    ).toBe("/passkeys");
    const commit = daemon.history[0]!.commitId;
    expect(
      within(section()).getByText(`reef revert ${commit} --to main --propose --repo ${REPO}`),
    ).toBeTruthy();
    expect(button("Revert this change")).toBeNull();
  });

  it("the terminal command quotes a destination name", async () => {
    installAuthenticator();
    const daemon = history();
    const name = "m;touch${IFS}pwned";
    daemon.history[0] = change(4, { description: "Retry the fetch", bookmarks: [name] });
    daemon.explained.set(
      daemon.history[0].changeId,
      explanation(daemon.history[0], landing("op4", { destination: name })),
    );
    await setup(daemon, 0, `dest=${encodeURIComponent(name)}`);
    const commit = daemon.history[0].commitId;
    expect(
      within(section()).getByText(
        `reef revert ${commit} --to 'm;touch\${IFS}pwned' --propose --repo ${REPO}`,
      ),
    ).toBeTruthy();
  });

  it("revert with a touch", async () => {
    const authenticator = installAuthenticator();
    const daemon = withPasskey(history());
    daemon.revert = create(RevertChangeResponseSchema, {
      change: create(ChangeSchema, {
        changeId: "e".repeat(32),
        description: 'Revert "Retry the fetch"\n\nThis reverts commit x.\n',
      }),
    });
    await setup(daemon, 0);
    expect(within(section()).getByText(/^A revert is a new change on main/)).toBeTruthy();
    expect(button("Revert the 2 changes landed together")).toBeNull();
    let release: (value: undefined) => void = () => undefined;
    const held = new Promise<undefined>((resolve) => {
      release = resolve;
    });
    const get = navigator.credentials.get.bind(navigator.credentials);
    Object.defineProperty(navigator.credentials, "get", {
      configurable: true,
      value: async (options: CredentialRequestOptions) => {
        await held;
        return get(options);
      },
    });
    fireEvent.click(button("Revert this change")!);
    expect(await within(section()).findByText("Touch your passkey to revert it.")).toBeTruthy();
    expect(button("Revert this change")?.hasAttribute("disabled")).toBe(true);
    fireEvent.click(button("Revert this change")!);
    release(undefined);
    await waitFor(() => {
      expect(daemon.revertCalls).toHaveLength(1);
    });
    await flush();
    const head = daemon.history[0]!.commitId;
    expect(daemon.startRevertCalls).toHaveLength(1);
    expect(daemon.startRevertCalls[0]?.repo).toBe(REPO);
    expect(daemon.startRevertCalls[0]?.destination).toBe("main");
    expect(daemon.startRevertCalls[0]?.expectedDestinationCommit).toBe(head);
    expect(daemon.startRevertCalls[0]?.commits).toEqual([head]);
    const call = daemon.revertCalls[0]!;
    expect(call.repo).toBe(REPO);
    expect(call.destination).toBe("main");
    expect(call.expectedDestinationCommit).toBe(head);
    expect(call.commits).toEqual([head]);
    expect(call.propose).toBe(true);
    expect(call.actor).toBe(TransitionActor.HUMAN);
    expect(call.presence?.credentialId).toEqual(CREDENTIAL_ID);
    expect(call.challenge).toEqual(new Uint8Array(32).fill(7));
    const asked = authenticator.gets[0]!;
    expect(base64url(new Uint8Array(asked.challenge as ArrayBuffer))).toBe(
      base64url(ASSERTION_CHALLENGE),
    );
    expect(within(section()).getByText(/^Proposed/)).toBeTruthy();
    expect(
      within(section())
        .getByRole("link", { name: 'Revert "Retry the fetch"' })
        .getAttribute("href"),
    ).toBe(`/repos/${REPO}/proposals/${"e".repeat(32)}`);
  });

  it("the group's button sends both commits, newest first", async () => {
    installAuthenticator();
    const daemon = withPasskey(history());
    await setup(daemon, 2);
    expect(button("Revert this change")).toBeTruthy();
    await click("Revert the 2 changes landed together");
    expect(daemon.revertCalls[0]?.commits).toEqual([
      daemon.history[1]!.commitId,
      daemon.history[2]!.commitId,
    ]);
  });

  it("a commit from outside Reef", async () => {
    installAuthenticator();
    const daemon = withPasskey(history());
    await setup(daemon, 3);
    await click("Revert this commit");
    expect(daemon.revertCalls[0]?.commits).toEqual([daemon.history[3]!.commitId]);
  });

  it("a conflicted revert is answered before the touch", async () => {
    const authenticator = installAuthenticator();
    const daemon = withPasskey(history());
    daemon.startRevert = daemonError(Code.FailedPrecondition, {
      reason: "REVERT_CONFLICTED",
      metadata: { paths: "same.txt", path_count: "1" },
    });
    await setup(daemon, 0);
    await click("Revert this change");
    expect(within(section()).getByText(/^It no longer reverts cleanly on main/)).toBeTruthy();
    expect(within(section()).getByText("same.txt")).toBeTruthy();
    expect(authenticator.gets).toHaveLength(0);
    expect(daemon.revertCalls).toHaveLength(0);
  });

  it("no passkey at the start", async () => {
    const authenticator = installAuthenticator();
    const daemon = withPasskey(history());
    daemon.startRevert = daemonError(Code.FailedPrecondition, {
      reason: "PASSKEY_REQUIRED",
      metadata: { identity: "ann", has_passkey: "false" },
    });
    await setup(daemon, 0);
    await click("Revert this change");
    expect(within(section()).getByText(/takes a touch of one of your passkeys/)).toBeTruthy();
    expect(
      within(section()).getByRole("link", { name: "Add a passkey" }).getAttribute("href"),
    ).toBe("/passkeys");
    expect(authenticator.gets).toHaveLength(0);
    expect(daemon.revertCalls).toHaveLength(0);
  });

  it("a conflicted revert names its paths", async () => {
    installAuthenticator();
    const daemon = withPasskey(history());
    const paths = Array.from({ length: 20 }, (_, i) => `src/file-${String(i)}.rs`);
    daemon.revert = daemonError(Code.FailedPrecondition, {
      reason: "REVERT_CONFLICTED",
      metadata: { paths: paths.join("\n"), path_count: "23" },
    });
    await setup(daemon, 0);
    await click("Revert this change");
    expect(within(section()).getByText(/^It no longer reverts cleanly on main/)).toBeTruthy();
    expect(within(section()).getByText("src/file-0.rs")).toBeTruthy();
    expect(within(section()).getByText("and 3 more")).toBeTruthy();
    expect(button("Revert this change")).toBeTruthy();
  });

  it("an empty revert", async () => {
    installAuthenticator();
    const daemon = withPasskey(history());
    daemon.revert = daemonError(Code.FailedPrecondition, { reason: "REVERT_EMPTY" });
    await setup(daemon, 0);
    await click("Revert this change");
    expect(
      within(section()).getByText("Nothing to revert: main no longer has these edits."),
    ).toBeTruthy();
  });

  it("a moved destination reads again", async () => {
    installAuthenticator();
    const daemon = withPasskey(history());
    daemon.revert = daemonError(Code.FailedPrecondition, { reason: "EXPECTED_COMMIT_MISMATCH" });
    await setup(daemon, 0);
    const reads = daemon.listCalls.length;
    await click("Revert this change");
    expect(within(section()).getByText(/^main moved since this page read it/)).toBeTruthy();
    await waitFor(() => {
      expect(daemon.listCalls.length).toBeGreaterThan(reads);
    });
  });

  it("a moved destination whose reread fails offers no revert", async () => {
    installAuthenticator();
    const daemon = withPasskey(history());
    daemon.revert = daemonError(Code.FailedPrecondition, { reason: "EXPECTED_COMMIT_MISMATCH" });
    await setup(daemon, 0);
    daemon.failList = unavailable();
    const reads = daemon.listCalls.length;
    await click("Revert this change");
    await waitFor(() => {
      expect(daemon.listCalls.length).toBeGreaterThan(reads);
    });
    await flush();
    expect(within(section()).getByText(/^main moved since this page read it/)).toBeTruthy();
    expect(button("Revert this change")).toBeNull();
  });

  it("a moved destination offers again once a new head is read", async () => {
    installAuthenticator();
    const daemon = withPasskey(history());
    daemon.revert = daemonError(Code.FailedPrecondition, { reason: "EXPECTED_COMMIT_MISMATCH" });
    await setup(daemon, 0);
    const moved = change(5, { description: "Retry the fetch", bookmarks: ["main"] });
    daemon.history = [
      moved,
      change(4, { description: "Retry the fetch" }),
      ...daemon.history.slice(1),
    ];
    daemon.explained.set(moved.changeId, explanation(moved, landing("op5")));
    const reads = daemon.listCalls.length;
    await click("Revert this change");
    await waitFor(() => {
      expect(daemon.listCalls.length).toBeGreaterThan(reads);
    });
    await flush();
    expect(within(section()).getByText(/It reads again now; revert again\.$/)).toBeTruthy();
    expect(button("Revert this change")).toBeTruthy();
  });

  it("a moved destination offers again when the reread returns the same head", async () => {
    installAuthenticator();
    const daemon = withPasskey(history());
    daemon.revert = daemonError(Code.FailedPrecondition, { reason: "EXPECTED_COMMIT_MISMATCH" });
    await setup(daemon, 0);
    let release: () => void = () => undefined;
    const held = new Promise<void>((resolve) => {
      release = () => {
        resolve();
      };
    });
    daemon.holdList = held;
    const reads = daemon.listCalls.length;
    fireEvent.click(button("Revert this change")!);
    await waitFor(() => {
      expect(daemon.listCalls.length).toBeGreaterThan(reads);
    });
    await flush();
    expect(within(section()).getByText(/It is being read again\.$/)).toBeTruthy();
    expect(button("Revert this change")).toBeNull();
    release();
    await flush();
    await waitFor(() => {
      expect(within(section()).getByText(/It reads again now; revert again\.$/)).toBeTruthy();
    });
    expect(button("Revert this change")).toBeTruthy();
  });

  it("at a past point, nothing to click", async () => {
    installAuthenticator();
    const daemon = withPasskey(history());
    const point = "b".repeat(128);
    daemon.operations.set(point, operation(point, REPO, 0));
    daemon.at.set(point, daemon.history);
    await setup(daemon, 0, `at=${point}`);
    expect(within(section()).getByText(/^Revert acts on main as it is now\./)).toBeTruthy();
    expect(within(section()).getByRole("link", { name: "Back to live" }).getAttribute("href")).toBe(
      `/repos/${REPO}/landed?change=${daemon.history[0]!.changeId}`,
    );
    expect(button("Revert this change")).toBeNull();
  });

  it("read only where it must be", async () => {
    installAuthenticator();
    paired();
    await setup(withPasskey(history()), 0);
    expect(within(section()).getByText(DEVICE_READS)).toBeTruthy();
    expect(button("Revert this change")).toBeNull();
    cleanup();
    localStorage.clear();
    removeAuthenticator();
    await setup(withPasskey(history()), 0);
    expect(within(section()).getByText(NO_SUPPORT)).toBeTruthy();
    expect(button("Revert this change")).toBeNull();
  });

  it("agent text is text", async () => {
    installAuthenticator();
    const daemon = withPasskey(history());
    daemon.revert = create(RevertChangeResponseSchema, {
      change: create(ChangeSchema, {
        changeId: "e".repeat(32),
        description: 'Revert "<img src=x onerror=alert(1)>"\n',
      }),
    });
    await setup(daemon, 0);
    await click("Revert this change");
    expect(
      within(section()).getByRole("link", { name: 'Revert "<img src=x onerror=alert(1)>"' }),
    ).toBeTruthy();
    expect(section().querySelector("img")).toBeNull();
  });
});
