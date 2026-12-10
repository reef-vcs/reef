// A paired phone's decisions need a passkey touch within the last 10
// minutes (R3.40). A write the daemon refuses with DEVICE_VERIFICATION_REQUIRED
// runs Face ID once, verifies the phone with the daemon's own single-use
// challenge, and is sent again.
import { createClient, type Interceptor, type Transport } from "@connectrpc/connect";
import { reefError } from "./api/errors";
import { IdentityService } from "./gen/reef/api/v1/identity_pb";
import { assert } from "./sign/passkey";

export const DEVICE_VERIFICATION_REQUIRED = "DEVICE_VERIFICATION_REQUIRED";

/** Verifies this phone with one passkey touch. */
export async function verifyDevice(transport: Transport): Promise<void> {
  const identities = createClient(IdentityService, transport);
  const started = await identities.startDeviceVerification({});
  const assertion = await assert({
    challenge: started.assertionChallenge,
    rpId: started.rpId,
    credentialIds: started.credentialIds,
  });
  await identities.verifyDevice({ challenge: started.challenge, assertion });
}

/**
 * Sends a write again once the phone is verified, when the daemon asked for
 * a verification; writes waiting at once share one touch.
 */
export function verifyOnDemand(transport: () => Transport): Interceptor {
  let verifying: Promise<void> | null = null;
  return (next) => async (request) => {
    try {
      return await next(request);
    } catch (thrown) {
      if (request.stream || reefError(thrown).reason !== DEVICE_VERIFICATION_REQUIRED) throw thrown;
      verifying ??= verifyDevice(transport()).finally(() => {
        verifying = null;
      });
      await verifying;
      return next(request);
    }
  };
}
