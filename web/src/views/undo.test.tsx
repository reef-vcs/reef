// R3.47 tests 30 to 36, #478 tests 16: Undo in the activity pane over an
// in-memory log and a fake authenticator: no passkey, one start, one touch
// over the daemon's challenge and one call, a start that finds no passkey,
// nothing to undo, later work listed, operations never undone, one a
// destination holds, a cancelled prompt, and the places that only read.
import { create, type MessageInitShape } from "@bufbuild/protobuf";
import { Code } from "@connectrpc/connect";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { LifecycleState, TransitionCause } from "../gen/reef/api/v1/lifecycle_pb";
import { DEVICE_READS } from "../device";
import { NO_SUPPORT } from "../sign/passkey";
import { ChangeTransitionSchema } from "../gen/reef/api/v1/lifecycle_pb";
import { ErrorDetailSchema, ErrorKind } from "../gen/reef/api/v1/error_pb";
import {
  OperationEffectsSchema,
  OperationKind,
  OperationSchema,
  PlanUndoResponseSchema,
  UndoOperationResponseSchema,
  UndoneDependentSchema,
  type Operation,
  type PlanUndoResponse,
} from "../gen/reef/api/v1/operations_pb";
import { OperationStore } from "../live/operations";
import type { Live } from "../live/share";
import { OperationWindow } from "../log/window";
import { base64url } from "../sign/bytes";
import { daemonError, immediateFrames, operationsFrame, settle } from "../test/fakes";
import { passkey } from "../test/identity-daemon";
import { ASSERTION_CHALLENGE, FakeOplog, REPO, T } from "../test/oplog-daemon";
import { paired } from "../test/paired";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "../test/testing-library";
import { CREDENTIAL_ID, installAuthenticator, removeAuthenticator } from "../test/webauthn";
import { useSearch } from "../ui/router";
import { Activity } from "./Activity";
import { activityParams } from "./activity-route";

const MIN = 60_000;

