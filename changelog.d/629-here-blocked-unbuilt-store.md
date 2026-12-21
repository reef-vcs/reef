section: Fixed

- `reef here` no longer makes an unbuilt store with a file or symlink blocking ancestor its `reef store build` next, or an unblocked unbuilt store beside a blocked built store: it names each blocking path and what to remove first, then snapshot, build-from-change for each unbuilt store and move (with `--skip-missing-stores` while another unbuilt store remains) that work once they are gone, warns of the overlay move's ignored-file deletion, and keeps the build next for other unblocked unbuilt stores (#629).
