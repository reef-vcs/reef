section: Fixed

- The release workflow now checks `changelog.d/` fragments and `## [Unreleased]` entries before `scripts/release-notes.sh`, so a release pull request that renamed the heading before folding shows the fold advice instead of "has no section for <version>" (#613).
