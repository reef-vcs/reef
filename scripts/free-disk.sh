#!/usr/bin/env bash
# Frees the disk that Cargo build output takes. Every agent checkout builds its
# own target directory, one ticket here takes 20-140 GB, and a full disk fails
# writes everywhere: builds, the daemon's snapshots, agents' own databases.
# AGENTS.md says when to run it: at the start of every ticket, and when a write
# fails with ENOSPC ("No space left on device", "database or disk is full").
#
#   scripts/free-disk.sh                     # report only; `just free-disk`
#   scripts/free-disk.sh --delete            # delete; `just free-disk --delete`
#   scripts/free-disk.sh [--delete] ROOT...  # scan these roots, not the defaults
#
# With --delete it removes:
# - this checkout's target directory ($CARGO_TARGET_DIR, else <checkout>/target) unless
#   it is in use or was written in the last 15 minutes;
# - every other Cargo target directory (a directory named `target` holding
#   CACHEDIR.TAG) under the roots, unless it is in use or was written in the
#   last 24 hours, which means another agent may come back to it;
# - the reef-target and reef-tmp Docker volumes (the Linux build cache) unless
#   a container holds them, then, on macOS, trims Docker Desktop's disk so the
#   space returns to the host.
# A target directory is in use when a process runs from it, has its working
# directory in it, or holds its .cargo-lock (a build), or a cargo, rustc or
# nextest process works in the checkout around it. The check runs just before
# each deletion, and when it cannot run the directory is kept. A target
# directory is one whose CACHEDIR.TAG says cargo created it; only those are
# removed, never source. The default roots are $TMPDIR, /tmp and Reef's
# workspace and state directories. A directory holding a .git, .jj or
# Cargo.toml in its top two levels is never removed. Targets inside mounted
# Linux workspaces, and their overlay upper and work directories, are left
# alone: releasing the workspace removes them. Every directory kept is listed
# with the reason; ask the user before deleting one of those by hand.
#
# Limits: without root, lsof and /proc show only this user's processes, so
# another user's build (a CI runner's) is protected by the idle time alone.

set -euo pipefail
unset CDPATH

own_idle_minutes=15
other_idle_minutes=$((24 * 60))
delete=false
roots=()
for arg in "$@"; do
    case "$arg" in
        --delete) delete=true ;;
        -h | --help)
            sed -n '2,/^$/s/^# \{0,1\}//p' "$0"
            exit 0
            ;;
        -*)
            echo "free-disk: unknown option $arg (try --help)" >&2
            exit 2
            ;;
        *) roots+=("$arg") ;;
    esac
done

checkout=$(cd "$(dirname "$0")/.." && env pwd -P)
own_target=${CARGO_TARGET_DIR:-$checkout/target}
if [ -d "$own_target" ] && resolved=$(cd "$own_target" 2>/dev/null && env pwd -P); then own_target=$resolved; fi

# Paths are compared as bytes. They come from the external pwd (getcwd), which
# spells them as they are on disk, as lsof and /proc do; bash's builtin pwd
# keeps the caller's case and Unicode normalization.

# Report lines must not stop the run: on a full disk stdout may be a file there.
# The external printf, not the builtin: a failed builtin write stays in bash's
# buffer, and the next subshell flushes it into whatever it writes to, such as
# the list of targets.
# shellcheck disable=SC2059 # say is printf: its callers pass the format.
say() {
    env printf "$@" 2>/dev/null || true
}

