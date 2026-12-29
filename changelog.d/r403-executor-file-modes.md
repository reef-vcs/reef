section: Added

- `ListFiles` takes `include_directories`, which adds directories to a recursive listing and sets `FileEntry.git_mode`, the git mode a Reef tree holds when it is not the usual spelling. `reef executor` asks with it, so a job on such a tree (`100664` on a file, `040000` on a directory, as a migrated repository can hold) verifies and runs; the files it lays out have the permissions they had before. No user can create a Reef-backend repository until R4.03 PR 9's migration; git repositories are unchanged.
