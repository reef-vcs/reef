section: Changed

- Changelog entries for unreleased changes now live in one file per pull request under `changelog.d/`, folded into `CHANGELOG.md` by `just changelog`, so two pull requests no longer conflict on the same lines (#603). The release workflow refuses to publish while `changelog.d/` still holds a fragment.
