// Turning notifications on (R3.40): the switch follows the row the daemon
// stored, not the welcome push's delivery.
import { afterEach, describe, expect, it, vi } from "vitest";
import type { Connection } from "./api/connection";
import { turnOn } from "./push";

const daemon = vi.hoisted(() => ({
  getPushStatus: vi.fn(),
  subscribePush: vi.fn(),
}));
vi.mock("./api/connection", () => ({ client: () => daemon }));

const SERVER_KEY = new Uint8Array(65).fill(9);
const P256DH = new Uint8Array(65).fill(4);
const AUTH = new Uint8Array(16).fill(2);
const connection = { label: "test" } as unknown as Connection;

function base64url(bytes: Uint8Array): string {
  return btoa(String.fromCharCode(...bytes))
    .replace(/\+/g, "-")
    .replace(/\//g, "_")
    .replace(/=+$/, "");
}

let restore: (() => void)[] = [];
/** Replaces a property for the test, then puts the property back. */
function replace(target: object, key: string, value: unknown) {
  const original = Object.getOwnPropertyDescriptor(target, key);
  Object.defineProperty(target, key, { configurable: true, value });
  restore.push(() => {
    if (original) Object.defineProperty(target, key, original);
    else Reflect.deleteProperty(target, key);
  });
}

/** The page a Home Screen app runs on, with a browser that subscribes. */
function page() {
  const subscription = {
    endpoint: "https://push.example/device",
    toJSON: () => ({ keys: { p256dh: base64url(P256DH), auth: base64url(AUTH) } }),
  };
  const pushManager = {
    getSubscription: vi.fn(async () => null),
    subscribe: vi.fn(async () => subscription),
  };
  replace(navigator, "serviceWorker", {
    register: vi.fn(async () => ({ pushManager })),
  });
  replace(window, "location", { protocol: "https:" });
  vi.stubGlobal("PushManager", {});
  vi.stubGlobal("Notification", { requestPermission: vi.fn(async () => "granted") });
  vi.stubGlobal("matchMedia", (query: string) => ({
    matches: query === "(display-mode: standalone)",
  }));
  daemon.getPushStatus.mockResolvedValue({
    available: true,
    applicationServerKey: base64url(SERVER_KEY),
    subscribed: false,
  });
  return pushManager;
}

afterEach(() => {
  for (const one of restore.reverse()) one();
  restore = [];
  vi.unstubAllGlobals();
  daemon.getPushStatus.mockReset();
  daemon.subscribePush.mockReset();
});

describe("turning notifications on", () => {
  it("shows on once the daemon stored the row, though the welcome push was refused", async () => {
    const pushManager = page();
    daemon.subscribePush.mockResolvedValue({
      subscription: { id: "psh_0011223344556677", endpoint: "https://push.example/device" },
      welcome: { status: 403, error: "The push service refused it (HTTP 403)" },
      message: "",
    });

    await expect(turnOn(connection)).resolves.toEqual({
      on: true,
      message: "Notifications are on",
    });
    expect(pushManager.subscribe).toHaveBeenCalledWith({
      userVisibleOnly: true,
      applicationServerKey: SERVER_KEY,
    });
    expect(daemon.subscribePush).toHaveBeenCalledWith({
      endpoint: "https://push.example/device",
      p256dh: P256DH,
      auth: AUTH,
    });
  });

  it("shows off when the daemon stored no row, though the welcome push was accepted", async () => {
    page();
    daemon.subscribePush.mockResolvedValue({
      subscription: undefined,
      welcome: { status: 201, error: "" },
      message: "",
    });

    await expect(turnOn(connection)).resolves.toEqual({
      on: false,
      message: "Notifications could not start.",
    });
  });
});
