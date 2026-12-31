#!/usr/bin/env bash
# Tests scripts/ci-mac-plan.sh on scratch repositories, each change merged as CI merges a pull
# request. CI's `rustfmt` job and `just ci-plan-check` run it.
set -euo pipefail

script="$(cd "$(dirname "$0")" && pwd)/ci-mac-plan.sh"
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
export GIT_AUTHOR_NAME=test GIT_AUTHOR_EMAIL=test@example.com
export GIT_COMMITTER_NAME=test GIT_COMMITTER_EMAIL=test@example.com

hosted='"macos-15"'
mac='["self-hosted", "macOS", "ARM64", "reef-mac"]'
failed=0

# write PATH LINE...
write() {
    mkdir -p "$(dirname "$1")"
    printf '%s\n' "${@:2}" >"$1"
}

# A [[package]] of a Cargo.lock, from crates.io unless a fourth argument says it is a member.
package() {
    printf '[[package]]\nname = "%s"\nversion = "%s"\n' "$1" "$2"
    [[ ${3:-} == member ]] || printf 'source = "registry+https://github.com/rust-lang/crates.io-index"\n'
    printf '\n'
}

git init -q -b main "$scratch/repo"
cd "$scratch/repo"
write docs/guide.md '# Guide'
write crates/reef-lib/src/names.rs 'pub fn name() {}'
write crates/reef-lib/src/os.rs '#[cfg(target_os = "macos")]' 'pub fn clone() {}'
write crates/reef-lib/src/unix.rs 'use std::os::unix::fs::PermissionsExt;'
write crates/reef-daemon/src/watcher/poll.rs 'pub fn poll() {}'
write scripts/plain.sh 'echo hello'
write sdk/python/src/reef/socket.py 'PATH = "reef.sock"'
write web/src/platform.ts 'const mac = "darwin";'
write crates/reef-lib/src/save.rs 'fn save() {' '    file.sync_all();' '}'
{ package reef-lib 0.1.0 member; package serde 1.0.0; package libc 0.2.0; } >Cargo.lock
git add -A
git commit -qm base
base=$(git rev-parse HEAD)

# change COMMAND...: HEAD becomes the merge commit of one commit, made by COMMAND, onto the base.
change() {
    git checkout -qf -B pr "$base"
    git clean -qfd
    "$@"
    git add -A
    git commit -qm change --allow-empty
    git checkout -qf -B merged "$base"
    git merge -q --no-ff -m merge pr
}

# expect NAME MACOS RUNNER [VAR=VALUE...]: the plan of HEAD, by default for a pull request from a
# branch of this repository, without the label, with the self-hosted Mac on.
expect() {
    local name=$1 macos=$2 runner=$3 os got want
    shift 3
    os='["ubuntu-24.04"]'
    [[ $macos == true ]] && os='["ubuntu-24.04", "macos-15"]'
    want=$(printf 'macos=%s\nos=%s\nmacos_runner=%s' "$macos" "$os" "$runner")
    got=$(env EVENT=pull_request MACOS_RUNNER=self-hosted SAME_REPO=true AUTHOR=someone \
        LABELLED=false "$@" bash "$script" 2>"$scratch/log") || got="exit $?"
    if [[ $got != "$want" ]]; then
        printf 'FAIL %s\n  want: %s\n  got:  %s\n  log:  %s\n' "$name" \
            "${want//$'\n'/ }" "${got//$'\n'/ }" "$(cat "$scratch/log")" >&2
        failed=1
    fi
}

# broken TOOL PATTERN [STATUS [MESSAGE]]: PATH for a TOOL that exits with STATUS on arguments
# matching PATTERN, after printing MESSAGE, and is the real one on any other.
broken() {
    local bin="$scratch/broken-$1" real
    real=$(command -v "$1")
    mkdir -p "$bin"
    # shellcheck disable=SC2016 # MESSAGE is quoted into the stub as it is
    cat >"$bin/$1" <<STUB
#!/bin/sh
case "\$*" in
$2) ${4:+echo '$4' >&2; }exit ${3:-1} ;;
esac
exec "$real" "\$@"
STUB
    chmod +x "$bin/$1"
    echo "PATH=$bin:$PATH"
}

