section: Fixed

- A store no longer drops a certificate sent for an attestation it holds without one, and new change ids now give the attestation a new `sequence`, so a reader listing from its last one sees both. A put with a different certificate from the one held is refused (`certificate_held`) instead of succeeding (#747).
- A Sigstore bundle with a key repeated in one object, or nested more than 32 levels deep, is now refused, since two readers could take different certificates from it. A stored bundle like that now reads as invalid (#747).
