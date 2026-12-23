// A phone's needs-you-now push (R3.40, #668): the daemon encrypts a proposal
// waiting on its person's sign-off to the phone's subscription keys, the
// fixture's TLS push server captures the body, the service worker receives
// the decrypted message, shows the notification, its click opens the
// proposal, and the phone's pinned passkey lands it. Chromium only: the
// virtual authenticator and CDP push delivery are Chromium's, and headless
// Chromium has no notification permission, so showing and opening are
// stubbed as in push.spec.ts.
import { execFile } from "node:child_process";
import { createDecipheriv, createHmac, randomBytes, webcrypto } from "node:crypto";
import { mkdir, readFile, writeFile } from "node:fs/promises";
import { createServer as createHttpsServer } from "node:https";
import type { IncomingHttpHeaders } from "node:http";
import { join } from "node:path";
import { promisify } from "node:util";
import type { CDPSession, Page } from "@playwright/test";
import { Authenticator, webAuthn } from "./passkey";
import { expect, test, type Reef } from "./reef";

const AGENT = "claude@e2e";
const PUSH_ENDPOINT = "https://fcm.googleapis.com/wp/reef-e2e";
const PUSH_PATH = new URL(PUSH_ENDPOINT).pathname;

const reviewed = (identity: string) => `version = 1

[owners]
identities = ["${identity}"]

[[signoff]]
name = "review"
identities = ["${identity}"]
`;

test.use({ viewport: { width: 375, height: 812 }, policy: { text: reviewed } });

const run = promisify(execFile);

interface CapturedPush {
  path: string;
  headers: IncomingHttpHeaders;
  body: Buffer;
}

interface PushServer {
  ca: string;
  port: number;
  requests: CapturedPush[];
  close(): Promise<void>;
}

/** A TLS push server on loopback with a CA of its own, as push.rs's test server. */
async function startPushServer(root: string): Promise<PushServer> {
  const dir = join(root, "test-push");
  await mkdir(dir, { recursive: true });
  const openssl = async (args: string[]) => {
    await run("openssl", args, { cwd: dir, timeout: 30_000 });
  };
  await openssl([
    "req",
    "-x509",
    "-newkey",
    "rsa:2048",
    "-nodes",
    "-subj",
    "/CN=Reef E2E Push CA",
    "-keyout",
    "ca.key",
    "-out",
    "ca.pem",
    "-days",
    "2",
    "-addext",
    "basicConstraints=critical,CA:TRUE",
    "-addext",
    "keyUsage=critical,keyCertSign",
  ]);
  await openssl([
    "req",
    "-new",
    "-newkey",
    "rsa:2048",
    "-nodes",
    "-subj",
    "/CN=fcm.googleapis.com",
    "-keyout",
    "leaf.key",
    "-out",
    "leaf.csr",
  ]);
  await writeFile(
    join(dir, "ext.cnf"),
    "subjectAltName=DNS:fcm.googleapis.com\nbasicConstraints=CA:FALSE\nkeyUsage=digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\n",
  );
  await openssl([
    "x509",
    "-req",
    "-in",
    "leaf.csr",
    "-CA",
    "ca.pem",
    "-CAkey",
    "ca.key",
    "-CAcreateserial",
    "-out",
    "leaf.pem",
    "-days",
    "2",
    "-extfile",
    "ext.cnf",
  ]);
  const requests: CapturedPush[] = [];
  const server = createHttpsServer(
    {
      cert: await readFile(join(dir, "leaf.pem")),
      key: await readFile(join(dir, "leaf.key")),
    },
    (request, response) => {
      const chunks: Buffer[] = [];
      request.on("data", (chunk: Buffer) => {
        chunks.push(chunk);
      });
      request.on("end", () => {
        requests.push({
          path: request.url ?? "/",
          headers: request.headers,
          body: Buffer.concat(chunks),
        });
        response.writeHead(201, { "content-length": "0" });
        response.end();
      });
    },
  );
  await new Promise<void>((resolve) => {
    server.listen(0, "127.0.0.1", resolve);
  });
  const address = server.address();
  if (!address || typeof address === "string") throw new Error("the push server has no port");
  return {
    ca: join(dir, "ca.pem"),
    port: address.port,
    requests,
    close: async () => {
      await new Promise<void>((resolve, reject) => {
        server.close((error) => {
          if (error) reject(error);
          else resolve();
        });
      });
    },
  };
}

