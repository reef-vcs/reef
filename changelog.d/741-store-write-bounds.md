section: Changed

- In `reef.store.v1`, `PutAttestations` answers with each attestation's id, sequence, time and change ids, no longer the attestation itself (#741).
- A store refuses a change id that is not 32 lowercase hex digits, a 65th change id on one attestation, an issuer key without a certificate, and an envelope over 65,536 bytes as sent or in canonical form (#741).
- `ListStoreOperations` and `ListAttestations` pages are cut at 3,145,728 bytes of their encoded entries so that they fit a message (#741).
