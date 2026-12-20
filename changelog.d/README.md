# Changelog fragments

Add a changelog entry for a user-facing change as its own file in this folder, named for its issue or pull request number and a short slug, for example `changelog.d/603-changelog-fragments.md`. Two pull requests then never touch the same lines of `CHANGELOG.md`.

The first line names the section, one of `Upgrading`, `Added`, `Changed`, `Security` or `Fixed`:

    section: Fixed

Below it, one or more bullet lines, written exactly as they should appear in `CHANGELOG.md`:

    - `reef thing` no longer does the wrong thing (#123).

Run `just changelog` to fold every fragment into the `## [Unreleased]` section of `CHANGELOG.md` and delete the fragment files. Do not edit `CHANGELOG.md` for unreleased changes by hand. This README is skipped by the fold.
