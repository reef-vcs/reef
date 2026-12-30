section: Fixed

- `reef here`, `reef status` and `GetWorkspace` no longer leave out a workspace built on your change while it has yet to follow your last write, and a read that fails is now an error instead of an empty list (#738).
