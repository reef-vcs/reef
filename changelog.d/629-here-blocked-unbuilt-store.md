section: Fixed

- `reef here` no longer makes an unbuilt store with a file or symlink blocking ancestor its `reef store build` next; it names the blocking path and the snapshot, build-from-change and move that work once it is gone, and keeps the build next for other unbuilt stores (#629).
