// The browser's passkey ceremonies, through the native `PublicKeyCredential`
// API only (ADR 0047: no runtime dependency runs beside the token). The
// daemon checks every byte; the page only carries them.
import type { MessageInitShape } from "@bufbuild/protobuf";
import { timestampMs, type Timestamp } from "@bufbuild/protobuf/wkt";
import { reefError, type ReefError } from "../api/errors";
import type {
  PasskeyAssertionSchema,
  RegisterPasskeyRequestSchema,
  StartPasskeyRegistrationResponse,
} from "../gen/reef/api/v1/identity_pb";
import { embedded } from "../session";
import { buffer, utf8 } from "./bytes";

export type Assertion = MessageInitShape<typeof PasskeyAssertionSchema>;
export type Registration = Pick<
  MessageInitShape<typeof RegisterPasskeyRequestSchema>,
  "clientDataJson" | "authenticatorData" | "publicKey" | "algorithm"
>;

/** Why a step did not happen: the browser's refusal in words, or the daemon's error. */
export type Failure = { kind: "browser"; words: string } | { kind: "daemon"; error: ReefError };

/** A refusal the page itself makes, in words. */
export class Refused extends Error {}

export const NO_SUPPORT = "This browser has no passkey support.";

const BROWSER_WORDS: Record<string, string> = {
  // Browsers give the same error for a dismissed prompt and for an
  // authenticator that could not verify the person, so the words name both.
  NotAllowedError:
    "Cancelled: the passkey prompt was dismissed or timed out, or the authenticator could not verify you.",
  AbortError: "Cancelled.",
  InvalidStateError: "This authenticator already holds a passkey for this identity.",
  NotSupportedError: "This authenticator supports none of the passkey algorithms Reef accepts.",
  SecurityError:
    "This address cannot use passkeys. Open the web UI with reef ui; for a passkey added before this address, run reef identity passkey reset IDENTITY.",
};

export function failure(thrown: unknown): Failure {
  if (thrown instanceof Refused) return { kind: "browser", words: thrown.message };
  if (thrown instanceof DOMException) {
    return { kind: "browser", words: BROWSER_WORDS[thrown.name] ?? thrown.message };
  }
  return { kind: "daemon", error: reefError(thrown) };
}

export function hasPasskeySupport(): boolean {
  return !embedded() && typeof PublicKeyCredential !== "undefined" && "credentials" in navigator;
}

/** The RP ID of the local web UI's passkeys, whose runs serve at names under it. */
export const LOCAL_RP_ID = "reef.localhost";

/**
 * The RP ID this page's passkeys are at: `reef.localhost` for a run of the
 * local web UI, else this page's host, a paired phone's address (R3.40). A
 * passkey asserts only at its own.
 */
export function pageRpId(): string {
  const host = location.hostname;
  return host.endsWith(`.${LOCAL_RP_ID}`) ? LOCAL_RP_ID : host;
}

/**
 * How long a prompt has, in milliseconds, before the daemon's challenge
 * `expires`: the WebAuthn `timeout` (0 when it is past, which floors the
 * prompt at the browser's minimum rather than outliving the challenge).
 */
export function expiresIn(expires: Timestamp | undefined): number | undefined {
  if (!expires) return undefined;
  return Math.max(0, timestampMs(expires) - Date.now());
}

/** Those of `passkeys` this page can ask for. */
export function atThisPage<P extends { rpId: string }>(passkeys: readonly P[]): P[] {
  const rpId = pageRpId();
  return passkeys.filter((passkey) => passkey.rpId === rpId);
}

function credentials(): CredentialsContainer {
  if (!hasPasskeySupport()) throw new Refused(NO_SUPPORT);
  return navigator.credentials;
}

function allow(ids: readonly Uint8Array[]): PublicKeyCredentialDescriptor[] {
  return ids.map((id) => ({ type: "public-key", id: buffer(id) }));
}

/**
 * A user-verified assertion over `challenge` by one of `credentialIds`,
 * ending the prompt after `timeout` milliseconds when given (#478: the
 * daemon's challenge expires).
 */
export async function assert(request: {
  challenge: Uint8Array;
  rpId: string;
  credentialIds: readonly Uint8Array[];
  timeout?: number | undefined;
}): Promise<Assertion> {
  const credential = await credentials().get({
    publicKey: {
      challenge: buffer(request.challenge),
      rpId: request.rpId,
      allowCredentials: allow(request.credentialIds),
      userVerification: "required",
      ...(request.timeout === undefined ? {} : { timeout: request.timeout }),
    },
  });
  if (!(credential instanceof PublicKeyCredential)) throw new Refused("No passkey was chosen.");
  const response = credential.response as AuthenticatorAssertionResponse;
  return {
    credentialId: new Uint8Array(credential.rawId),
    authenticatorData: new Uint8Array(response.authenticatorData),
    clientDataJson: new Uint8Array(response.clientDataJSON),
    signature: new Uint8Array(response.signature),
  };
}

/** A new passkey for the registration `start` began. */
export async function create(start: StartPasskeyRegistrationResponse): Promise<Registration> {
  const credential = await credentials().create({
    publicKey: {
      challenge: buffer(start.challenge),
      rp: { id: start.rpId, name: "Reef" },
      user: { id: utf8(start.identityId), name: start.userName, displayName: start.userName },
      pubKeyCredParams: start.algorithms.map((alg) => ({ type: "public-key", alg })),
      excludeCredentials: allow(start.credentialIds),
      authenticatorSelection: { residentKey: "preferred", userVerification: "required" },
      attestation: "none",
    },
  });
  if (!(credential instanceof PublicKeyCredential)) throw new Refused("No passkey was made.");
  const response = credential.response as AuthenticatorAttestationResponse;
  const publicKey = response.getPublicKey();
  if (!publicKey) {
    throw new Refused("The authenticator made a passkey whose key this browser cannot read.");
  }
  return {
    clientDataJson: new Uint8Array(response.clientDataJSON),
    authenticatorData: new Uint8Array(response.getAuthenticatorData()),
    publicKey: new Uint8Array(publicKey),
    algorithm: response.getPublicKeyAlgorithm(),
  };
}
