section: Added

- `reef repo export <dir>` writes a repository in Reef's own format out as an ordinary bare git repository: the default bookmark, every landing destination, every bookmark whose commit is on a git remote and any named with `--bookmark`, with their tags ([docs/leaving.md](docs/leaving.md)). The daemon API gains `MaintenanceService.ExportRepository` (API revision 89).
