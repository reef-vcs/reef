section: Fixed

- `reef backup` no longer stops at the first repository it cannot read. It copies the others, lists the rest with the reason in the manifest's new `missing`, and exits 8; the RPC ends with reason `BACKUP_PARTIAL`. `reef restore` names what a backup does not have (#746).
- `reef restore` over a repository whose operation heads cannot be read names the damaged or missing file and suggests `--force` (#746).
- A backup of a repository whose git objects or operation store are gone, or whose store type is damaged, reports it as not copied instead of succeeding without them (#746).
