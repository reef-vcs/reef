section: Added

- `reef repo migrate --check` (experimental until R4.16) says whether a git-backed repository can move to Reef's own format, what would stop it, and what would be converted with a loss. It changes nothing, and no command migrates a repository yet ([docs/migration.md](docs/migration.md)). The daemon API gains `MaintenanceService.MigrateRepository` (API revision 85).
