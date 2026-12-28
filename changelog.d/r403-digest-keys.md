section: Added

- Evidence and provenance on a Reef-backend repository name `reefTree` and `reefCommit` rather than a git digest key, and executor protocol 2 runs jobs on such repositories, verifying each file's id and size and the tree with Reef object ids; `ClaimJobResponse.protocol_version` now reports 2. No user can create a Reef-backend repository until R4.03 PR 9's migration; git repositories and their existing rows are unchanged.
