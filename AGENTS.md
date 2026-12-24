<!-- reef:begin v1 -->
Written by `reef init` (reef 0.5.1); `reef guide` prints the current guide.

# Reef

Reef gives each agent its own workspace: a copy-on-write copy of a git or
jj repository, leased to one process and snapshotted after every write.
Work lands as a jj change; nothing is lost when a workspace is released.

From inside the repository:

    reef ws run -- <command>   # new workspace, run there, release it
    reef here                  # where am I, and the next step to finish

The first command in a repository registers it (adding jj beside git).
Output is JSON when piped; errors carry `hint` and `next`, a command to run.
<!-- reef:end -->

## Review

Every pull request gets a thermo-nuclear review round before a human reviews
it: a diff-scoped audit for bugs, broken behavior, security issues, devex
regressions and feature-gate leaks, run on the pushed head, with its findings
addressed or answered in the pull request. The `thermo-nuclear-review` skill
in the pstack plugin is the reference procedure; when it is not installed,
run the audit adversarially, reading every changed hunk and its callers and
reporting only findings proven against the code.

## Disk

One ticket's build output takes 20 to 140 GB, and every checkout an agent
works in builds its own `target/`. A full disk fails every write: builds, the
Reef daemon's snapshots, and the databases agents keep their sessions in.

- At the start of every ticket, and whenever a write fails with "No space left
  on device" or "database or disk is full", run `just free-disk --delete`
  (`scripts/free-disk.sh --delete` without `just`). It removes this
  checkout's `target/` (or `$CARGO_TARGET_DIR`) unless a build uses it or wrote to it in the last 15
  minutes, the `reef-target` and `reef-tmp` Docker volumes unless a container
  holds them, and the `target/` of any other checkout under `$TMPDIR`, `/tmp`
  or Reef's workspace and state directories that no process uses and nothing
  has written to for 24 hours.
- It lists every target directory it keeps and why. Ask the user before
  deleting one of those: another agent is using it or may come back to it.
  Never delete a checkout itself, only its build output: the script keeps
  any directory with a `.git`, `.jj` or `Cargo.toml` in its top two levels.
- Copy results you need out of `target/` first: benchmark and load-test
  output (`target/criterion`, `target/load`, `target/bench-ws.json`) goes
  with the rest.
- Build with `CARGO_INCREMENTAL=0` and `CARGO_PROFILE_DEV_DEBUG=line-tables-only`,
  on macOS and in the Linux container (`-e` on `docker run`). Together they
  cut the Linux build cache from about 105 GB to 22 GB.
- Keep one target directory per checkout. Do not point Reef workspaces at one
  `CARGO_TARGET_DIR`: cargo reuses crates built from another workspace's
  sources ([docs/disk.md](docs/disk.md#one-target-directory-per-workspace)).
  The Linux container's `reef-target` volume is shared the same way, since
  every checkout is mounted at `/src`. When you switch checkouts and need a
  result you can trust, remove it first (`docker volume rm reef-target`).
