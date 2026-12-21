section: Fixed

- `reef here` no longer makes an unbuilt store with a file or symlink blocking ancestor its `reef store build` next; it names the blocking path, the move or remove (deleting a tracked path from the change), snapshot, build-from-change and move (with `--skip-missing-stores` while another unbuilt store remains) that work once it is gone, warns of the overlay move's ignored-file deletion, and keeps the build next for other unbuilt stores (#629).
