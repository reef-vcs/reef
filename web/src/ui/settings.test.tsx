// The Notifications switch (R3.40): a tap the daemon stored shows as on, and
// the first read of the row comes after the refresh that stores it.
import { afterEach, describe, expect, it, vi } from "vitest";
import type { Connection } from "../api/connection";
import { paired } from "../test/paired";
import { act, cleanup, fireEvent, render, screen } from "../test/testing-library";
import { Settings } from "./Settings";

const push = vi.hoisted(() => ({
  installed: vi.fn(() => true),
  pushSupported: vi.fn(() => true),
  refresh: vi.fn(() => Promise.resolve()),
  status: vi.fn(),
  turnOff: vi.fn(() => Promise.resolve()),
  turnOn: vi.fn(),
}));
vi.mock("../push", () => push);

const connection = { label: "test" } as unknown as Connection;

afterEach(() => {
  cleanup();
  push.refresh.mockReset().mockImplementation(() => Promise.resolve());
  push.status.mockReset();
  push.turnOff.mockReset().mockImplementation(() => Promise.resolve());
  push.turnOn.mockReset();
});

/** Settings open, with its Notifications switch. */
async function openSettings() {
  paired();
  window.history.replaceState(null, "", "/states");
  render(<Settings status={null} connection={connection} />);
  await act(() => {
    screen.getByRole("button", { name: "Settings" }).click();
  });
  return screen.getByRole<HTMLButtonElement>("switch", { name: "Notifications" });
}

/** The switch's `aria-checked`, which says "true" when it shows on. */
function checked(): string | null {
  return screen.getByRole("switch", { name: "Notifications" }).getAttribute("aria-checked");
}

describe("the Notifications switch", () => {
  it("shows on once a tap subscribed, though the read after it fails", async () => {
    push.status
      .mockResolvedValueOnce({ available: true, subscribed: false })
      .mockRejectedValueOnce(new TypeError("Failed to fetch"));
    push.turnOn.mockResolvedValue({ on: true, message: "Notifications are on" });
    const toggle = await openSettings();
    expect(toggle.disabled).toBe(false);
    await act(() => {
      fireEvent.click(toggle);
    });
    expect(checked()).toBe("true");
    expect(screen.getByText("Notifications are on")).toBeTruthy();
  });

  it("reads the row after the refresh that stores it, not beside it", async () => {
    let stored = false;
    // The refresh stores the row a task in; a read started beside it answers
    // before the row is there, which is the phone's slow subscribe.
    push.refresh.mockImplementation(async () => {
      await Promise.resolve();
      stored = true;
    });
    push.status.mockImplementation(async () => ({ available: true, subscribed: stored }));
    await openSettings();
    await act(() => Promise.resolve());
    expect(checked()).toBe("true");
  });

  it("does not write a replaced connection's answer over the new one's", async () => {
    const first = { label: "first" } as unknown as Connection;
    const second = { label: "second" } as unknown as Connection;
    let answerFirst: (value: { available: boolean; subscribed: boolean }) => void = () => undefined;
    push.status.mockImplementation((which: Connection) =>
      which === first
        ? new Promise((resolve) => {
            answerFirst = resolve;
          })
        : new Promise(() => undefined),
    );
    paired();
    window.history.replaceState(null, "", "/states");
    const view = render(<Settings status={null} connection={first} />);
    await act(() => {
      screen.getByRole("button", { name: "Settings" }).click();
    });
    view.rerender(<Settings status={null} connection={second} />);
    // The first run's read lands after the second run began.
    await act(() => {
      answerFirst({ available: true, subscribed: true });
    });
    expect(checked()).toBe("false");
  });
});