interface PushKeys {
  privateKey: webcrypto.CryptoKey;
  publicKey: Uint8Array;
  auth: Uint8Array;
}

async function pushKeys(): Promise<PushKeys> {
  const pair = await webcrypto.subtle.generateKey({ name: "ECDH", namedCurve: "P-256" }, true, [
    "deriveBits",
  ]);
  const raw = await webcrypto.subtle.exportKey("raw", pair.publicKey);
  return {
    privateKey: pair.privateKey,
    publicKey: new Uint8Array(raw),
    auth: new Uint8Array(randomBytes(16)),
  };
}

const b64url = (bytes: Uint8Array) => Buffer.from(bytes).toString("base64url");

function expand(prk: Buffer, info: Buffer, length: number): Buffer {
  const blocks: Buffer[] = [];
  let filled = 0;
  let previous = Buffer.alloc(0);
  for (let counter = 1; filled < length; counter += 1) {
    const hmac = createHmac("sha256", prk);
    hmac.update(previous);
    hmac.update(info);
    hmac.update(Buffer.from([counter]));
    previous = hmac.digest();
    blocks.push(previous);
    filled += previous.length;
  }
  return Buffer.concat(blocks).subarray(0, length);
}

/** RFC 8291's aes128gcm body, opened with the subscription's private key. */
async function decryptPush(body: Buffer, keys: PushKeys): Promise<string> {
  if (body.length < 21 + 65 + 16) throw new Error("a push shorter than its header");
  const salt = body.subarray(0, 16);
  const recordSize = body.readUInt32BE(16);
  if (recordSize !== 4096) throw new Error(`unexpected record size ${recordSize}`);
  const keyLength = body[20];
  if (keyLength !== 65) throw new Error(`unexpected key length ${String(keyLength)}`);
  const serverPublic = body.subarray(21, 21 + keyLength);
  const record = body.subarray(21 + keyLength);
  const serverKey = await webcrypto.subtle.importKey(
    "raw",
    serverPublic,
    { name: "ECDH", namedCurve: "P-256" },
    false,
    [],
  );
  const shared = Buffer.from(
    await webcrypto.subtle.deriveBits({ name: "ECDH", public: serverKey }, keys.privateKey, 256),
  );
  const keyPrk = createHmac("sha256", keys.auth).update(shared).digest();
  const keyInfo = Buffer.concat([
    Buffer.from("WebPush: info\0", "utf8"),
    Buffer.from(keys.publicKey),
    serverPublic,
  ]);
  const ikm = expand(keyPrk, keyInfo, 32);
  const prk = createHmac("sha256", salt).update(ikm).digest();
  const cek = expand(prk, Buffer.from("Content-Encoding: aes128gcm\0"), 16);
  const nonce = expand(prk, Buffer.from("Content-Encoding: nonce\0"), 12);
  const ciphertext = record.subarray(0, record.length - 16);
  const tag = record.subarray(record.length - 16);
  const decipher = createDecipheriv("aes-128-gcm", cek, nonce);
  decipher.setAuthTag(tag);
  const padded = Buffer.concat([decipher.update(ciphertext), decipher.final()]);
  const end = padded.lastIndexOf(0x02);
  if (end < 0 || padded.subarray(end + 1).some((byte) => byte !== 0)) {
    throw new Error("the push's padding is malformed");
  }
  return padded.subarray(0, end).toString("utf8");
}

