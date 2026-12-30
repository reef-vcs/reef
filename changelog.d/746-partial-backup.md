section: Fixed

- `reef backup` no longer stops at the first repository it cannot read. It copies the others, lists the rest with the reason in the manifest's new `missing`, and exits 8; the RPC ends with reason `BACKUP_PARTIAL`. `reef restore` names what a backup does not have. A partial backup's manifest has `version: 2`, so an older `reef` refuses it instead of restoring it as a full one (#746).
- A repository is reported as not copied, instead of backed up, when its copy has no operation head, lacks a head's operation or view, or has no git `objects` directory, or when its store type is damaged (#746).
- A backup whose directory is moved, unmounted or replaced while it runs fails instead of reporting success (#746).
- `reef backup` leaves out sockets, FIFOs and devices, so a colocated repository with git's fsmonitor running is backed up (#746).
- `reef restore` over a repository whose operation heads cannot be read names the damaged or missing file and suggests `--force`, saying for a colocated repository that the branches in `.git` go back too (#746).
