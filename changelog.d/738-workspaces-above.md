section: Fixed

- `reef here`, `reef status` and `ws inspect` no longer leave out a workspace built on your change while it has yet to follow your last write, or after `jj workspace forget` on it. When Reef cannot read who is built on your change they say so, and the rest of the answer stands. API revision 83 adds `Workspace.workspaces_above_unread` for it (#738).