async function pushCursorSet(reef: Reef): Promise<boolean> {
  const { DatabaseSync } = await import("node:sqlite");
  let db: InstanceType<typeof DatabaseSync> | null = null;
  try {
    db = new DatabaseSync(join(reef.state, "reef.sqlite3"), { readOnly: true });
    const row = db.prepare("SELECT raised_through FROM push_subscriptions LIMIT 1").get() as
      { raised_through: number | null } | undefined;
    return row !== undefined && row.raised_through !== null;
  } catch {
    return false;
  } finally {
    db?.close();
  }
}

/** Pairs `page` at the daemon's remote address. */
async function pairBrowser(page: Page, reef: Reef) {
  const { code } = (await reef.reef(["remote", "pair", "iphone"])) as { code: string };
  await page.goto("/");
  await page.getByRole("button", { name: "Pair this browser instead" }).click();
  await page.getByLabel("Pairing code").fill(code);
  await page.getByRole("button", { name: "Pair", exact: true }).click();
}

/**
 * Makes headless Chromium behave like a Home Screen app with notifications
 * allowed, and gives PushManager.subscribe the keys the fixture holds.
 */
async function installPhonePush(phone: Page, keys: PushKeys, endpoint: string) {
  const p256dh = b64url(keys.publicKey);
  const auth = b64url(keys.auth);
  await phone.evaluate(
    ({ endpoint, p256dh, auth }) => {
      const original = window.matchMedia.bind(window);
      window.matchMedia = (query: string): MediaQueryList =>
        query.includes("display-mode: standalone")
          ? ({
              matches: true,
              media: query,
              onchange: null,
              addEventListener: () => undefined,
              removeEventListener: () => undefined,
              dispatchEvent: () => false,
            } as unknown as MediaQueryList)
          : original(query);
      Object.defineProperty(Notification, "permission", {
        configurable: true,
        get: () => "granted",
      });
      Notification.requestPermission = () => Promise.resolve("granted");
      PushManager.prototype.subscribe = (options?: PushSubscriptionOptionsInit) => {
        const applicationServerKey = options?.applicationServerKey ?? null;
        const subscription = {
          endpoint,
          options: { userVisibleOnly: true, applicationServerKey },
          toJSON: () => ({ endpoint, expirationTime: null, keys: { p256dh, auth } }),
          unsubscribe: () => Promise.resolve(true),
          getKey: () => Promise.resolve(null),
        };
        return Promise.resolve(subscription as unknown as PushSubscription);
      };
      PushManager.prototype.getSubscription = () => Promise.resolve(null);
    },
    { endpoint, p256dh, auth },
  );
}

interface WorkerPushState {
  shown: { title: string; body: string; navigate: string }[];
  opened: string[];
  closed: number;
}

interface WorkerScope {
  registration: {
    showNotification(
      title: string,
      options?: { body?: string; data?: { navigate?: string } },
    ): Promise<void>;
    getNotifications(): Promise<
      { title: string; body: string; data: { navigate: string }; close(): void }[]
    >;
  };
  clients: { openWindow(url: string): Promise<unknown>; claim(): Promise<void> };
  __reefPush: WorkerPushState;
  dispatchEvent(event: Event): boolean;
}

async function deliverPush(cdp: CDPSession, origin: string, payload: string) {
  const registration = new Promise<string>((resolve) => {
    const onUpdate = (event: { registrations: { registrationId: string; scopeURL: string }[] }) => {
      const found = event.registrations.find((item) => item.scopeURL === `${origin}/`);
      if (found) {
        cdp.off("ServiceWorker.workerRegistrationUpdated", onUpdate);
        resolve(found.registrationId);
      }
    };
    cdp.on("ServiceWorker.workerRegistrationUpdated", onUpdate);
  });
  await cdp.send("ServiceWorker.enable");
  const registrationId = await registration;
  await cdp.send("ServiceWorker.deliverPushMessage", { origin, registrationId, data: payload });
}

