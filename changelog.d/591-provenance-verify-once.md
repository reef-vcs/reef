section: Fixed

- Policy evaluation now verifies each provenance record's signature once instead of on every call (#591): `EvaluatePolicy` over a change with many snapshots stays faster as its records grow, accepting and refusing the same records as before. A verified signature is cached in memory keyed by the BLAKE3 digests of the envelope and the public key; index columns are compared with the verified payload and key status and revocations are read again on every evaluation. No API revision or migration.
