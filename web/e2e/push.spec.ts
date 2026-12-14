// The service worker (R3.40, test 47): a failed navigation answers a page of
// its own, it caches nothing, an API call is never intercepted, and a push
// shows the daemon's words.
import { expect, test } from "./reef";

test("the service worker serves the offline page and shows a push", async ({
  browser,
  browserName,
  reef,
}) => {
  test.skip(browserName !== "chromium", "the Push API's worker is checked in Chromium");
  const origin = await reef.serveRemote();
  // A worker script's fetch needs the browser's own certificate exception;
  // `ignoreHTTPSErrors` does not cover it.
  const secure = await browser.browserType().launch({ args: ["--ignore-certificate-errors"] });
  const context = await secure.newContext({
    ignoreHTTPSErrors: true,
    baseURL: origin,
    permissions: ["notifications"],
  });
  try {
    const page = await context.newPage();
    await page.goto("/");
    await page.evaluate(async () => {
      await navigator.serviceWorker.register("/sw.js", { scope: "/" });
      await navigator.serviceWorker.ready;
    });
    await page.reload();
    await expect
      .poll(() => page.evaluate(() => navigator.serviceWorker.controller !== null))
      .toBe(true);

    // It caches nothing.
    expect(await page.evaluate(async () => (await caches.keys()).length)).toBe(0);

    // An API call is not a navigation, so it goes to the daemon.
    const status = await page.evaluate(() =>
      fetch("/reef.api.v1.DaemonService/GetDaemonStatus", {
        method: "POST",
        headers: { "content-type": "application/grpc-web+proto" },
        body: new Uint8Array([0, 0, 0, 0, 0]),
      }).then((response) => response.status),
    );
    expect(status).not.toBe(503);

    // A navigation with no daemon gets the worker's page.
    await context.setOffline(true);
    const offline = await page.goto("/repos/a3dda866/items/help:x");
    expect(offline?.status()).toBe(503);
    await expect(page.getByRole("heading", { name: "Cannot reach Reef" })).toBeVisible();
    await expect(page.getByRole("link", { name: "Retry" })).toBeVisible();
    await context.setOffline(false);

    // A push shows the notification the daemon wrote.
    const worker = context.serviceWorkers()[0] ?? (await context.waitForEvent("serviceworker"));
    // A push, as the browser delivers it. `showNotification` is stubbed:
    // headless Chromium denies the notification permission, and the words
    // and the target are what this test can hold.
    const shown = await worker.evaluate(async () => {
      const message = {
        web_push: 8030,
        notification: {
          title: "Needs a sign-off",
          body: "reef",
          navigate: "https://evil.example/steal",
        },
      };
      const scope = self as unknown as {
        registration: {
          showNotification: (
            title: string,
            options?: { data?: { navigate?: string } },
          ) => Promise<void>;
        };
        dispatchEvent(event: Event): boolean;
      };
      const seen: { title: string; navigate: string }[] = [];
      scope.registration.showNotification = (title, options) => {
        seen.push({ title, navigate: options?.data?.navigate ?? "" });
        return Promise.resolve();
      };
      scope.dispatchEvent(new MessageEvent("push", { data: { json: () => message } }));
      await Promise.resolve();
      return seen;
    });
    expect(shown).toEqual([{ title: "Needs a sign-off", navigate: "https://evil.example/steal" }]);

    // A tap opens the page it names, and only this origin's. `openWindow` is
    // stubbed: what a tap does with no window in front is the browser's.
    const tapped = await worker.evaluate(async (origin: string) => {
      const scope = self as unknown as {
        clients: { openWindow(url: string): Promise<unknown> };
        dispatchEvent(event: Event): boolean;
      };
      const opened: string[] = [];
      // A browser opens the window and takes the event's `waitUntil` while the
      // event runs: the tap's user activation is gone after an await, and
      // `waitUntil` after the event returns throws. `returned` marks where the
      // event ends, so a call moved into a later microtask or task is caught.
      let returned = false;
      let lateOpens = 0;
      let lateWaits = 0;
      scope.clients.openWindow = (url: string) => {
        if (returned) lateOpens += 1;
        opened.push(url);
        return Promise.resolve(null);
      };
      // A worker cannot construct a `Notification`, which a real
      // `NotificationEvent` converts its `notification` to, so the event
      // carries the two things the handler reads.
      const waits: Promise<unknown>[] = [];
      let closed = 0;
      const tap = (navigate: string) => {
        returned = false;
        const event = Object.assign(new Event("notificationclick"), {
          notification: {
            data: { navigate },
            close: () => {
              closed += 1;
            },
          },
          waitUntil: (promise: Promise<unknown>) => {
            if (returned) lateWaits += 1;
            waits.push(promise);
          },
        });
        scope.dispatchEvent(event);
        returned = true;
      };
      tap(`${origin}/repos/reef/proposals/prp_01`);
      tap("https://evil.example/steal");
      await Promise.all(waits);
      return { opened, closed, lateOpens, lateWaits };
    }, origin);
    expect(tapped.opened).toEqual([`${origin}/repos/reef/proposals/prp_01`, `${origin}/`]);
    expect(tapped.closed).toBe(2);
    expect(tapped.lateOpens).toBe(0);
    expect(tapped.lateWaits).toBe(0);
  } finally {
    await secure.close();
  }
});
