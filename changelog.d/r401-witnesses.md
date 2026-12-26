section: Changed

- Evidence and provenance are judged at their witness time: the earlier of receipt and the earliest witness from an unrevoked authority key, so evidence read later or after a key rotation keeps its status, and a backdated revocation removes a stolen key's witnesses. `reef schema evidence` now describes the fifth predicate, `urn:reef-vcs:witness:v1` (`witness_statement` and `witness_predicate`).
