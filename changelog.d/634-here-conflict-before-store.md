section: Fixed

- `reef here` gives the `resolve` and `ask` conflict advice, with its `reef conflict show --hunks` or `reef ask` next and the "Do not edit the conflicted files" hint, before a block caused only by a mounted store's lockfile no longer matching (a `store-hash-mismatch` mark or an unverified store), followed by a sentence naming each such store; other blocking marks and steps keep `ws inspect` first (#634).