if [ ${#roots[@]} -eq 0 ]; then
    roots=("${TMPDIR:-/tmp}" /tmp "$HOME/.reef" "$HOME/Library/Application Support/reef/repos"
        "${XDG_STATE_HOME:-$HOME/.local/state}/reef/repos")
fi

free_space() {
    local line
    line=$(df -h "$checkout" 2>/dev/null | awk 'NR == 2 { print "free: " $4 " of " $2 " on " $NF }' || true)
    if [ -n "$line" ]; then say '%s\n' "$line"; fi
}

is_cargo_target() {
    grep -qs 'created by cargo' "$1/CACHEDIR.TAG"
}

# Names the source a directory holds in its top two levels, if any, so a
# mis-set CARGO_TARGET_DIR that cargo once tagged is never removed.
holds_source() {
    find "$1" -mindepth 1 -maxdepth 2 \( -name .git -o -name .jj -o -name Cargo.toml \) -print -quit 2>/dev/null
}

# Every process's working directory and executable, and the processes holding
# a file under target directory $1 open (cargo holds .cargo-lock for a whole
# build), one per line: "<pid>\t<command>\t<kind>\t<path>".
held_paths() {
    local target=$1 lock pattern
    # lsof on macOS, run in a UTF-8 locale so it does not escape non-ASCII
    # bytes; /proc elsewhere, which needs no locale.
    if [ "$(uname -s)" = Darwin ]; then
        {
            LC_ALL=en_US.UTF-8 lsof -nP -w -d cwd,txt -F pcfn 2>/dev/null || true
            for lock in "$target"/*/.cargo-lock "$target"/*/*/.cargo-lock; do
                if [ -e "$lock" ]; then LC_ALL=en_US.UTF-8 lsof -nP -w -F pcfn -- "$lock" 2>/dev/null || true; fi
            done
        } | awk '
            /^p/ { pid = substr($0, 2) }
            /^c/ { cmd = substr($0, 2) }
            /^f/ { kind = substr($0, 2) }
            /^n/ { print pid "\t" cmd "\t" kind "\t" substr($0, 2) }'
    else
        # -lname takes a glob: escape the glob characters in the path.
        pattern="$(printf '%s' "$target" | sed 's/[][*?\\]/\\&/g')/*"
        {
            find /proc/[0-9]*/cwd /proc/[0-9]*/exe -maxdepth 0 -printf '%h\t%f\t%l\n' 2>/dev/null || true
            find /proc/[0-9]*/fd -mindepth 1 -maxdepth 1 -lname "$pattern" -printf '%h\tfd\t%l\n' 2>/dev/null || true
        } | awk -F '\t' '{
            split($1, part, "/"); pid = part[3]; cmd = ""
            getline cmd < ("/proc/" pid "/comm"); close("/proc/" pid "/comm")
            print pid "\t" cmd "\t" ($2 == "exe" ? "txt" : $2) "\t" $3 }'
    fi
}

# How the process list spells directory $1: on macOS lsof escapes some
# characters (a backslash, invisible Unicode), so ask lsof for the cwd of a
# shell started there; /proc prints paths as they are. Empty when it fails.
listed_path() {
    if [ "$(uname -s)" = Darwin ]; then
        (cd "$1" 2>/dev/null && LC_ALL=en_US.UTF-8 sh -c 'exec lsof -nP -w -a -p $$ -d cwd -Fn' 2>/dev/null) |
            sed -n 's/^n//p' || true
    else
        (cd "$1" 2>/dev/null && env pwd -P) || true
    fi
}

# Prints why target directory $1 is in use and succeeds, or fails when nothing
# uses it. Fails closed: an empty process list or a failed check counts as in
# use. A pipe, not a here-string or temp file, so it still works on a full disk.
in_use() {
    local target=$1 out status=0 t c
    case $target in
        *[[:cntrl:]]*)
            echo "its path has control characters, which the process list escapes"
            return 0
            ;;
    esac
    t=$(listed_path "$target") c=$(listed_path "$(dirname "$target")")
    if [ -z "$t" ] || [ -z "$c" ]; then
        echo "its path could not be looked up in the process list"
        return 0
    fi
    t=${t%/}/ c=${c%/}/
    # Paths reach awk through the environment: -v would process backslashes.
    out=$(held_paths "$target" | T=$t C=$c awk -F '\t' '
        BEGIN { t = ENVIRON["T"]; c = ENVIRON["C"] }
        { seen++; path = $4 "/" }
        !found && (substr(path, 1, length(t)) == t ||
            ($3 == "cwd" && $2 ~ /^(cargo|rustc|cargo-nextest|nextest)$/ &&
                substr(path, 1, length(c)) == c)) { print $2 " pid " $1; found = 1 }
        END {
            if (!seen) { print "the process list was empty"; exit 0 }
            exit !found
        }') || status=$?
    case $status in
        0) printf '%s\n' "$out" ;;
        1) return 1 ;;
        *) echo "the in-use check failed" ;;
    esac
}

