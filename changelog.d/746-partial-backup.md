section: Fixed

- `reef backup` no longer stops at the first repository it cannot read. It copies the others, lists the rest with the reason in the manifest's new `missing`, and exits 8; the RPC ends with reason `BACKUP_PARTIAL`. `reef restore` names what a backup does not have. A partial backup's manifest has `version: 2`, so an older `reef` refuses it instead of restoring it as a full one (#746).
- A repository is reported as not copied, instead of backed up, when its copy has no operation head, lacks a head's operation or view, has no git `objects` directory, has a link out of the copy where its data belongs (which `reef restore` would refuse), when a `type` file jj needs to open it is damaged or missing, or when it is moved or removed while it is copied (#746).
- `reef backup` copies the git directory the repository uses now, so one that `jj git colocation enable` or `disable` changed after it was registered is backed up with its objects (#746).
- Git data a backup does not hold, a git repository elsewhere or borrowed objects, is named by `reef backup`, `reef restore` and the manifest's `left_out` (#746).
- A backup whose directory is moved, unmounted or replaced while it runs fails instead of reporting success (#746).
- A repository whose git directory is a `gitdir:` file, as a git worktree or submodule has, is reported as not copied instead of backed up with only that file (#746).
- A whole restore of a backup that lists two workspaces of one repository restores their shared `.jj/repo` once, from the colocated one's copy if there is one, instead of stopping half way with "Directory not empty" (#774).
- A `.git` that links into `.jj/repo` is backed up so that it restores into an empty place, and `reef restore` refuses to restore over one, before changing anything (#746).
- `reef restore` refuses a backup inside a repository's `.jj/repo`, which it would have moved aside and then read from. A restore that fails after it has begun says it is not finished and names what it set aside and what it did not restore (#746).
- Where `reef restore` keeps a live directory of a git store under `.jj/repo` in place of a link, the directory keeps its `*.lock` and `.tmp*` files and its mode, and a live link is kept too (#746).
- `reef backup` leaves out sockets, FIFOs and devices, so a colocated repository with git's fsmonitor running is backed up (#746).
- `reef restore` over a repository whose operation heads cannot be read names the damaged or missing file and suggests `--force`, saying for a colocated repository that the branches in `.git` go back too (#746).
- `reef backup` refuses only a daemon of 0.5.1 or earlier, not every daemon older than itself, so a later upgrade does not stop a scheduled backup until the daemon is restarted (#761).
- `reef restore` keeps a live link that differs from the backup's link, as it keeps a live file, and names it (#761).
