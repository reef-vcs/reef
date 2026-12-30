section: Fixed

- A push git did not finish is no longer reported as failed: Reef reads the branch, records the publish when the remote holds the commit, and otherwise reports that the server may still be applying it (`PUSH_OUTCOME_UNKNOWN`, `PUBLISH_TIMEOUT` or `GIT_MEMORY_LIMIT`). A later publish or fetch records it, and an amend after it no longer ends as `CHANGE_DIVERGENT` (R4.14).
- A fetch whose connection dropped is tried once more (R4.14).