# unreadable PATH: its blob at HEAD is gone from the object store until `readable`.
unreadable() {
    local blob
    blob=$(git rev-parse "HEAD:$1")
    lost=.git/objects/${blob:0:2}/${blob:2}
    mv "$lost" "$scratch/lost"
}
readable() {
    mv "$scratch/lost" "$lost"
}

# decided_by TEXT: the last plan's log names it.
decided_by() {
    if ! grep -qF -- "$1" "$scratch/log"; then
        printf 'FAIL the log does not name %s: %s\n' "$1" "$(cat "$scratch/log")" >&2
        failed=1
    fi
}

change write docs/guide.md '# Guide' 'More, about macOS and target_os.'
expect "docs only" false "$mac"
expect "docs only, labelled" true "$mac" LABELLED=true
expect "docs only, push to main" true "$mac" EVENT=push LABELLED=
expect "docs only, manual run" true "$mac" EVENT=workflow_dispatch LABELLED=
expect "docs only, push, Mac away" true "$hosted" EVENT=push MACOS_RUNNER= LABELLED=

change write crates/reef-lib/src/os.rs '#[cfg(target_os = "macos")]' 'pub fn clone_tree() {}'
expect "macOS code" true "$mac"
decided_by crates/reef-lib/src/os.rs
expect "a fork" false "$hosted" SAME_REPO=false
expect "a fork, labelled" true "$hosted" SAME_REPO=false LABELLED=true
expect "Dependabot" false "$hosted" AUTHOR='dependabot[bot]'
expect "Dependabot, labelled" true "$hosted" AUTHOR='dependabot[bot]' LABELLED=true
expect "Mac away" false "$hosted" MACOS_RUNNER=
expect "Mac away, labelled" true "$hosted" MACOS_RUNNER= LABELLED=true

change write crates/reef-lib/src/names.rs 'pub fn renamed() {}'
expect "portable code" false "$mac"

change write crates/reef-lib/src/unix.rs 'use std::os::unix::fs::MetadataExt;'
expect "what Linux and macOS share" false "$mac"

change rm crates/reef-lib/src/os.rs
expect "a deleted macOS file" true "$mac"
decided_by crates/reef-lib/src/os.rs

change write crates/reef-lib/src/os.rs 'pub fn clone() {}'
expect "the last macOS line removed" true "$mac"

change git mv crates/reef-daemon/src/watcher/poll.rs crates/reef-daemon/src/poll.rs
expect "a file renamed out of the watcher" true "$mac"
decided_by crates/reef-daemon/src/watcher/poll.rs

change git mv docs/guide.md docs/manual.md
expect "a renamed document" false "$mac"

change write crates/reef-lib/src/names.rs 'use nix::sys::signal::kill;'
expect "a system call" true "$mac"
decided_by crates/reef-lib/src/names.rs

change write crates/reef-lib/tests/names.rs 'use libc::getuid;'
expect "a system call in a test" false "$mac"

for call in statvfs statfs getrlimit; do
    change write crates/reef-lib/tests/common/disk.rs "fn free() { $call(); }"
    expect "$call in a test, whose width differs there" true "$mac"
done
change write crates/reef-lib/benches/open.rs 'const LIMIT: u64 = rlimit::MAX;'
expect "rlimit in a bench" true "$mac"

for call in sync_all sync_data fullfsync 'fs::rename' create_dir_all remove_dir; do
    change write crates/reef-lib/src/names.rs "fn f() { $call(); }"
    expect "a changed line with $call" true "$mac"
    decided_by crates/reef-lib/src/names.rs
done

change write crates/reef-lib/src/save.rs 'fn save() {' '}'
expect "a removed sync_all" true "$mac"

change write crates/reef-lib/src/save.rs 'fn store() {' '    file.sync_all();' '}'
expect "a change beside an unchanged sync_all" false "$mac"

change write crates/reef-lib/tests/names.rs 'fn f() { create_dir(); }'
expect "a changed line in a test" false "$mac"

