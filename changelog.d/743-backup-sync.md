section: Fixed

- `reef backup` syncs every file and directory it wrote before it reports success, so a power loss right after cannot take part of the backup. A Reef-backend repository's cache backup syncs its pack directory too (#743).
