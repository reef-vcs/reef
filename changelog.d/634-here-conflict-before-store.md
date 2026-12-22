section: Fixed

- `reef here` gives the `resolve` advice (`reef conflict show --hunks`) and the `ask` advice (`reef ask`, or `reef op watch` once the question was asked) before a block caused only by a mounted store's lockfile no longer matching, followed by a sentence naming each such store; other blocking marks and steps keep `ws inspect` first (#634).
