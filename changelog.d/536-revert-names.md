section: Fixed
- `reef revert` refuses a bookmark or tag named like a prefix of a different change's id, as it already does for commit-id prefixes, instead of reverting what the name points at (#536).
- The web UI's landed pane no longer offers a revert on a destination head that moved, while it cannot read the new head (#536).
