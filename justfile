set shell := ["bash", "-euo", "pipefail", "-c"]
set positional-arguments

default:
    @just --list

# One-time contributor setup: hooks, nextest, and a note if buf is missing.
setup:
    git config core.hooksPath .githooks
    cargo install cargo-nextest --locked || true
    cargo install cargo-deny --locked || true
    cargo install just --locked || true
    command -v buf >/dev/null || echo "Install buf for 'just api' (ADR 0029): brew install bufbuild/buf/buf, or a release binary from https://github.com/bufbuild/buf/releases"

build:
    cargo build --workspace --all-targets

# What `reef init` writes is the reef:begin/reef:end section of AGENTS.md, plus CLAUDE.md and the
# Claude Code skill (R1.27); anything outside the section is the repository's own.
# Fix a failure with `cargo run -p reef-vcs -- init --agents claude --no-register` and commit.
agent-files:
    cargo run -q -p reef-vcs -- init --agents claude --no-register --check -o text

# Writes the harness packages (R2.25): the plugin trees under plugins/, both marketplaces, and the
# MCPB manifest and registry listing under packaging/, from the agent guide and the MCP tools. A
# test fails until they are current; a release PR runs this after the version bump.
packages:
    REEF_BLESS=1 cargo nextest run -p reef-vcs --bin reef packages_are_current

# Installs the packages into Claude Code, Codex and opencode from this checkout, against the debug
# build, with the harness versions release.yml pins (R2.25). Needs node; run `just build` first.
harness-packages:
    CLAUDE_CODE_VERSION=$(sed -n 's/^  CLAUDE_CODE_VERSION: //p' .github/workflows/release.yml) \
    CODEX_VERSION=$(sed -n 's/^  CODEX_VERSION: //p' .github/workflows/release.yml) \
    OPENCODE_VERSION=$(sed -n 's/^  OPENCODE_VERSION: //p' .github/workflows/release.yml) \
    scripts/test-harness-packages.sh "${CARGO_TARGET_DIR:-target}/debug"

# Unit and integration tests via nextest when present, else cargo test. Doctests always via cargo test.
test *ARGS:
    if command -v cargo-nextest >/dev/null; then cargo nextest run --workspace "$@"; else cargo test --workspace "$@"; fi
    cargo test --workspace --doc

lint:
    cargo clippy --workspace --all-targets --all-features -- -D warnings

fmt:
    cargo fmt --all

fmt-check:
    cargo fmt --all -- --check

doc:
    RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --document-private-items

deny:
    cargo deny check licenses bans sources

# The root and shell/ lock files match their manifests, as the release's `--locked` builds need. A
# cargo command without `--locked` rewrites a stale one and passes, so this runs before any other.
# To fix a failure, run the failing line without `--locked` and commit the lock file.
lock-check:
    cargo metadata --locked --format-version 1 >/dev/null
    cargo metadata --locked --format-version 1 --manifest-path shell/Cargo.toml >/dev/null

# The API schema's lint and formatting (ADR 0029). Building never needs buf; this does.
api:
    buf lint
    buf format --diff --exit-code

# The API schema against another revision: v1 only grows (ADR 0029). From a Reef workspace,
# which has no .git, pass the registered root: just api-breaking /path/to/root/.git#branch=main
api-breaking against=".git#branch=main":
    buf breaking --against "{{against}}"

deny-advisories:
    cargo deny check advisories

# The web UI (R2.18, ADR 0047) needs Node (web/.node-version); nothing else here does. Nothing
# built or generated is committed: a plain `cargo build` embeds a placeholder page, which `reef ui`
# refuses. `web-install` once, then `web-build` before `cargo build` for a daemon with the app.
web-install: _web-ci
    cd web && npm run gen

# The TypeScript generated from the protos, for an editor's types; every npm script regenerates it.
web-gen:
    cd web && npm run gen

# Builds the app into crates/reef-web/assets, which the next `cargo build` embeds.
web-build: _web-ci
    cd web && npm run build

# `npm ci` in web, unless web/node_modules is a Reef store (#278), which npm ci fails to empty.
# A store's link counts even when writable: root may write a mode-0555 store, and must not.
[private]
_web-ci:
    if [ -L web/node_modules ] || { [ -d web/node_modules ] && [ ! -w web/node_modules ]; }; then \
        echo "web/node_modules is a read-only Reef store; skipping npm ci (after a lockfile edit, rebuild it: reef here)" >&2; \
    else \
        cd web && npm ci; \
    fi

# What CI's `web` job runs: lint, typecheck, Vitest, the build, then reef-web's tests against it.
web-check:
    cd web && npm run lint && npm run typecheck && npm test && npm run build
    REEF_WEB_EXPECT_BUILT=1 cargo nextest run -p reef-web