test("a phone's needs-you-now push opens the proposal it then approves", async ({
  browser,
  browserName,
  reef,
}) => {
  test.skip(
    browserName !== "chromium",
    "virtual authenticators and CDP push delivery are Chromium's",
  );
  const push = await startPushServer(reef.root);
  reef.useTestPush({ ca: push.ca, port: push.port });
  const origin = await reef.serveRemote();
  // A worker script's fetch needs the browser's own certificate exception.
  const secure = await browser.browserType().launch({ args: ["--ignore-certificate-errors"] });
  const context = await secure.newContext({
    ignoreHTTPSErrors: true,
    viewport: { width: 375, height: 812 },
    baseURL: origin,
    permissions: ["notifications"],
  });
  const phone = await context.newPage();
  try {
    const cdp = await webAuthn(phone);
    const authenticator = await Authenticator.add(cdp);
    const card = phone.getByRole("region", { name: new RegExp(`^${reef.identity}`) });

    await test.step("the phone pairs and adds its passkey", async () => {
      await pairBrowser(phone, reef);
      await expect(phone.locator(".connection")).toHaveText("Live");
      await phone.getByRole("button", { name: "Settings" }).click();
      await phone.getByRole("link", { name: "Passkeys" }).click();
      await card.getByLabel("Label").fill("iPhone Face ID");
      await card.getByRole("button", { name: "Add a passkey" }).click();
      await expect(card.getByText(/must match/)).toBeVisible();
    });

    await test.step("the computer approves the passkey, and a policy pins it", async () => {
      const session = await reef.session();
      const mac = await browser.newPage();
      await mac.goto(session.sessionUrl);
      await mac.goto(`${session.url}passkeys`);
      const waiting = mac.getByRole("region", { name: "Phones waiting" });
      await expect(waiting).toContainText("iphone wants to add “iPhone Face ID”");
      const digits = /\d{3} \d{3}/.exec((await card.getByText(/must match/).textContent()) ?? "");
      await expect(waiting).toContainText(digits?.[0] ?? "no digits on the phone");
      await waiting.getByRole("button", { name: "Approve" }).click();
      await expect(mac.getByRole("status").first()).toContainText("Added “iPhone Face ID”");
      await mac.close();
      await expect(card.getByRole("status")).toHaveText(/^Added “iPhone Face ID”/);

      await card.getByRole("button", { name: "Confirm a passkey to pin" }).click();
      const pins = (await card.locator("pre").textContent()) ?? "";
      expect(pins).toContain(`origin = "${origin}"`);
      const ws = await reef.workspace("pins");
      const commit = await reef.edit(ws, {
        "reef-policy.toml": `${reviewed(reef.identity)}${pins}`,
      });
      await reef.reef(
        ["evidence", "add", "--repo", reef.repo, "-r", commit, "--kind", "signoff"].concat([
          "--result",
          "pass",
          "--actor",
          "human",
        ]),
      );
      await reef.reef(["propose", commit, "--repo", reef.repo, "-m", "pins"]);
      expect(JSON.stringify(await reef.reef(["land", commit, "--repo", reef.repo]))).toContain(
        "landed",
      );
    });

    const keys = await pushKeys();

    await test.step("the phone turns notifications on, and the daemon stores its keys", async () => {
      await installPhonePush(phone, keys, PUSH_ENDPOINT);
      await phone.getByRole("button", { name: "Settings" }).click();
      const toggle = phone
        .getByRole("region", { name: "This phone" })
        .getByRole("switch", { name: "Notifications" });
      await expect(toggle).toBeEnabled();
      await toggle.click();
      let welcome: CapturedPush | undefined;
      try {
        await expect.poll(() => push.requests.length, { timeout: 5_000 }).toBe(1);
        welcome = push.requests[0];
      } catch (error) {
        throw new Error(
          "no push reached the fixture server: reef-daemon must be built with its testing feature (`just web-e2e` does, or `cargo build -p reef-daemon --features testing`), not a plain `cargo build`.",
          { cause: error },
        );
      }
      if (!welcome) throw new Error("the daemon sent no welcome");
      expect(welcome.path).toBe(PUSH_PATH);
      await expect(toggle).toHaveAttribute("aria-checked", "true");
      expect(welcome.headers["content-encoding"]).toBe("aes128gcm");
      const opened = JSON.parse(await decryptPush(welcome.body, keys)) as {
        web_push: number;
        notification: { title: string; body: string; navigate: string };
      };
      expect(opened.web_push).toBe(8030);
      expect(opened.notification).toMatchObject({
        title: "Notifications are on",
        body: "Reef",
        navigate: origin,
      });
      // The first ready board is quiet; wait for its cursor before raising.
      await expect.poll(() => pushCursorSet(reef), { timeout: 30_000 }).toBe(true);
    });

    let itemKey = "";
    let commit = "";
    await test.step("an agent raises a proposal that needs a person's sign-off", async () => {
      const ws = await reef.workspace("feature");
      await reef.edit(ws, { "phone.rs": "pub fn phone() {}\n" });
      await reef.reef(["describe", "--workspace", ws.id, "-m", "Add phone_feature"], {
        agent: AGENT,
      });
      commit = ((await reef.reef(["ws", "snapshot", ws.id])) as { commit_id: string }).commit_id;
      await reef.reef(["propose", commit, "--repo", reef.repo, "-m", "ready"], { agent: AGENT });
      await expect
        .poll(
          async () => {
            const inbox = (await reef.reef(["inbox", "--repo", reef.repo], { quiet: true })) as {
              needs_you_now?: { key: string }[];
            };
            itemKey = inbox.needs_you_now?.[0]?.key ?? "";
            return itemKey;
          },
          { timeout: 30_000 },
        )
        .toMatch(/^proposal:/);
    });

    let navigate = "";
    let plaintext = "";
    let title = "";
    let body = "";
    await test.step("the daemon's push names the proposal", async () => {
      await expect.poll(() => push.requests.length, { timeout: 30_000 }).toBe(2);
      const request = push.requests[1];
      if (!request) throw new Error("the daemon sent no need push");
      expect(request.path).toBe(PUSH_PATH);
      expect(request.headers["content-encoding"]).toBe("aes128gcm");
      plaintext = await decryptPush(request.body, keys);
      const message = JSON.parse(plaintext) as {
        web_push: number;
        notification: { title: string; body: string; navigate: string };
      };
      expect(message.web_push).toBe(8030);
      expect(message.notification.title).toBe(`Needs a sign-off from ${reef.identity}`);
      expect(message.notification.body).toBe("e2e-fixture");
      expect(message.notification.navigate).toBe(`${origin}/repos/${reef.repo}/items/${itemKey}`);
      expect(new URL(message.notification.navigate).origin).toBe(origin);
      title = message.notification.title;
      body = message.notification.body;
      navigate = message.notification.navigate;
    });

    let opened: Page | null = null;
    await test.step("the service worker shows the push and its click opens the proposal", async () => {
      await phone.evaluate(() => navigator.serviceWorker.ready.then(() => true));
      const worker = context.serviceWorkers()[0] ?? (await context.waitForEvent("serviceworker"));
      await worker.evaluate(() => {
        const scope = self as unknown as WorkerScope;
        const state: WorkerPushState = { shown: [], opened: [], closed: 0 };
        scope.__reefPush = state;
        scope.registration.showNotification = (shownTitle, options) => {
          state.shown.push({
            title: shownTitle,
            body: options?.body ?? "",
            navigate: options?.data?.navigate ?? "",
          });
          return Promise.resolve();
        };
        scope.registration.getNotifications = () =>
          Promise.resolve(
            state.shown.map((shown) => ({
              title: shown.title,
              body: shown.body,
              data: { navigate: shown.navigate },
              close: () => {
                state.closed += 1;
              },
            })),
          );
        scope.clients.openWindow = (url) => {
          state.opened.push(url);
          return Promise.resolve(null);
        };
      });
      // In a real browser the push service's aes128gcm body is decrypted
      // before the push event: the worker's data is the daemon's plaintext.
      await deliverPush(cdp, origin, plaintext);
      await expect
        .poll(() => worker.evaluate(() => (self as unknown as WorkerScope).__reefPush.shown.length))
        .toBe(1);
      const shown = await worker.evaluate(() => (self as unknown as WorkerScope).__reefPush.shown);
      expect(shown).toEqual([{ title, body, navigate }]);

      const clicked = await worker.evaluate(async () => {
        const scope = self as unknown as WorkerScope;
        const state = scope.__reefPush;
        const notification = (await scope.registration.getNotifications())[0];
        if (!notification) throw new Error("no notification to click");
        const waits: Promise<unknown>[] = [];
        let returned = false;
        let lateOpens = 0;
        let lateWaits = 0;
        const open = scope.clients.openWindow.bind(scope.clients);
        scope.clients.openWindow = (url: string) => {
          if (returned) lateOpens += 1;
          return open(url);
        };
        const event = Object.assign(new Event("notificationclick"), {
          notification,
          waitUntil: (promise: Promise<unknown>) => {
            if (returned) lateWaits += 1;
            waits.push(promise);
          },
        });
        scope.dispatchEvent(event);
        returned = true;
        await Promise.all(waits);
        return { opened: state.opened, closed: state.closed, lateOpens, lateWaits };
      });
      expect(clicked.opened).toEqual([navigate]);
      expect(clicked.closed).toBe(1);
      expect(clicked.lateOpens).toBe(0);
      expect(clicked.lateWaits).toBe(0);

      opened = await context.newPage();
      await opened.goto(clicked.opened[0] ?? "");
      await expect(opened).toHaveURL(new RegExp(`/repos/${reef.repo}/proposals/`));
      await expect(opened.getByRole("heading", { name: "Evidence" })).toBeVisible();
      await expect(opened.locator(".diff-file").first()).toBeVisible();
    });

    await test.step("the phone's passkey approves the opened proposal", async () => {
      if (!opened) throw new Error("the click opened no page");
      const { credentials } = await cdp.send("WebAuthn.getCredentials", {
        authenticatorId: authenticator.id,
      });
      const credential = credentials[0];
      if (!credential?.rpId || credential.userHandle === undefined) {
        throw new Error("the phone's passkey is missing");
      }
      // A virtual authenticator belongs to its page; give the opened page
      // the same credential so it can touch the passkey the phone added.
      const openedCdp = await webAuthn(opened);
      const openedAuthenticator = await Authenticator.add(openedCdp);
      await openedCdp.send("WebAuthn.addCredential", {
        authenticatorId: openedAuthenticator.id,
        credential: {
          credentialId: credential.credentialId,
          isResidentCredential: credential.isResidentCredential,
          rpId: credential.rpId,
          privateKey: credential.privateKey,
          userHandle: credential.userHandle,
          signCount: credential.signCount,
        },
      });
      await opened.getByRole("button", { name: "Accept" }).click();
      await expect(opened.locator(".proposal")).toContainText("Landed by Reef.", {
        timeout: 60_000,
      });
      await expect(opened.locator(".proposal")).toContainText(
        `user verified, passkey “iPhone Face ID” at ${origin}, pinned by this repository's policy`,
      );
      const proposal = (await reef.reef(["proposal", "show", commit, "--repo", reef.repo])) as {
        transitions: { to: string; actor: string; remote?: { token_name: string } }[];
      };
      const queued = proposal.transitions.find((transition) => transition.to === "queued");
      expect(queued?.actor).toBe("human");
      expect(queued?.remote?.token_name).toBe("iphone");
    });
  } finally {
    await context.close();
    await secure.close();
    await push.close();
  }
});
