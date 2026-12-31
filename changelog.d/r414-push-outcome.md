section: Fixed

- A push git did not finish is no longer reported as failed: Reef reads the branch, records the publish when the remote holds the commit, and otherwise reports that the server may still be applying it (`PUSH_OUTCOME_UNKNOWN`, `PUBLISH_TIMEOUT` or `GIT_MEMORY_LIMIT`). A later publish or fetch records it, and an amend after it no longer ends as `CHANGE_DIVERGENT` (R4.14).
- A push whose answer was lost on a kept HTTP connection, which curl sends again and the remote then refuses, is no longer reported as refused: Reef reads the branch after a refusal and records the publish (R4.14).
- A landing push the remote took, and Reef could not record, is tried again; it was reported as failed and left for a person (R4.14).
- `reef landing push` and `reef here` say a destination is not confirmed on its remote branch, where they said it was not pushed: a push that ran may have arrived (R4.14).
- A fetch whose connection dropped is tried once more (R4.14).
