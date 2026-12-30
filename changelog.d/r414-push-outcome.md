section: Fixed

- A push whose answer was lost is no longer reported as failed: Reef reads the branch and records the publish when the remote holds the commit, and reports `PUSH_OUTCOME_UNKNOWN` when it cannot tell. An amend after it no longer ends as `CHANGE_DIVERGENT` (R4.14).
- A fetch whose connection dropped is tried once more (R4.14).
