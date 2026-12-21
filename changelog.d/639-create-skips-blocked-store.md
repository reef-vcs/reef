section: Fixed

- `reef ws create` and `reef ws run` no longer fail when a built store's mount path is blocked by a file, symlink, or directory in the commit's tree. With the default `--skip-missing-stores`, the store is left out and the workspace is marked `store-missing`; the hint names the store's mount path and the move that mounts the store once the blocking path is removed (#639).
