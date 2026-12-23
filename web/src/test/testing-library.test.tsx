// #654: Preact's hooks schedule after-paint effects with requestAnimationFrame
// and a 35 ms setTimeout fallback. A render outside `act` at the end of a test
// file left that timer queued past jsdom's teardown, where it threw on the
// removed cancelAnimationFrame.
import { useEffect, useState } from "react";
import { afterEach, expect, it, vi } from "vitest";
import { cleanup, render } from "./testing-library";

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

it("drains a render's after-paint effects without leaving a timer", async () => {
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
  let effects = 0;
  let update = () => undefined;
  function Counter() {
    const [count, setCount] = useState(0);
    update = () => {
      setCount(1);
    };
    useEffect(() => {
      effects += 1;
    }, [count]);
    return <span>{count}</span>;
  }
  render(<Counter />);
  expect(effects).toBe(1);

  update();
  await Promise.resolve();
  await Promise.resolve();
  expect(vi.getTimerCount()).toBe(0);
  expect(effects).toBe(2);
});
