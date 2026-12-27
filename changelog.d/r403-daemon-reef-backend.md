section: Added

- `Repository.backend` reports a repository's object backend (`git` or `reef`), read from the repository's store and never stored in the daemon's database.
- `reef backup` and `reef restore` copy and restore a Reef-backend repository's Reef object cache (its `index.sqlite3` and packs); a restored repository holds every object local only (`on_store` 0). No user can create a Reef-backend repository yet; migration arrives in a later release.