# The web UI in Chromium, Firefox and WebKit against a scratch daemon (#128): builds the app, then
# reef and reef-daemon embedding it, then runs Playwright with ARGS (`--project=firefox`,
# `--headed`). Once: `cd web && npx playwright install chromium firefox webkit`.
web-e2e *ARGS:
    cd web && npm run build
    cargo build -p reef-vcs
    cargo build -p reef-daemon --features testing
    target=$(cargo metadata --no-deps --format-version 1 | node -p 'JSON.parse(require("fs").readFileSync(0)).target_directory'); \
        cd web && REEF_E2E_BIN_DIR="$target/debug" npx playwright test "$@"

# Vite's dev server on http://127.0.0.1:5173, proxying the API to REEF_UI_URL (the `url` from
# `reef ui --print`); open it with that command's `#session=<token>`.
web-dev:
    cd web && npm run dev

# Back to the placeholder: removes the built assets and the generated TypeScript.
web-clean:
    rm -rf crates/reef-web/assets web/src/gen

# The desktop app (shell/, macOS and Linux): format, cargo deny, clippy with warnings denied, the
# app's tests and a debug bundle, as CI's `shell` and `shell-linux` jobs run. shell/deny.toml names
# #408's ignores for proc-macro-error and humantime and the zbus 5 crates `zvariant`, `zbus_names`
# and `zvariant_derive` that `tauri-plugin-single-instance` brings; the notification adapter uses
# zbus directly. Any other unmaintained crate fails here by name.
shell-check:
    cd shell && cargo fmt --check
    cd shell && cargo deny check advisories bans licenses sources
    cd shell && CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/../target}/shell" cargo clippy -- -D warnings
    CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD}/target/shell" cargo test --manifest-path shell/Cargo.toml
    APPLE_SIGNING_IDENTITY=- scripts/shell-build.sh debug

# A debug Reef.app that starts an installed reef, signed with APPLE_SIGNING_IDENTITY, else your
# keychain's Apple Development identity, else ad hoc (then notifications reset at each rebuild).
shell-build:
    scripts/shell-build.sh debug

# The debug app on your own daemon; REEF_SOCKET and REEF_STATE_DIR pick another. On Linux, a debug
# build registers no reef:// handler; the .deb and .rpm installs do.
shell-run:
    if [[ "$(uname -s)" == Linux ]]; then \
        app="$(scripts/shell-build.sh debug)/reef-app"; \
        REEF_SOCKET="${REEF_SOCKET:-}" REEF_STATE_DIR="${REEF_STATE_DIR:-}" "$app"; \
    else \
        open -n "$(scripts/shell-build.sh debug)/Reef.app" --env REEF_SOCKET="${REEF_SOCKET:-}" --env REEF_STATE_DIR="${REEF_STATE_DIR:-}"; \
    fi

# The Linux app against a scratch daemon on a virtual display, with a real notification server
# (R3.41, S1 to S5). Needs `just shell-check`, `just web-build` and both binaries built first.
shell-smoke:
    if [[ "$(uname -s)" != Linux ]]; then echo "shell-smoke runs on Linux only" >&2; exit 2; fi
    scripts/shell-smoke-linux.sh target/shell/debug/reef-app target/debug

# The Python SDK (R2.06, ADR 0054) needs uv (https://docs.astral.sh/uv/); nothing else here does.
# Its gRPC code and methods are generated from the protos at every build and never committed.
# The generated code, for an editor's types; `uv sync` (and every recipe below) regenerates it.
python-gen:
    cd sdk/python && uv run --frozen python codegen/generate.py

# What CI's `python` job runs first: the generation, ruff, mypy --strict, and the unit tests.
python-check:
    cd sdk/python && uv run --frozen python codegen/generate.py
    cd sdk/python && uv run --frozen ruff check src tests codegen hatch_build.py
    cd sdk/python && uv run --frozen ruff format --check src tests codegen hatch_build.py
    cd sdk/python && uv run --frozen mypy
    cd sdk/python && uv run --frozen pytest -m "not integration" -q

# The SDK against scratch daemons: REEF_BIN_DIR, default the cargo target's debug directory
# (after `cargo build -p reef-vcs -p reef-daemon`).
python-test *ARGS:
    cd sdk/python && uv run --frozen python codegen/generate.py
    target=$(cargo metadata --no-deps --format-version 1 | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])'); \
        cd sdk/python && REEF_BIN_DIR="${REEF_BIN_DIR:-$target/debug}" uv run --frozen pytest -m integration -q "$@"