beforeEach(() => {
  window.history.replaceState(null, "", `/repos/${REPO}/activity`);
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

/** A describe, then a later one, and the pane open on `selected`'s index. */
async function setup(
  configure: (oplog: FakeOplog, ops: Operation[]) => void = () => undefined,
  selected = 0,
) {
  const oplog = new FakeOplog();
  const ops = [
    oplog.add({ endedAt: T, kind: OperationKind.DESCRIBE, agent: "ann" }),
    oplog.add({ endedAt: T + MIN, kind: OperationKind.DESCRIBE, agent: "ann" }),
  ];
  configure(oplog, ops);
  const op = ops[selected]!;
  window.history.replaceState(null, "", `/repos/${REPO}/activity?op=${op.id}`);
  const store = new OperationStore(immediateFrames);
  store.applyFrame(operationsFrame({ live: true, cursor: "c0" }));
  const live = {
    operations: store,
    state: "live",
    subscribeState: () => () => undefined,
  } as unknown as Live;
  const connection = oplog.connection();
  const win = new OperationWindow(connection, store, immediateFrames, () => undefined, REPO);
  win.start();
  function Harness() {
    return (
      <Activity
        connection={connection}
        live={live}
        frame={immediateFrames}
        onSessionInvalid={() => undefined}
        window={win}
        params={activityParams(REPO, useSearch())}
      />
    );
  }
  render(<Harness />);
  await flush();
  return { oplog, ops, op };
}

const pane = () => screen.getByRole("region", { name: "Undo" });
const undoButton = () => within(pane()).queryByRole("button", { name: "Undo with a passkey" });

/** Clicks Undo and waits out the touch, whose challenge is hashed off the microtask queue. */
async function clickUndo() {
  fireEvent.click(undoButton()!);
  await settled();
}

async function settled() {
  await waitFor(() => {
    expect(within(pane()).queryByRole("status")?.textContent ?? "").not.toMatch(
      /^(Touch your passkey|Undoing it)/,
    );
  });
  await flush();
}

const withPasskey = (oplog: FakeOplog) => {
  oplog.passkeys = [passkey(oplog.identity, "MacBook Touch ID", 1)];
};

/** What `PlanUndo` answers: a refusal detail, as the daemon sends it. */
const refuses = (init: MessageInitShape<typeof ErrorDetailSchema>): PlanUndoResponse =>
  create(PlanUndoResponseSchema, {
    refusal: create(ErrorDetailSchema, { kind: ErrorKind.INVALID_ARGUMENT, ...init }),
  });

describe("Undo", () => {
  it("no passkey", async () => {
    installAuthenticator();
    const { op } = await setup();
    expect(within(pane()).getByText(/takes a touch of one of your passkeys/)).toBeTruthy();
    expect(within(pane()).getByRole("link", { name: "Add a passkey" }).getAttribute("href")).toBe(
      "/passkeys",
    );
    expect(within(pane()).getByText(`reef undo ${op.id.slice(0, 16)} --repo ${REPO}`)).toBeTruthy();
    expect(undoButton()).toBeNull();
  });

  it("undo with a touch", async () => {
    const authenticator = installAuthenticator();
    const { oplog, op } = await setup((oplog) => {
      withPasskey(oplog);
      oplog.undo = create(UndoOperationResponseSchema, {
        operation: create(OperationSchema, { id: "undone0000000001", repoId: REPO }),
        undoneOperationId: "",
      });
    });
    expect(within(pane()).getByText(/^Undo reverts what this operation did, now/)).toBeTruthy();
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
    fireEvent.click(undoButton()!);
    expect(await within(pane()).findByText("Touch your passkey to undo it.")).toBeTruthy();
    expect(undoButton()?.hasAttribute("disabled")).toBe(true);
    fireEvent.click(undoButton()!);
    release(undefined);
    await settled();
    expect(oplog.startUndoCalls).toHaveLength(1);
    expect(oplog.startUndoCalls[0]?.repo).toBe(REPO);
    expect(oplog.startUndoCalls[0]?.operationId).toBe(op.id);
    expect(oplog.undoCalls).toHaveLength(1);
    const call = oplog.undoCalls[0]!;
    expect(call.repo).toBe(REPO);
    expect(call.operationId).toBe(op.id);
    expect(call.workspace).toBe("");
    expect(call.presence?.credentialId).toEqual(CREDENTIAL_ID);
    expect(call.challenge).toEqual(new Uint8Array(32).fill(7));
    const asked = authenticator.gets[0]!;
    expect(base64url(new Uint8Array(asked.challenge as ArrayBuffer))).toBe(
      base64url(ASSERTION_CHALLENGE),
    );
    // The prompt ends with the challenge, 2 minutes out (#478).
    expect(asked.timeout).toBeGreaterThan(0);
    expect(asked.timeout).toBeLessThanOrEqual(120_000);
    expect(asked.allowCredentials?.map((c) => new Uint8Array(c.id as ArrayBuffer))).toEqual([
      CREDENTIAL_ID,
    ]);
    expect(within(pane()).getByText(/^Undone\./)).toBeTruthy();
    expect(within(pane()).getByRole("link", { name: "Open the undo" }).getAttribute("href")).toBe(
      `/repos/${REPO}/activity?op=undone0000000001`,
    );
  });

  it("no passkey at the start", async () => {
    const authenticator = installAuthenticator();
    const { oplog } = await setup((oplog) => {
      withPasskey(oplog);
      oplog.startUndo = daemonError(Code.FailedPrecondition, {
        reason: "PASSKEY_REQUIRED",
        metadata: { identity: "ann", has_passkey: "false" },
      });
    });
    await clickUndo();
    expect(within(pane()).getByText(/takes a touch of one of your passkeys/)).toBeTruthy();
    expect(within(pane()).getByRole("link", { name: "Add a passkey" }).getAttribute("href")).toBe(
      "/passkeys",
    );
    expect(authenticator.gets).toHaveLength(0);
    expect(oplog.undoCalls).toHaveLength(0);
  });

  it("says what it rebased", async () => {
    installAuthenticator();
    await setup((oplog) => {
      withPasskey(oplog);
      oplog.undo = create(UndoOperationResponseSchema, {
        operation: create(OperationSchema, { id: "undone0000000001", repoId: REPO }),
        dependents: [
          create(UndoneDependentSchema, { changeId: "c1".padEnd(32, "0"), marked: true }),
          create(UndoneDependentSchema, { changeId: "c2".padEnd(32, "0"), marked: true }),
        ],
      });
    });
    await clickUndo();
    expect(
      within(pane()).getByText(/Rebased 2 changes built on it; their owners were told\./),
    ).toBeTruthy();
  });

  it("nothing to undo", async () => {
    installAuthenticator();
    const { oplog } = await setup(withPasskey);
    await clickUndo();
    expect(oplog.undoCalls).toHaveLength(1);
    expect(within(pane()).getByText("Nothing to undo: it is already reverted.")).toBeTruthy();
  });

  it("later work is listed", async () => {
    installAuthenticator();
    const { oplog, ops } = await setup((oplog, ops) => {
      withPasskey(oplog);
      ops[0]!.effects = create(OperationEffectsSchema, {
        changes: [{ changeId: "c1".padEnd(32, "0") }],
      });
      oplog.undo = daemonError(Code.FailedPrecondition, {
        reason: "OPERATION_SUPERSEDED",
        hint: "undo them first",
      });
    });
    await clickUndo();
    expect(within(pane()).getByText(/^Later operations changed what it did\./)).toBeTruthy();
    const later = await waitFor(() => {
      const found = oplog.listCalls.find((call) => call.filter?.changes.length);
      expect(found).toBeDefined();
      return found;
    });
    await flush();
    expect(later?.filter?.changes).toEqual(["c1".padEnd(32, "0")]);
    expect(later?.endedAfter).toEqual(ops[0]!.endedAt);
    expect(later?.pageSize).toBe(20);
    const links = within(pane())
      .getAllByRole("link")
      .map((link) => link.getAttribute("href"));
    expect(links).toContain(`/repos/${REPO}/activity?op=${ops[1]!.id}`);
    expect(undoButton()).toBeTruthy();
  });

  it("never undone", async () => {
    installAuthenticator();
    await setup((oplog, ops) => {
      withPasskey(oplog);
      ops[0]!.kind = OperationKind.LAND;
    });
    expect(
      within(pane()).getByText(/^Not undone from here: A landing moved its destination/),
    ).toBeTruthy();
    expect(undoButton()).toBeNull();
    cleanup();
    await setup((oplog, ops) => {
      withPasskey(oplog);
      ops[0]!.kind = OperationKind.TRANSITION;
      ops[0]!.transitions = [
        create(ChangeTransitionSchema, {
          changeId: "c1".padEnd(32, "0"),
          cause: TransitionCause.OBSERVED,
          to: LifecycleState.LANDED,
        }),
      ];
    });
    expect(
      within(pane()).getByText(/^Not undone from here: It records a landing seen/),
    ).toBeTruthy();
    expect(undoButton()).toBeNull();
  });

  it("an undo that would take a landing back is not offered again", async () => {
    installAuthenticator();
    const { oplog } = await setup((oplog) => {
      withPasskey(oplog);
      oplog.undo = daemonError(Code.InvalidArgument, {
        reason: "OPERATION_NOT_UNDOABLE",
        metadata: { bookmark: "release" },
      });
    });
    await clickUndo();
    expect(oplog.undoCalls).toHaveLength(1);
    expect(
      within(pane()).getByText(
        "Not undone: It would take back what landed on release, and a landing is never undone. Land a change that reverses it instead.",
      ),
    ).toBeTruthy();
    expect(undoButton()).toBeNull();
  });

  it("the plan hides Undo for a landing", async () => {
    const authenticator = installAuthenticator();
    const { oplog } = await setup((oplog) => {
      withPasskey(oplog);
      oplog.plan = refuses({
        reason: "OPERATION_NOT_UNDOABLE",
        metadata: { bookmark: "main", moved_off: "false" },
      });
    });
    await waitFor(() => {
      expect(
        within(pane()).getByText(/^Not undone from here: It would take back what landed on main/),
      ).toBeTruthy();
    });
    expect(undoButton()).toBeNull();
    expect(authenticator.gets).toHaveLength(0);
    expect(oplog.undoCalls).toHaveLength(0);
    expect(oplog.planUndoCalls).toHaveLength(1);
    cleanup();
    await setup((oplog) => {
      withPasskey(oplog);
      oplog.plan = refuses({
        reason: "OPERATION_NOT_UNDOABLE",
        metadata: { bookmark: "release", moved_off: "true" },
      });
    });
    await waitFor(() => {
      expect(
        within(pane()).getByText(
          /^Not undone from here: release no longer holds what this operation made/,
        ),
      ).toBeTruthy();
    });
    expect(undoButton()).toBeNull();
    expect(authenticator.gets).toHaveLength(0);
  });

  it("later work is listed before any touch", async () => {
    const authenticator = installAuthenticator();
    const { oplog, ops } = await setup((oplog, ops) => {
      withPasskey(oplog);
      ops[0]!.effects = create(OperationEffectsSchema, {
        changes: [{ changeId: "c1".padEnd(32, "0") }],
      });
      oplog.plan = refuses({ reason: "OPERATION_SUPERSEDED" });
    });
    await waitFor(() => {
      expect(within(pane()).getByText(/^Later operations changed what it did\./)).toBeTruthy();
    });
    const later = await waitFor(() => {
      const found = oplog.listCalls.find((call) => call.filter?.changes.length);
      expect(found).toBeDefined();
      return found;
    });
    expect(later?.filter?.changes).toEqual(["c1".padEnd(32, "0")]);
    expect(
      within(pane())
        .getAllByRole("link")
        .map((link) => link.getAttribute("href")),
    ).toContain(`/repos/${REPO}/activity?op=${ops[1]!.id}`);
    expect(undoButton()).toBeNull();
    expect(authenticator.gets).toHaveLength(0);
    expect(oplog.undoCalls).toHaveLength(0);
  });

  it("a failed plan offers Undo", async () => {
    installAuthenticator();
    const { oplog } = await setup((oplog) => {
      withPasskey(oplog);
      oplog.plan = daemonError(Code.Unavailable, { hint: "not now" });
    });
    await waitFor(() => {
      expect(undoButton()).toBeTruthy();
    });
    expect(oplog.planUndoCalls).toHaveLength(1);
  });

  it("a cancelled prompt", async () => {
    const authenticator = installAuthenticator();
    const { oplog } = await setup(withPasskey);
    authenticator.refuse("NotAllowedError");
    await clickUndo();
    expect(within(pane()).getByText(/^Cancelled: the passkey prompt was dismissed/)).toBeTruthy();
    expect(oplog.undoCalls).toHaveLength(0);
    expect(undoButton()).toBeTruthy();
  });

  it("read only where it must be", async () => {
    installAuthenticator();
    paired();
    await setup(withPasskey);
    expect(within(pane()).getByText(DEVICE_READS)).toBeTruthy();
    expect(undoButton()).toBeNull();
    cleanup();
    localStorage.clear();
    removeAuthenticator();
    await setup(withPasskey);
    expect(within(pane()).getByText(NO_SUPPORT)).toBeTruthy();
    expect(undoButton()).toBeNull();
  });
});
