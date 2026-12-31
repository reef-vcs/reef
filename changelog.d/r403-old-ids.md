section: Added

- On a Reef-backend repository converted from git, a full 40- or 64-digit git commit id still names its commit, and the evidence, sign-offs and carried approvals given under git ids still count, through pairings this machine checked. The answer says so (`reef-resolved-from` metadata, `"resolved_from": "git"` in the CLI's JSON; API revision 84), part of such an id says to give all of it, and one inside a revset is refused with the current id. No user can create such a repository until R4.03 PR 9's migration; git repositories are unchanged.