# The sdist and the wheel built from it, into sdk/python/dist, checked by twine.
python-build:
    rm -rf sdk/python/dist
    cd sdk/python && uv build --out-dir dist
    cd sdk/python && uv run --frozen twine check --strict dist/*

# The TypeScript SDK (R2.07, ADR 0054) needs Node (web/.node-version, or 22.15 and later) and
# npm; `cd sdk/typescript && npm ci` once. Its messages and methods are generated from the protos
# at every build and never committed. The generated code, for an editor's types:
typescript-gen:
    cd sdk/typescript && npm run gen

# What CI's `typescript` job runs first: ESLint and Prettier, tsc, the build, and the unit tests
# (the process-lifetime test runs the build).
typescript-check:
    cd sdk/typescript && npm run lint
    cd sdk/typescript && npm run typecheck
    cd sdk/typescript && npm run build
    cd sdk/typescript && npx vitest run --project unit

# The SDK against scratch daemons: REEF_BIN_DIR, default the cargo target's debug directory
# (after `cargo build -p reef-vcs -p reef-daemon`).
typescript-test *ARGS:
    target=$(cargo metadata --no-deps --format-version 1 | node -p 'JSON.parse(require("fs").readFileSync(0)).target_directory'); \
        cd sdk/typescript && REEF_BIN_DIR="${REEF_BIN_DIR:-$target/debug}" npm run test:integration -- "$@"

# The tarball at the workspace version, into sdk/typescript/dist-pack, checked by publint and
# are-the-types-wrong.
typescript-build:
    cd sdk/typescript && npm run build && npm run pack
    cd sdk/typescript && npx publint --strict pack
    cd sdk/typescript && npx attw --profile esm-only dist-pack/*.tgz

# Benchmarks on the REEF_BENCH_PRESET synthetic repo (default medium). See docs/benchmarks.md.
bench *ARGS:
    cargo bench --workspace --bench '*' "$@"

# Workspace creation benchmarks alone (R1.12) on a preset, large by default. `just bench` includes
# them; this is the exit-criterion run. See docs/benchmarks.md.
bench-ws preset="large":
    REEF_BENCH_PRESET="$1" cargo bench -p reef-daemon --bench workspace_create -- --sample-size 10

# Quick local benchmark on the small preset.
bench-quick:
    REEF_BENCH_PRESET=small cargo bench --workspace --bench '*' -- --sample-size 10 --warm-up-time 1 --measurement-time 5

# Generate a synthetic repo under target/synth/<preset> (idempotent). Presets: small, medium, large, xl.
synth preset="large":
    cargo run -p reef-testing --bin reef-synth --release -- gen --out "target/synth/$1" --preset "$1" --seed 42

# SHA-256 over the small seed-1 tree's files and symlinks. Must print the same digest on every
# platform and match crates/reef-testing/synth-small-seed1.sha256; CI's synth-determinism job
# checks both.
synth-digest:
    cargo run -q -p reef-testing --bin reef-synth -- gen --out target/synth/determinism --preset small --seed 1 --force >/dev/null
    cd target/synth/determinism && { find . -type f | LC_ALL=C sort | xargs shasum -a 256; find . -type l | LC_ALL=C sort | while read -r link; do echo "$link -> $(readlink "$link")"; done; } | shasum -a 256 | cut -d' ' -f1

# Print reef's shell completions (bash, zsh, fish, elvish, powershell). Write them where the shell
# looks, for example:
#   zsh:  just completions zsh > ~/.zfunc/_reef        (with `fpath+=~/.zfunc` before compinit)
#   bash: just completions bash > ~/.local/share/bash-completion/completions/reef
#   fish: just completions fish > ~/.config/fish/completions/reef.fish
completions shell="zsh":
    cargo run -q -p reef-vcs -- completions "$1"

# install.sh and the release scripts (R1.28): shellcheck, then a parse by dash, the strictest
# POSIX sh at hand. Needs shellcheck (`brew install shellcheck`, `apt-get install shellcheck`).
installer-lint:
    shellcheck install.sh scripts/*.sh
    if command -v dash >/dev/null; then dash -n install.sh; else sh -n install.sh; fi

# install.sh against a tarball of the debug build, into a scratch HOME (R1.28). Run `just build`
# first.
installer: installer-lint
    scripts/test-install.sh --build-dir "${CARGO_TARGET_DIR:-target}/debug"

# Agent onboarding benchmark (RX.07): a real Claude Code agent per trial, so it needs `claude` and
# ANTHROPIC_API_KEY, and each trial may spend up to $2. Takes the brief's `scenario=A trials=1`
# form or the binary's flags; results in crates/reef-testing/onboarding/results. See
# docs/onboarding-benchmark.md.
onboarding *ARGS:
    cargo build -p reef-vcs -p reef-daemon -p reef-testing --bins
    args=(run --reef-bin-dir "${CARGO_TARGET_DIR:-target}/debug"); \
    for arg in "$@"; do \
        case "$arg" in \
            scenario=*) args+=(--scenario "${arg#scenario=}") ;; \
            trials=*) args+=(--trials "${arg#trials=}") ;; \
            *) args+=("$arg") ;; \
        esac; \
    done; \
    "${CARGO_TARGET_DIR:-target}/debug/reef-onboarding" "${args[@]}"

# Token-efficiency benchmark (R2.17): `just tokens scripted` is free (ANTHROPIC_API_KEY adds the
# `anthropic` counter); `just tokens live` runs a real agent per trial, up to $1 each. Takes
# `question=`, `arm=` and `trials=` after the subcommand, or the binary's flags; results in
# crates/reef-testing/tokens/results. Run from a full clone: the fixture is built from its
# history. See docs/token-benchmark.md.
tokens COMMAND *ARGS:
    cargo build -p reef-vcs -p reef-daemon
    cargo build -p reef-testing --bin reef-tokens --features tokenizers
    args=("$1"); shift; \
    if [ "${args[0]}" != report ]; then args+=(--reef-bin-dir "${CARGO_TARGET_DIR:-target}/debug"); fi; \
    for arg in "$@"; do \
        case "$arg" in \
            question=*) args+=(--question "${arg#question=}") ;; \
            arm=*) args+=(--arm "${arg#arm=}") ;; \
            trials=*) args+=(--trials "${arg#trials=}") ;; \
            *) args+=("$arg") ;; \
        esac; \
    done; \
    "${CARGO_TARGET_DIR:-target}/debug/reef-tokens" "${args[@]}"

# The token benchmark's fixture and truth, end to end (R2.17's ignored test). Needs the checkout's
# full history; about a minute.
tokens-check:
    cargo build -p reef-vcs -p reef-daemon
    cargo nextest run -p reef-testing --features tokenizers --test tokens --run-ignored all

# Model-checks how a workspace's life ends (TLA+, formal/workspace-release); needs Java or Docker.
# `just formal --mutants` also proves each property can fail. See
# .claude/skills/workspace-release/SKILL.md.
formal *ARGS:
    formal/workspace-release/check.sh {{ARGS}}

# Folds changelog.d/ fragments into CHANGELOG.md's Unreleased section (#603).
changelog:
    scripts/changelog-fold.sh

# Checks changelog fragments and their fold without changing the checkout (#603), and how
# release notes are cut to fit a GitHub Release.
changelog-check:
    scripts/test-changelog-fold.sh
    scripts/test-release-notes.sh
    d=$(mktemp -d); trap 'rm -rf "$d"' EXIT; cp -R CHANGELOG.md changelog.d "$d"; scripts/changelog-fold.sh "$d"

# When CI's macOS jobs run (scripts/ci-mac-plan.sh), tested on scratch repositories.
ci-plan-check:
    scripts/test-ci-mac-plan.sh

# Every relative link in the repository's Markdown resolves (R1.24).
doc-links:
    scripts/doc-links.sh

# Everything CI runs, in CI order.
ci: lock-check fmt-check api doc-links changelog-check ci-plan-check lint build agent-files installer test doc deny

# Before pushing: the lock files, rustfmt, the doc links, the changelog check, cargo deny and
# clippy, which are CI's quick gates and cancel the rest of a pull request's run when they fail,
# then the agent files and the installer lint. A minute or two warm, against the files in this directory. jj,
# and so a Reef workspace, runs no git hooks, so the pre-commit hook does not catch these there.
# Not covered: code compiled only on another platform (clippy on macOS skips the Linux code) and
# the API schema's breaking check (`just api-breaking`). The API schema and the installer lint
# need buf and shellcheck, and are skipped with a warning without them; CI still runs both.
preflight: lock-check fmt-check doc-links changelog-check ci-plan-check
    if command -v shellcheck >/dev/null; then {{just_executable()}} installer-lint; else echo "preflight: shellcheck is not installed, so the installer was not linted" >&2; fi
    if command -v buf >/dev/null; then {{just_executable()}} api; else echo "preflight: buf is not installed, so the API schema was not checked (brew install bufbuild/buf/buf)" >&2; fi
    {{just_executable()}} deny lint doc agent-files

clean:
    cargo clean

# Lists idle Cargo build output and the Linux build volumes; --delete removes them (AGENTS.md).
free-disk *ARGS:
    scripts/free-disk.sh "$@"
