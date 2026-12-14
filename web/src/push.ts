// Web Push on a paired phone (R3.40, ADR 0119): the service worker's
// registration, the subscription, and its re-subscription when the daemon's
// VAPID key changes. The daemon is the only sender; this page only holds the
// browser's subscription and tells the daemon about it.
import { client, type Connection } from "./api/connection";
import { PushService } from "./gen/reef/api/v1/push_pb";

/** Whether this browser could show a push at all. */
export function pushSupported(): boolean {
  return "serviceWorker" in navigator && "PushManager" in window;
}

/** Whether the page is the Home Screen app, the only place a worker may register. */
export function installed(): boolean {
  return (
    window.location.protocol === "https:" && window.matchMedia("(display-mode: standalone)").matches
  );
}

function decode(value: string): Uint8Array<ArrayBuffer> {
  const text = value.replace(/-/g, "+").replace(/_/g, "/");
  const padded = text + "=".repeat((4 - (text.length % 4)) % 4);
  const raw = atob(padded);
  const bytes = new Uint8Array(new ArrayBuffer(raw.length));
  for (let index = 0; index < raw.length; index += 1) bytes[index] = raw.charCodeAt(index);
  return bytes;
}

function same(left: Uint8Array<ArrayBuffer> | null, right: Uint8Array<ArrayBuffer>): boolean {
  return (
    left !== null &&
    left.length === right.length &&
    left.every((byte, index) => byte === right[index])
  );
}

function keyOf(subscription: PushSubscription | null): Uint8Array<ArrayBuffer> | null {
  const key = subscription?.options.applicationServerKey;
  if (!key) return null;
  return new Uint8Array(key);
}

async function worker(): Promise<ServiceWorkerRegistration> {
  return navigator.serviceWorker.register("/sw.js", { scope: "/", updateViaCache: "none" });
}

export async function status(connection: Connection) {
  return client(connection, PushService).getPushStatus({});
}

/** What a subscription left behind: the daemon's row, and the welcome's words. */
interface Subscribed {
  on: boolean;
  message: string;
}

async function subscribe(
  connection: Connection,
  registration: ServiceWorkerRegistration,
  serverKey: Uint8Array<ArrayBuffer>,
): Promise<Subscribed> {
  const existing = await registration.pushManager.getSubscription();
  if (existing && !same(keyOf(existing), serverKey)) await existing.unsubscribe();
  const subscription =
    (await registration.pushManager.getSubscription()) ??
    (await registration.pushManager.subscribe({
      userVisibleOnly: true,
      applicationServerKey: serverKey,
    }));
  const keys = subscription.toJSON().keys;
  if (!keys?.p256dh || !keys.auth) return { on: false, message: "The browser gave no keys." };
  const answer = await client(connection, PushService).subscribePush({
    endpoint: subscription.endpoint,
    p256dh: decode(keys.p256dh),
    auth: decode(keys.auth),
  });
  // The row is what notifications hang on. The welcome's delivery is a
  // message, not the answer: a push service that refused it leaves the row.
  return {
    on: answer.subscription != null,
    message:
      answer.message ||
      (answer.subscription != null ? "Notifications are on" : "Notifications could not start."),
  };
}

/** Turns notifications on, as the person's tap. */
export async function turnOn(connection: Connection): Promise<Subscribed> {
  if (!pushSupported()) return { on: false, message: "This browser has no notifications." };
  if (!installed()) return { on: false, message: "Add Reef to the Home Screen first." };
  const permission = await Notification.requestPermission();
  if (permission !== "granted")
    return { on: false, message: "Notifications are blocked in Settings." };
  const answer = await status(connection);
  if (!answer.available)
    return { on: false, message: answer.message || "Notifications are off on this daemon." };
  return subscribe(connection, await worker(), decode(answer.applicationServerKey));
}

/** Turns notifications off, and forgets the subscription on the daemon. */
export async function turnOff(connection: Connection): Promise<void> {
  const registration = await navigator.serviceWorker.getRegistration("/");
  const subscription = await registration?.pushManager.getSubscription();
  await subscription?.unsubscribe();
  await client(connection, PushService).unsubscribePush({});
}

/**
 * At each open: the subscription's key is the daemon's, or it is made again.
 * A restored daemon has a new key, and the old subscription is unusable.
 */
export async function refresh(connection: Connection): Promise<void> {
  if (!pushSupported() || !installed() || Notification.permission !== "granted") return;
  const answer = await status(connection);
  if (!answer.available) {
    // Push is off on the daemon: no worker stays to outlive it.
    const registrations = await navigator.serviceWorker.getRegistrations();
    await Promise.all(registrations.map((one) => one.unregister()));
    return;
  }
  const registration = await navigator.serviceWorker.getRegistration("/");
  const subscription = await registration?.pushManager.getSubscription();
  if (!answer.subscribed) {
    if (!subscription) return;
    await subscription.unsubscribe();
    await subscribe(
      connection,
      registration ?? (await worker()),
      decode(answer.applicationServerKey),
    );
    return;
  }
  const wanted = decode(answer.applicationServerKey);
  if (subscription && same(keyOf(subscription), wanted)) return;
  await subscribe(connection, registration ?? (await worker()), wanted);
}
