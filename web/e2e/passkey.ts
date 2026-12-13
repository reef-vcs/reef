// The passkey helpers the browser tests share (R3.43, moved for R3.47): a
// CDP virtual authenticator, the WebAuthn domain on a page, and a passkey
// added on the Passkeys page. Chromium only: the virtual authenticators come
// from CDP's WebAuthn domain.
import type { CDPSession, Page } from "@playwright/test";
import { expect } from "./reef";

/** A virtual platform authenticator with user verification. */
export class Authenticator {
  private constructor(
    private readonly cdp: CDPSession,
    readonly id: string,
  ) {}

  static async add(cdp: CDPSession): Promise<Authenticator> {
    const { authenticatorId } = await cdp.send("WebAuthn.addVirtualAuthenticator", {
      options: {
        protocol: "ctap2",
        transport: "internal",
        hasResidentKey: true,
        hasUserVerification: true,
        isUserVerified: true,
        automaticPresenceSimulation: true,
      },
    });
    return new Authenticator(cdp, authenticatorId);
  }

  async credentials(): Promise<number> {
    const { credentials } = await this.cdp.send("WebAuthn.getCredentials", {
      authenticatorId: this.id,
    });
    return credentials.length;
  }

  /**
   * The first credential's sign count, which rises by one with each
   * assertion: one passkey touch, and nothing else, moves it (#478).
   */
  async signCount(): Promise<number> {
    const { credentials } = await this.cdp.send("WebAuthn.getCredentials", {
      authenticatorId: this.id,
    });
    return credentials[0]?.signCount ?? -1;
  }

  async setUserVerified(isUserVerified: boolean) {
    await this.cdp.send("WebAuthn.setUserVerified", { authenticatorId: this.id, isUserVerified });
  }

  async remove() {
    await this.cdp.send("WebAuthn.removeVirtualAuthenticator", { authenticatorId: this.id });
  }
}

export async function webAuthn(page: Page): Promise<CDPSession> {
  const cdp = await page.context().newCDPSession(page);
  await cdp.send("WebAuthn.enable", { enableUI: false });
  return cdp;
}

/** Adds a passkey labelled `label` to `identity` on the Passkeys page. */
export async function addPasskey(page: Page, identity: string, label: string) {
  const card = page.getByRole("region", { name: new RegExp(`^${identity}`) });
  await card.getByLabel("Label").fill(label);
  await card.getByRole("button", { name: "Add a passkey" }).click();
  await expect(card.getByRole("status")).toHaveText(new RegExp(`^Added “${label}”`));
  return card;
}
