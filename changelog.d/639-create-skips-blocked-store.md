section: Fixed

- `reef ws create` and `reef ws run` no longer fail when a built store's mount path is blocked by a file or symlink in the commit's tree; with the default `--skip-missing-stores` the store is left out and the workspace marks it built and tells you how to mount it once the path is free (#639).
