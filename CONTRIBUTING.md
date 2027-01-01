# Contributing to Reef

Thanks for helping. This file covers how work is organized, how to set up, and what a pull request needs before it can merge. Participation is governed by the [code of conduct](CODE_OF_CONDUCT.md). Security problems go through [SECURITY.md](SECURITY.md), not public issues.

## Status

Reef is between Phase 3 and Phase 4. Phase 1 (leased copy-on-write workspaces) is complete and was released as 0.1.0, Phase 2 (typed API, MCP server, and live state) is complete and was released as 0.2.0 to 0.4.0, and Phase 3 (evidence, proposals, and landing) is complete and was released as 0.5.0, for macOS and Linux; nothing is stable yet. All ten of Phase 3's exit criteria are met, each with its test in [docs/dev-phases.md](docs/dev-phases.md#phase-3-evidence-proposals-and-landing). Phase 4 (a shared lazy object store) is next; the briefs for its foundation, R4.01 and R4.03, and for the store server, R4.02, are in [docs/dev-tickets/phase-4/](docs/dev-tickets/phase-4/README.md), and the rest are written as each ticket starts. The roadmap is broken into phases and tickets in [docs/dev-phases.md](docs/dev-phases.md), and each phase's tickets get implementation briefs in [docs/dev-tickets/](docs/dev-tickets/phase-4/README.md). Open work is the issues labeled [`phase-4`](https://github.com/reef-vcs/reef/issues?q=is%3Aissue+is%3Aopen+label%3Aphase-4) and [`phase-3`](https://github.com/reef-vcs/reef/issues?q=is%3Aissue+is%3Aopen+label%3Aphase-3), and the unlabelled backlog. Bugs, proposals, and tickets each have an issue form; open-ended questions belong in [Discussions](https://github.com/reef-vcs/reef/discussions).

## Setup

macOS and Linux are supported. Windows is not yet; whether and how to support it is ticket RX.05. To run Reef rather than build it, follow the [quickstart](docs/quickstart.md).

```sh
# Install rustup from https://rustup.rs. rust-toolchain.toml pins the toolchain,
# and rustup installs it on the first cargo command.
cargo install just --locked
just setup   # installs the git hooks and the cargo tools CI uses (nextest, deny)
just ci      # everything CI runs, in CI order
```

`just ci` checks the API schema with [buf](https://buf.build/docs/installation) (`brew install bufbuild/buf/buf`, or a release binary on Linux). Building never needs it, nor `protoc`.

Building the desktop app (`just shell-build`) on Linux needs `libwebkit2gtk-4.1-dev`, `libayatana-appindicator3-dev` and `librsvg2-dev` (`sudo apt-get install -y libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev` on Ubuntu 22.04 and later). The app's CI job runs `.deb` and `.rpm` builds and a smoke test of the app against a scratch daemon.

`just` with no arguments lists every recipe; read the [justfile](justfile) for what each one does. The pre-commit hook runs rustfmt and clippy; skip it with `git commit --no-verify` or `REEF_SKIP_HOOKS=1` when you need to. jj runs no git hooks, so in a jj checkout or a Reef workspace, run `just preflight` before pushing: the Cargo lock files (`just lock-check`), rustfmt, the doc links, the installer lint and the API schema (each skipped with a warning without shellcheck or buf), cargo deny, clippy, rustdoc with warnings denied (`just doc`), and the agent files. It lints only the platform it runs on and does not run the API schema's breaking check (`just api-breaking`), so CI can still fail where it passed.

`just ci` also lints the installer with [ShellCheck](https://www.shellcheck.net) (`brew install shellcheck` or `apt-get install shellcheck`).

`just formal` model-checks how a workspace's life ends (release, lease expiry, crash and restart) with TLA+. It needs Java or Docker, and CI does not run it; the [workspace-release skill](.claude/skills/workspace-release/SKILL.md) says when to run it and how to read the result.

The reference executor's sandbox tests (`cargo nextest run -p reef-executor`) need [bubblewrap](https://github.com/containers/bubblewrap) on Linux (`apt-get install bubblewrap`; on Ubuntu 24.04 and later also the AppArmor note in [docs/executor.md](docs/executor.md#linux-bubblewrap)). On macOS they use `sandbox-exec`, which refuses to run inside another sandbox: run them from a plain terminal, not from inside a sandboxed tool. Where the sandbox cannot apply, those tests run their checks unsandboxed and say so; `REEF_EXECUTOR_TESTS_REQUIRE_SANDBOX=1` makes that a failure, as CI does.

[jj](https://github.com/jj-vcs/jj) is optional. One test, `open_repo_created_by_jj_cli` in `crates/reef-lib/tests/jj_spike.rs`, uses the `jj` binary and skips itself when `jj` is not on `PATH`.

## Workflow

- Work on a branch, in a fork or in this repository if you have access. Never push to `main`.
- One ticket per pull request. A change that is not a ticket says so in the PR's Ticket section, with a sentence on why it does not need one.
- PR titles lead with the ticket ID and its name, for example `R0.04 jj-lib embedding spike`.
- Fill in the [PR template](.github/PULL_REQUEST_TEMPLATE.md).
- Every pull request gets a thermo-nuclear review round before a human reviews it: a diff-scoped audit for bugs, broken behavior, security issues, devex regressions and feature-gate leaks, run on the pushed head, with its findings addressed or answered in the pull request. The `thermo-nuclear-review` skill in the pstack plugin is the reference procedure; when it is not installed, run the audit adversarially, reading every changed hunk and its callers and reporting only findings proven against the code.
- PRs are squash merged, so each ticket lands as one commit on `main` with the PR description as its body. Push fixes as new commits on the branch; there is no need to rewrite history during review.
- `main` is protected by a repository ruleset (Settings, Rules), set by hand, not through the API. Merging requires the `CI passed` check, which succeeds only when the `rustfmt`, `API schema`, `cargo deny`, `clippy`, `ubuntu-24.04`, `overlayfs`, `synth determinism`, `CLI shape`, `web`, `web e2e` (one per browser), `python`, `typescript`, `desktop app (Linux)`, `store` and `plan` jobs all succeed, and the `desktop app (macOS)` and hosted `executor sandbox` jobs succeed, or are skipped on a pull request that does not run them. On a pull request from a branch of this repository, a failure in one of the first four (`clippy` also runs `just doc`) cancels the rest of the run (a fork's token cannot); run `just preflight` before pushing to catch them in a minute or two instead. CI runs the tests with nextest's `ci` profile ([.config/nextest.toml](.config/nextest.toml)): a failed test is retried twice, and one that then passes is listed as flaky in the job's summary and annotations instead of failing the run; file a test that keeps showing up there. On a pull request the `overlayfs` job runs the daemon's unit tests and the test binaries about a workspace's files (the list is in `ci.yml`) on fuse-overlayfs, not the whole daemon suite, which `main` runs after the merge and `gh workflow run ci.yml --ref <branch>` runs on a branch. The DCO check runs on every pull request; keep it green, though the ruleset does not require it.
- The macOS jobs (`macos-15`, the `python` and `typescript` macOS legs, and `desktop app (macOS)`) run on every push to `main` and every manual run. A pull request runs them only when it may behave differently on a Mac, as [scripts/ci-mac-plan.sh](scripts/ci-mac-plan.sh) decides while the repository variable `MACOS_RUNNER` is `self-hosted`: it carries the `macos` label, or it changes a file that counts. A file counts by where it is (the workflow, the toolchain and nextest configuration, the justfile, the installer and the other scripts the macOS jobs run, the desktop app, and the modules about watching, snapshots, disks, builds, sandboxes and sockets) or by what its old or new version says (a `target_os` or `target_vendor` condition, a macOS mechanism such as `FSEvents`, `clonefile` or Seatbelt, a `libc`, `rustix` or `nix` call in a crate's `src/`, `statvfs` or `rlimit` in a test or bench), and so do a changed line in a crate's `src/` with a sync, rename or directory call (`sync_all`, `fs::rename`, `create_dir` and the like) and a new version of a crate in `Cargo.lock`. The script has the exact list, and the `plan` job's log names the file that decided. Add the `macos` label when a change can behave differently on a Mac in a way none of that shows, such as other portable file system or process code, path resolution or a test with a time bound, when you open the pull request, since adding any label restarts CI.
- The macOS jobs run on the self-hosted Mac that [scripts/mac-runner.sh](scripts/mac-runner.sh) installs as its own user; delete the variable (`gh variable delete MACOS_RUNNER`) before the Mac goes offline (a laptop with its lid closed sleeps), or macOS jobs wait for it; a run that is already waiting needs "Re-run all jobs", since re-running only the failed or waiting ones keeps the earlier `plan`. Otherwise, and always for pull requests from forks and from Dependabot, they run on GitHub's `macos-15`, and on a pull request only with the `macos` label. On a pull request the macOS legs report and do not block: a failed one shows red beside a green `CI passed`, so read it before merging; the run still waits for them, and one that is cancelled or times out still fails it, as do the `desktop app (macOS)` job and, on a pull request labelled `macos`, the hosted `executor sandbox` job.
- On `main` the macOS jobs are required, and a red one is fixed before anything else is merged: many pull requests did not run them. A `main` run that is still waiting when the next merge arrives is cancelled in favor of the newer one, so a failure there can come from any merge since the last run that finished. Before a release is tagged, `main`'s latest CI run, `macos-15` included, must be green: `release.yml` runs only after the tag is pushed and smoke-tests the binaries rather than running the tests.
- If a ticket brief and `docs/dev-phases.md` disagree on scope, the brief wins for the implementation; fix `dev-phases.md` in the same PR.

## Commit messages

Follow the subject style already in the log, plus the trailers and ticket line below:

- Subject in the imperative mood and sentence case, with no trailing period and no `feat:`-style prefix, under 72 characters.
- A blank line, then a body that explains why the change was made rather than restating the diff, wrapped at 72 columns.
- When a commit implements a ticket, the body's first line names it (`R0.04.`). The ID goes in the body and the PR title, not the subject.
- Every commit carries a `Signed-off-by:` trailer ([DCO](#dco)). Use `git commit -s`.
- Add a `Co-Authored-By:` trailer for each pair or agent that helped write the commit.

Examples from the history:

```text
Lay out the workspace as four crates with a fixed dependency direction
Check staged content in the hook and quote just recipe arguments
Benchmark snapshots of the synthetic repository with criterion
```

A full message, adapted from the last of those:

```text
Benchmark snapshots of the synthetic repository with criterion

R0.06.

The design's first goal, O(what changed) rather than O(repository size),
needs numbers before the daemon exists. reef-lib gets a criterion bench
that builds a reef_testing::synth tree with a jj repo under
target/bench-fixtures/ and times seven operations.

Co-Authored-By: Claude Opus 5.5 (1M context) <noreply@anthropic.com>
Signed-off-by: Ada Contributor <ada@example.com>
```

## Code conventions

- **Errors and logging** follow [ADR 0009](docs/adr/0009-error-and-logging-conventions.md): `thiserror` enums that implement `Classify` in libraries, `anyhow` only in `main.rs` and tests, `tracing` events with field names from `reef_lib::telemetry::fields`.
- **Lints** are set once in `[workspace.lints]` in the root `Cargo.toml` (clippy pedantic plus a few stricter lints) and CI denies warnings. Every `allow` carries its reason: `reason = "..."` in the attribute in code, a trailing comment in `Cargo.toml`. `clippy.toml` relaxes `unwrap`, `expect`, `dbg!`, and printing in tests only.
- **Visibility** is `pub(crate)` by default. Make an item `pub` only when another crate needs it; the `unreachable_pub` lint catches the rest.
- **Docs** on every public item. `missing_docs` is on, and `just doc` builds with `-D warnings` and private items.
- **Tests**: unit tests sit next to the code in a `#[cfg(test)] mod tests`; integration tests go in the crate's `tests/` directory; benchmarks go in `benches/` (see [docs/benchmarks.md](docs/benchmarks.md)).
- **Crate boundaries** follow [ADR 0007](docs/adr/0007-crate-layout.md): `reef-vcs` → `reef-daemon` → `reef-lib`, and `reef-testing` depends on none of them. `reef-api` depends on no Reef crate; `reef-daemon` and `reef-vcs` depend on it, and `reef-lib` never does ([ADR 0029](docs/adr/0029-daemon-api-v1.md)).

## Changing the API

The schema in `crates/reef-api/proto/reef/api/v1` is the API of record ([ADR 0029](docs/adr/0029-daemon-api-v1.md)); v1 only grows.

1. Edit the protos: add, never remove, renumber, rename, or move. A field that should go is marked `[deprecated = true]`.
2. `buf format -w`, then `just api` (lint and format) and `just api-breaking` (against `main`; from a Reef workspace, pass the registered root's `.git`).
3. Bump `API_REVISION` in `crates/reef-api/src/lib.rs` by one, and append the digest `cargo nextest run -p reef-api` prints to `API_DIGESTS`.
4. Review the change against ADR 0029's API review checklist, and list the addition in a changelog fragment under [`changelog.d/`](changelog.d/README.md).

## Working on the web UI

The web UI is a TypeScript app in `web/`, written against React's API and built with Preact in React's place (Vite and Vitest alias `react` and `react-dom` to `preact/compat`, #252), which the daemon embeds and serves on a loopback listener at `http://<run>.reef.localhost:<port>` ([ADR 0047](docs/adr/0047-web-ui-transport-and-local-listener.md), [ADR 0085](docs/adr/0085-verified-human-presence.md)). Import from `react` and type against React's types as usual; the unit tests render through `src/test/testing-library.ts`, the Preact Testing Library with React Testing Library's `act`. The web UI and the desktop app's build need Node at the version in `web/.node-version` (24); nothing else in the repository does.

```sh
just web-install   # npm ci in web/, then generate the TypeScript client from the protos
just web-gen       # regenerate it, for an editor's types after pulling a schema change
just web-dev       # Vite's dev server on http://127.0.0.1:5173
just web-build     # build the app into crates/reef-web/assets for the next cargo build
just web-check     # lint, typecheck, Vitest, build, then reef-web's tests against the build
just web-e2e       # the app in Chromium, Firefox and WebKit against a scratch daemon
just web-clean     # remove the build and the generated code: back to the placeholder
```

Nothing built or generated is committed: `web/src/gen/` (the client, written by `buf generate` and `protoc-gen-es` from `crates/reef-api/proto`) and `crates/reef-web/assets/` (the build) are ignored. The npm scripts that need the generated code (`build`, `typecheck`, `lint`, `test`, `dev`) regenerate it first, so it always matches the protos in the checkout; an editor shows whatever `just web-gen` last wrote.

Without a build, `reef-web` embeds a placeholder page, so a plain `cargo build`, `cargo install` and `just ci` need no Node. A daemon built that way refuses `reef ui` with `WEB_UI_NOT_BUILT`. Run `just web-build`, then `cargo build`, for a daemon that serves the app; `just web-clean` and another `cargo build` go back. Released binaries always embed the app: the release workflow builds it once and every target embeds the same bytes.

CI's `web` job runs `just web-check` on every pull request. It is where a schema change that breaks the app's generated types fails, so a pull request that changes the protos may need app changes too. The daemon's own web tests (`crates/reef-daemon/tests/web_ui.rs`) run in the `check` jobs against the placeholder.

`just web-e2e` is the browser smoke test (`web/e2e/`, Playwright), and CI's `web e2e` job runs it, one leg per browser. Install the browsers once with `cd web && npx playwright install chromium firefox webkit`. The recipe builds the app and then `reef` and `reef-daemon` embedding it, so it never tests stale binaries; it builds `reef-daemon` with its `testing` feature, which `e2e/phone-push.spec.ts` needs for the fixture's test push server, and a plain `cargo build -p reef-daemon` replaces that binary without the hook. The test starts its own daemon on a scratch state directory in `TMPDIR`, with its own home and configuration, and touches no other daemon. Arguments go to Playwright: `just web-e2e --project=firefox` runs one browser, `--headed` shows it. A failure leaves a trace in `web/test-results/` for `npx playwright show-trace`, with the daemon's logs and every `reef` call attached; CI uploads the same as the `web-e2e-<browser>` artifact. Waits are on the page's state, never on time: ESLint rejects `waitForTimeout` and `networkidle` in `e2e/`, and nothing is retried. A view that later tickets add gets a step in `e2e/smoke.spec.ts`.

To work on the app against a real daemon, run `reef ui --print` with a daemon built after `just web-build` (or any daemon whose `CreateWebSession` works), then start the dev server with `REEF_UI_URL` set to the printed `url`: Vite proxies `/reef.api.v1.` paths to the daemon's listener and rewrites `Host` and `Origin` to its own, so the daemon has no dev mode. Open `http://127.0.0.1:5173/#session=<token>` with the token from the printed session URL. That URL is a credential until the daemon stops; keep it out of issues and logs.

Passkey ceremonies (the Passkeys page, the approval page, **Sign off**) do not work through the dev server: the browser signs the page's origin into every assertion, and the daemon accepts only its own, `http://<its run>.reef.localhost:<its port>` (#346). Preview them on a scratch daemon built after `just web-build`, opened at the URL `reef ui` prints; every other page previews through Vite as before. The end-to-end test `e2e/passkeys.spec.ts` gives Chromium a virtual authenticator; the other browsers skip the steps that need one.

### The Python SDK

The Python SDK is in `sdk/python/` ([ADR 0054](docs/adr/0054-sdks.md), [docs/python-sdk.md](docs/python-sdk.md)). It needs [uv](https://docs.astral.sh/uv/); nothing else in the repository does, and `just ci` does not run it. Its gRPC code and its clients' methods are generated from `crates/reef-api/proto` at every build (`codegen/`, run by the hatchling hook in `hatch_build.py`) and never committed.

```sh
just python-gen      # regenerate the code, for an editor's types after pulling a schema change
just python-check    # generate, ruff, ruff format --check, mypy --strict, the unit tests
just python-test     # the integration tests against scratch daemons, after `cargo build -p reef-vcs -p reef-daemon`
just python-build    # the sdist and wheel into sdk/python/dist, checked by twine
```

CI's `python` job runs all four on Python 3.11 and 3.15, so a schema change the SDK cannot generate fails there (ADR 0029's checklist, item 12). The integration tests start their own daemons from `REEF_BIN_DIR` (default the cargo target's `debug`) on scratch state directories with a space in their path, and touch no other daemon. Socket discovery and remote URLs follow `sdk/fixtures/`, which `reef-client`'s tests read too: change the fixture, not one implementation.

### The TypeScript SDK

The TypeScript SDK is in `sdk/typescript/` ([ADR 0054](docs/adr/0054-sdks.md), [docs/typescript-sdk.md](docs/typescript-sdk.md)). It needs Node (`web/.node-version`, or 22.15 and later) and npm; `cd sdk/typescript && npm ci` once, and `just ci` does not run it. Its messages (`protoc-gen-es`, the web UI's generator) and its client's methods (`codegen/protoc-gen-reef.mjs`) are generated from `crates/reef-api/proto` at every build and never committed.

```sh
just typescript-gen      # regenerate the code, for an editor's types after pulling a schema change
just typescript-check    # ESLint, Prettier, tsc, the build, the unit tests
just typescript-test     # the integration tests against scratch daemons, after `cargo build -p reef-vcs -p reef-daemon`
just typescript-build    # the tarball into sdk/typescript/dist-pack, checked by publint and are-the-types-wrong
```

CI's `typescript` job runs all four on Node 22.15 and 26. The integration tests start their own daemons, as Python's do; the `await using` test runs on Node 24 and later only. Both SDKs read `sdk/fixtures/`, including `page-items.json`, the items of a paged RPC with more than one repeated field.

The app follows a few rules that keep it live and safe; ESLint rejects `setInterval` and `dangerouslySetInnerHTML`:

- No `setInterval`, and `setTimeout` only in `live/backoff.ts`: views update from the streams, never on a timer.
- No `dangerouslySetInnerHTML`, and no API text rendered as HTML or Markdown: repository content may be hostile, and script in the page would run with the session's token.
- State colors (`--state-<name>`) are for object states only, always with the state's shape and word.
- Every runtime dependency runs with the token, so adding one needs a reason in the pull request.

## ADRs

Write an architecture decision record for any choice of dependency, protocol, storage format, on-disk layout, or public API shape that a later contributor could reasonably ask "why" about. Implementation details inside one module do not need one. [docs/adr/README.md](docs/adr/README.md) has the format, the statuses, and the index.

To allocate a number, take the next free one after the highest number in the index (reserved rows count as taken) and claim it in your PR by adding the index row. If another PR merges the same number first, renumber yours. A ticket brief that already assigns a number wins.

## Agents

Agent-authored pull requests are welcome and expected; Reef is built for a world where agents write most of the code, and it is built that way too. State which model produced the work, with its version, in the PR's Authorship section, and add a `Co-Authored-By:` trailer to the commits. The same review bar applies to agent work as to anyone else's: CI must pass, the checklist must be honest, the thermo-nuclear review round must be run and its findings answered, and the person who opens the PR is answerable for it and signs off its commits.

## DCO

Reef uses the [Developer Certificate of Origin](https://developercertificate.org/) instead of a contributor license agreement ([ADR 0010](docs/adr/0010-dco-instead-of-cla.md)). By adding a `Signed-off-by:` line to a commit you certify that you wrote it or otherwise have the right to submit it under the project's Apache 2.0 license. You keep your copyright; nothing is assigned.

Sign off with `git commit -s`, which appends:

```text
Signed-off-by: Your Name <you@example.com>
```

using `user.name` and `user.email` from your git config. Use your real name. The DCO check also requires the sign-off to match the commit's author name and email, so a mismatched `user.email` is the usual cause of a failing check. The DCO check on each PR fails if any commit lacks a sign-off. To fix it:

```sh
git commit --amend -s --no-edit       # the last commit
git rebase --signoff origin/main      # every commit on the branch
git push --force-with-lease
```

For agent-authored commits, the human who submits them signs off and thereby makes the certification on the agent's behalf.

## Release process

Not yet defined; see R4.17 in [docs/dev-phases.md](docs/dev-phases.md).

One rule already holds: a release pull request runs `just changelog` before renaming `## [Unreleased]` in `CHANGELOG.md` (the release workflow refuses a bumped version with fragments in `changelog.d/` or entries under `## [Unreleased]`), and runs `just packages` after the version bump (the release workflow's version check fails without it). The `v<version>` tag follows its merge at once, because the plugin marketplaces in this repository pin that tag ([ADR 0052](docs/adr/0052-harness-packages.md)). The Python and TypeScript SDKs' versions follow the workspace version, so nothing is bumped for them; after the tag's run, check the `PyPI` and `npm` jobs for a warning, as for the tap's and the MCP registry's.

A tag's run takes its job time limits from the tagged commit, so a limit cannot be raised for a tag that exists. `build x86_64-apple-darwin` is the job to watch: a tag builds it without a cache, and it took 42 minutes for v0.5.0, 44 for v0.5.1 and over 45 for v0.6.0, against its limit of 90 (the other targets' is 45).

When GitHub has no hosted macOS arm64 capacity, a tag's Release run fails with `build aarch64-apple-darwin`, `install.sh on macos-15` or `brew install` cancelled after waiting. The `Release retry` workflow then reruns that run's failed jobs automatically, one pass per completed attempt: it retries only jobs cancelled with the check-run annotation `not acquired by Runner of type hosted`, never a real failure or another cancelled job, and refuses to rerun beyond 20 attempts. If the run fails and nothing is retryable, it fails loudly for a human; a real failure still needs a human. To stop it, set the repository variable `RELEASE_RETRY` to `off` (`gh variable set RELEASE_RETRY --body off --repo reef-vcs/reef`), disable the workflow (`gh workflow disable release-retry.yml`), or cancel the Release run itself. A `workflow_dispatch` of `Release retry` runs one pass for one run id, and `treat_cancelled_as_capacity` counts any cancelled job as a capacity cancellation for a dry-run test.
