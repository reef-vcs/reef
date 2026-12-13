// The service worker (R3.40, ADR 0119): offline navigations, and the push a
// browser without declarative notifications shows. It caches nothing, opens
// no CacheStorage, and never touches an API call or an asset.
import { target } from "./push-target";

interface Scope {
  skipWaiting(): Promise<void>;
  clients: {
    claim(): Promise<void>;
    matchAll(options: { type: "window"; includeUncontrolled: boolean }): Promise<Opened[]>;
    openWindow(url: string): Promise<unknown>;
  };
  registration: { showNotification(title: string, options?: NotificationOptions): Promise<void> };
  location: Location;
  addEventListener(type: string, listener: (event: unknown) => void): void;
}
type Extendable = { waitUntil(promise: Promise<unknown>): void };
type Fetched = Extendable & {
  request: Request;
  respondWith(response: Response | Promise<Response>): void;
};
type Pushed = Extendable & { data: { json(): unknown } | null };
type Clicked = Extendable & { notification: Notification };
type Opened = { focus(): Promise<unknown>; navigate(url: string): Promise<unknown> };
const worker = self as unknown as Scope;

worker.addEventListener("install", () => {
  void worker.skipWaiting();
});

worker.addEventListener("activate", (event) => {
  (event as Extendable).waitUntil(worker.clients.claim());
});

worker.addEventListener("fetch", (event) => {
  const fetched = event as Fetched;
  if (fetched.request.mode !== "navigate") return;
  fetched.respondWith(
    fetch(fetched.request).catch(
      () =>
        new Response(offline(fetched.request.url), {
          status: 503,
          headers: { "content-type": "text/html; charset=utf-8" },
        }),
    ),
  );
});

worker.addEventListener("push", (event) => {
  const pushed = event as Pushed;
  let raw: unknown;
  try {
    raw = pushed.data?.json();
  } catch {
    return;
  }
  const shown = parse(raw);
  if (!shown) return;
  pushed.waitUntil(
    worker.registration.showNotification(shown.title, {
      body: shown.body,
      data: { navigate: shown.navigate },
    }),
  );
});

worker.addEventListener("notificationclick", (event) => {
  const clicked = event as Clicked;
  clicked.notification.close();
  const data: unknown = clicked.notification.data;
  const open = target(record(data) ? data.navigate : undefined, worker.location.origin);
  clicked.waitUntil(
    (async () => {
      for (const client of await worker.clients.matchAll({
        type: "window",
        includeUncontrolled: true,
      })) {
        await client.focus();
        await client.navigate(open);
        return;
      }
      await worker.clients.openWindow(open);
    })(),
  );
});

function record(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

function parse(value: unknown): { title: string; body: string; navigate: string } | null {
  if (!record(value) || !record(value.notification)) return null;
  const notification = value.notification;
  if (typeof notification.title !== "string") return null;
  return {
    title: notification.title,
    body: typeof notification.body === "string" ? notification.body : "Reef",
    navigate: typeof notification.navigate === "string" ? notification.navigate : "/",
  };
}

function escape(text: string): string {
  return text.replace(/[&<>"']/g, (character) => `&#${character.charCodeAt(0)};`);
}

function offline(url: string): string {
  return `<!doctype html><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Cannot reach Reef</title><style>body{font:16px system-ui;margin:2rem;line-height:1.5}a{color:#0a6}</style><main><h1>Cannot reach Reef</h1><p>${escape(worker.location.host)}</p><p>Check the VPN, or that the Mac is awake.</p><p><a href="${escape(url)}">Retry</a></p></main>`;
}
