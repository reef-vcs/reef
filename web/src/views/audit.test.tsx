// R3.37 test 19: the Audit page over an in-memory daemon. It shows a
// file's spans, the selected change's record, instruction, landing and
// evidence, links the landing's operation, and lists a symbol's changes.
import { Code } from "@connectrpc/connect";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { Live } from "../live/share";
import type { OperationWindow } from "../log/window";
import { daemonError, immediateFrames, settle } from "../test/fakes";
import { FakeRepoDaemon, REPO } from "../test/smartlog-daemon";
import { act, cleanup, fireEvent, render, screen, waitFor } from "../test/testing-library";
import { useSearch } from "../ui/router";
import { Audit } from "./Audit";
import { auditParams, type AuditParams } from "./audit-route";

afterEach(cleanup);

const subscribe = () => () => undefined;
const snapshot = { records: [{ id: "op00000000000001" }] };

function setup(query: string, configure?: (daemon: FakeRepoDaemon) => void) {
  window.history.replaceState(null, "", `/repos/${REPO}/audit?${query}`);
  const daemon = new FakeRepoDaemon();
  configure?.(daemon);
  const win = { subscribe, getSnapshot: () => snapshot } as unknown as OperationWindow;
  const onSessionInvalid = vi.fn();
  function Harness() {
    const params = auditParams(REPO, useSearch());
    return (
      <Audit
        connection={daemon.connection()}
        live={{} as Live}
        frame={immediateFrames}
        onSessionInvalid={onSessionInvalid}
        window={win}
        params={params}
      />
    );
  }
  render(<Harness />);
  return { daemon, onSessionInvalid };
}

async function flush() {
  await act(async () => {
    await settle(60);
  });
}

describe("Audit", () => {
  it("shows a file's spans and the selected change's card", async () => {
    setup("path=lib.py");
    await flush();
    expect(screen.getByText(/def parse/)).toBeTruthy();
    expect(screen.getByText(/return x\.strip/)).toBeTruthy();

    fireEvent.click(screen.getAllByText("bbbbbbbb")[0]!);
    await flush();
    expect(screen.getByText("example/model-y")).toBeTruthy();
    expect(screen.getByText("T-2")).toBeTruthy();
    const comment = screen.getByText("also handle <b>None</b>");
    expect(comment).toBeTruthy();
    expect(document.querySelector("b")).toBeNull();
    expect(screen.getByText("main")).toBeTruthy();
    expect(screen.getByRole("link", { name: "operation" }).getAttribute("href")).toBe(
      `/repos/${REPO}/activity?op=op00000000000001`,
    );
  });

  it("lists a symbol's changes", async () => {
    setup("symbol=parse");
    await flush();
    expect(screen.getAllByText("touch").length).toBeGreaterThan(0);
    expect(screen.getAllByText("strip x").length).toBeGreaterThan(0);
  });

  it("shows an INVALID_LINES answer's message", async () => {
    setup("path=lib.py&lines=6", (daemon) => {
      daemon.failExplain = daemonError(
        Code.InvalidArgument,
        { reason: "INVALID_LINES" },
        "lines 6-6 are not in lib.py",
      );
    });
    await flush();
    const alert = screen.getByRole("alert");
    expect(alert.textContent).toContain("lines 6-6 are not in lib.py");
  });

  it("reads once more for an operation during a read, and not for a re-render", async () => {
    const daemon = new FakeRepoDaemon();
    let release: () => void = () => undefined;
    daemon.holdExplain = new Promise<void>((resolve) => {
      release = resolve;
    });
    const listeners = new Set<() => void>();
    let snapshot = { records: [{ id: "op00000000000001" }] };
    const win = {
      subscribe: (listener: () => void) => {
        listeners.add(listener);
        return () => listeners.delete(listener);
      },
      getSnapshot: () => snapshot,
    } as unknown as OperationWindow;
    const onSessionInvalid = vi.fn();
    const connection = daemon.connection();
    function Page({ params }: { params: AuditParams }) {
      return (
        <Audit
          connection={connection}
          live={{} as Live}
          frame={immediateFrames}
          onSessionInvalid={onSessionInvalid}
          window={win}
          params={params}
        />
      );
    }
    const view = render(<Page params={auditParams(REPO, "path=lib.py")} />);
    await flush();
    expect(daemon.explainCalls).toBe(1);

    act(() => {
      snapshot = { records: [{ id: "op00000000000002" }] };
      for (const listener of listeners) listener();
    });
    release();
    // Paced: the trailing read follows the one in flight, 250 ms later.
    await waitFor(() => {
      expect(daemon.explainCalls).toBe(2);
    });

    // A new params object with the same key asks for nothing.
    view.rerender(<Page params={auditParams(REPO, "path=lib.py")} />);
    await flush();
    expect(daemon.explainCalls).toBe(2);
  });
});
