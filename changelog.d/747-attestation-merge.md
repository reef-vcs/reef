section: Fixed

- A store no longer drops a certificate sent for an attestation it holds without one, and new change ids now give the attestation a new `sequence`, so a reader listing from its last one sees both. A put with a different certificate from the one held is refused (`certificate_held`) instead of succeeding (#747).