written_within() {
    [ -n "$(find "$1" -maxdepth 3 -mmin "-$2" -print -quit 2>/dev/null)" ]
}

size_of() {
    du -sh "$1" 2>/dev/null | cut -f1 || true
}

targets() {
    if is_cargo_target "$own_target"; then printf '%s\n' "$own_target"; fi
    local root
    for root in "${roots[@]}"; do
        [ -d "$root" ] || continue
        find "$(cd "$root" && env pwd -P)" -xdev \
            \( -name node_modules -o -name .git -o -name .jj -o -name '*.upper' -o -name '*.work' \) -prune \
            -o -type d -name target -prune -print 2>/dev/null || true
    done | while IFS= read -r t; do
        if [ "$t" != "$own_target" ] && is_cargo_target "$t"; then printf '%s\n' "$t"; fi
    done | sort -u
}

free_space
action="would delete"
if $delete; then action=deleted; fi
while IFS= read -r t; do
    [ -d "$t" ] || continue
    idle=$other_idle_minutes idle_text="24 hours"
    if [ "$t" = "$own_target" ]; then idle=$own_idle_minutes idle_text="$own_idle_minutes minutes"; fi
    size=$(size_of "$t")
    source=$(holds_source "$t") || source=${source:-"the source check failed"}
    if [ -n "$source" ]; then
        say 'keep          %6s  %s  (holds source: %s)\n' "$size" "$t" "$source"
    elif user=$(in_use "$t"); then
        say 'keep          %6s  %s  (in use: %s)\n' "$size" "$t" "$user"
    elif written_within "$t" "$idle"; then
        say 'keep          %6s  %s  (written in the last %s)\n' "$size" "$t" "$idle_text"
    elif $delete && ! rm -rf "$t" 2>/dev/null; then
        say 'failed        %6s  %s  (rm -rf failed; delete what is left by hand)\n' "$size" "$t"
    else
        say '%-13s %6s  %s\n' "$action" "$size" "$t"
    fi
done < <(targets)

if ! command -v docker >/dev/null; then
    :
elif ! docker info >/dev/null 2>&1; then
    say 'skip          docker volumes  (Docker is not running)\n'
else
    trimmed=false
    for volume in reef-target reef-tmp; do
        docker volume inspect "$volume" >/dev/null 2>&1 || continue
        holder=$(docker ps -aq --filter "volume=$volume" 2>/dev/null | head -1 || true)
        if [ -n "$holder" ]; then
            say 'keep          docker volume %s  (container %s holds it)\n' "$volume" "$holder"
        elif ! $delete; then
            say 'would delete  docker volume %s\n' "$volume"
        elif docker volume rm "$volume" >/dev/null 2>&1; then
            say 'deleted       docker volume %s\n' "$volume"
            trimmed=true
        else
            say 'keep          docker volume %s  (docker volume rm failed)\n' "$volume"
        fi
    done
    if $trimmed && [ "$(uname -s)" = Darwin ] &&
        ! docker run --rm --privileged --pid=host alpine:3.22 nsenter -t 1 -m -- fstrim -a >/dev/null 2>&1; then
        say "failed        fstrim of Docker Desktop's disk; the space returns to the host later\n"
    fi
fi

if $delete; then free_space; fi