change eval 'write .gitattributes "*.rs binary"; write crates/reef-lib/src/names.rs "fn f() { sync_all(); }"'
expect "a changed line in a file git calls binary" true "$mac"

for path in .github/workflows/ci.yml rust-toolchain.toml .cargo/config.toml .config/nextest.toml \
    install.sh scripts/mac-runner.sh scripts/package.sh scripts/ci-flaky-tests.py justfile \
    shell/src/main.rs crates/reef-shell/src/menu.rs \
    crates/reef-daemon/src/backend/copy.rs crates/reef-daemon/src/snapshot/journal.rs \
    crates/reef-daemon/src/workspace/disk.rs crates/reef-daemon/src/build/mod.rs \
    crates/reef-executor/src/sandbox.rs crates/reef-client/src/git_guard.rs \
    crates/reef-client/src/paths.rs sdk/fixtures/sockets.json; do
    change write "$path" 'changed'
    expect "$path" true "$mac"
    decided_by "$path"
done

change write scripts/plain.sh 'echo "Darwin and macOS"'
expect "a script no macOS job runs" false "$mac"

change write sdk/python/src/reef/socket.py 'DARWIN = sys.platform == "darwin"'
expect "SDK code that asks the system" true "$mac"

change write crates/reef-lib/src/names.rs 'pub const OS: &str = std::env::consts::OS;'
expect "the system's name as a value" false "$mac"

change write web/src/platform.ts 'const mac = "Darwin";'
expect "the web UI, which no macOS job builds" false "$mac"

change write 'docs/a [b] *.md' 'text'
expect "a name with spaces and globs" false "$mac"

change eval '{ package reef-lib 0.2.0 member; package serde 1.0.0; package libc 0.2.0; } >Cargo.lock'
expect "Cargo.lock: the workspace's version" false "$mac"

change eval '{ package reef-lib 0.1.0 member; package serde 1.0.0; package libc 0.2.1; } >Cargo.lock'
expect "Cargo.lock: a new crate version" true "$mac"
decided_by 'libc 0.2.1'

change eval '{ package reef-lib 0.2.0 member; package serde 1.0.0; package libc 0.2.0; } >Cargo.lock'
expect "a failing comm" true "$mac" "$(broken comm '*')"
# shellcheck disable=SC2016 # the stub matches the awk program's text
expect "a failing awk on comm's output" true "$mac" "$(broken awk '*"print \$1, \$2"*')"
expect "a failing awk on the lockfile" true "$mac" "$(broken awk '*source*')"
expect "a failing sort" true "$mac" "$(broken sort '*')"
expect "a failing tr" true "$mac" "$(broken tr '*')"

change write crates/reef-lib/src/names.rs 'pub fn renamed() {}'
expect "a failing git grep" true "$mac" "$(broken git 'grep*' 128)"
expect "a git grep that finds nothing and complains" true "$mac" \
    "$(broken git 'grep*' 1 'error: unable to read')"
expect "a failing diff of the changed lines" true "$mac" "$(broken git 'diff*-G*')"

change write crates/reef-lib/tests/names.rs '// a blob of its own, outside src'
unreadable crates/reef-lib/tests/names.rs
expect "an unreadable file" true "$mac"
readable

change write 'shell/a
::set-output name=macos::false ##[error]b' 'changed'
expect "a file name that is a workflow command" true "$mac"
decided_by 'shell/a'
if [[ $(wc -l <"$scratch/log") -ne 1 ]] || grep -qF '##[' "$scratch/log"; then
    printf 'FAIL the log carries a workflow command: %s\n' "$(cat "$scratch/log")" >&2
    failed=1
fi

change rm Cargo.lock
expect "Cargo.lock that cannot be read" true "$mac"

change true
expect "an empty list" true "$mac"

change write docs/guide.md '# Manual'
expect "an unreadable list" true "$mac" BASE=0000000000000000000000000000000000000001
git checkout -qf pr
expect "not a merge commit" true "$mac"
expect "an unreadable list, on a fork" false "$hosted" SAME_REPO=false

if ((failed)); then
    exit 1
fi
echo "ci-mac-plan: ok"
