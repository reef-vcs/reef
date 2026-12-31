#!/usr/bin/env bash
# Whether CI's macOS jobs run, and where: ci.yml's `plan` job appends this script's output to
# GITHUB_OUTPUT, and the reason, on stderr, goes to the job's log.
#
# Reads EVENT, MACOS_RUNNER, SAME_REPO, AUTHOR and LABELLED (see ci.yml). Pushes to main and
# manual runs take every macOS job. An unlabelled pull request takes them only if it would reach
# the self-hosted Mac and changes a file that can behave differently on macOS. The files are those
# between BASE and HEAD, by default the base branch and a pull request's merge commit, renames as
# a delete and an add. Whatever cannot be read counts as a yes.
set -euo pipefail

base=${BASE:-}
head=${HEAD:-HEAD}

# Files that count by where they are: the build's and the runner's configuration, the installer and
# the other scripts the macOS jobs run, the desktop app, and the modules about watching, snapshots,
# disks, builds, sandboxes and sockets.
paths='^(\.github/workflows/ci\.yml|rust-toolchain(\.toml)?|\.cargo/.*|\.config/nextest\.toml|justfile'
paths+='|install\.sh|scripts/(ci-mac-plan|mac-runner.*|test-install|package|version|shell-build)\.sh'
paths+='|scripts/ci-flaky-tests\.py|shell/.*|crates/reef-shell/.*|sdk/fixtures/.*'
paths+='|crates/reef-daemon/src/(.*/)?(watcher|backend|snapshot|disk|build)(/.*|\.rs)'
paths+='|crates/reef-executor/src/sandbox\.rs|crates/reef-client/src/(git_guard|paths)\.rs)$'

# What counts in any other file, in its old version or its new one.
rust='target_os|target_vendor|target_family|kqueue|FSEvents|fsevent|clonefile|[Ss]eatbelt|sandbox-exec'
# Raw system calls, in what ships. `std::os::unix` is the same on Linux, and is not one.
syscalls='(^|[^a-z_])(libc|rustix|nix)::'
# In tests and benches only these calls, whose types differ there and so may not compile.
widths='statv?fs|rlimit'
# Durability and directory calls that differ there, in the changed lines of what ships: whole
# files would count too many.
changes='sync_all|sync_data|fullfsync|fs::rename|create_dir|remove_dir'
manifest='target_os|target_vendor|target_family|apple'
sdk='[Dd]arwin|macOS|sys\.platform|process\.platform'

scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
why=

# The registry and git crates of a revision's Cargo.lock: a version bump of Reef's own is not one.
locked() {
    git cat-file blob "$1:Cargo.lock" >"$scratch/lock" || return 1
    awk '$1 == "[[package]]" { name = version = "" }
        $1 == "name" { name = $3 }
        $1 == "version" { version = $3 }
        $1 == "source" { print name, version, $3 }' "$scratch/lock" | tr -d '"' | LC_ALL=C sort
}

# matches FILE PATTERN: either version of it does, or cannot be read. git grep exits 1, as for no
# match, on a blob it cannot read, and says so only on stderr.
matches() {
    local status=0 errors
    errors=$(git grep -qE "$2" "$base" "$head" -- ":(literal)$1" 2>&1) || status=$?
    ((status != 1)) || [[ -n $errors ]]
}

# changes FILE PATTERN: a line added to it or removed from it does, or the diff cannot be read.
changes() {
    local found
    found=$(git diff --no-renames --no-ext-diff --no-textconv --text --name-only -G"$2" \
        "$base" "$head" -- ":(literal)$1" 2>&1) || return 0
    [[ -n $found ]]
}

# Sets `why` to the first changed file that can behave differently on macOS; fails if none can.
needs_mac() {
    local file added
    if [[ -z $base ]]; then
        # Only a merge commit's first parent spans the whole pull request.
        if ! git rev-parse -q --verify "$head^2" >/dev/null; then
            why="$head is not a pull request's merge commit"
            return 0
        fi
        base="$head^1"
    fi
    if ! git diff --no-renames --name-only -z "$base" "$head" -- >"$scratch/changed"; then
        why="the changed files cannot be listed"
        return 0
    fi
    if [[ ! -s $scratch/changed ]]; then
        why="the list of changed files is empty"
        return 0
    fi
    while IFS= read -r -d '' file; do
        why=$file
        if [[ $file =~ $paths ]]; then
            return 0
        fi
        case $file in
            Cargo.lock)
                # A new version of a crate with macOS code can break there and nowhere else.
                if ! locked "$base" >"$scratch/old" || ! locked "$head" >"$scratch/new"; then
                    why="Cargo.lock cannot be read"
                    return 0
                fi
                if ! added=$(LC_ALL=C comm -13 "$scratch/old" "$scratch/new" | awk '{ print $1, $2 }'); then
                    why="Cargo.lock cannot be compared"
                    return 0
                fi
                if [[ -n $added ]]; then
                    why="Cargo.lock: ${added//$'\n'/, }"
                    return 0
                fi
                ;;
            crates/*/src/*.rs)
                if matches "$file" "$rust|$syscalls" || changes "$file" "$changes"; then
                    return 0
                fi
                ;;
            *.rs) matches "$file" "$rust|$widths" && return 0 ;;
            Cargo.toml | */Cargo.toml) matches "$file" "$manifest" && return 0 ;;
            sdk/*.py | sdk/*.ts | sdk/*.mjs) matches "$file" "$sdk" && return 0 ;;
        esac
    done <"$scratch/changed"
    return 1
}

runner='"macos-15"'
self_hosted=false
if [[ ${MACOS_RUNNER:-} == self-hosted && ${SAME_REPO:-} == true && ${AUTHOR:-} != 'dependabot[bot]' ]]; then
    runner='["self-hosted", "macOS", "ARM64", "reef-mac"]'
    self_hosted=true
fi

macos=true
if [[ ${EVENT:-} != pull_request ]]; then
    why="not a pull request"
elif [[ ${LABELLED:-} == true ]]; then
    why="labelled macos"
elif [[ $self_hosted != true ]]; then
    macos=false
    why="a pull request gets GitHub's macOS only by the macos label"
elif ! needs_mac; then
    macos=false
    why="no changed file can behave differently on macOS"
fi

os='["ubuntu-24.04"]'
[[ $macos == true ]] && os='["ubuntu-24.04", "macos-15"]'
# The reason can hold a file's or a crate's name from the pull request, and the runner takes
# workflow commands from stderr: at the start of a line, or `##[` anywhere in one.
why=${why//[[:cntrl:]]/?}
why=${why//'##['/'## ['}
echo "macOS legs: $macos, on $runner ($why)" >&2
echo "macos=$macos"
echo "os=$os"
echo "macos_runner=$runner"
