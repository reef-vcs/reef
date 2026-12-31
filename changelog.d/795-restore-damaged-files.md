section: Fixed

- `reef restore` no longer copies a damaged file of the backup where the repository has no file of that name, which could put a bad loose object back over a good copy in a pack. Each submodule's objects are checked too. Where the restore makes the `.git` anew, a damaged pack or pack index is restored and named, since it is the only copy (#795).
- A whole pack, pack index or reverse index under another pack's name in a backup no longer replaces the good one (#795).
- `reef restore` names a damaged `multi-pack-index` or commit-graph of the repository with the command that writes it again, and names what a killed restore left behind (#795).
