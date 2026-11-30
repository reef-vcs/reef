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
# - this checkout's target directory ($CARGO_TARGET_DIR, else ./target) unless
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
# workspace and state directories; overlay upper and work directories of
# mounted Linux workspaces are skipped. Every directory kept is listed with the
# reason; ask the user before deleting one of those by hand.

set -euo pipefail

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

checkout=$(cd "$(dirname "$0")/.." && pwd -P)
own_target=${CARGO_TARGET_DIR:-$checkout/target}
if [ -d "$own_target" ]; then own_target=$(cd "$own_target" && pwd -P); fi

if [ ${#roots[@]} -eq 0 ]; then
    roots=("${TMPDIR:-/tmp}" /tmp "$HOME/.reef" "$HOME/Library/Application Support/reef/repos"
        "${XDG_STATE_HOME:-$HOME/.local/state}/reef/repos")
fi

free_space() {
    df -h "$checkout" | awk 'NR == 2 { print "free: " $4 " of " $2 " on " $NF }' || true
}

is_cargo_target() {
    grep -qs 'created by cargo' "$1/CACHEDIR.TAG"
}

# Every process's working directory and executable, and the processes holding
# a file under target directory $1 open (cargo holds .cargo-lock for a whole
# build), one per line: "<pid>\t<command>\t<kind>\t<path>".
held_paths() {
    local target=$1 lock
    if command -v lsof >/dev/null; then
        {
            lsof -nP -w -d cwd,txt -F pcfn 2>/dev/null || true
            for lock in "$target"/*/.cargo-lock "$target"/*/*/.cargo-lock; do
                if [ -e "$lock" ]; then lsof -nP -w -F pcfn -- "$lock" 2>/dev/null || true; fi
            done
        } | awk '
            /^p/ { pid = substr($0, 2) }
            /^c/ { cmd = substr($0, 2) }
            /^f/ { kind = substr($0, 2) }
            /^n/ { print pid "\t" cmd "\t" kind "\t" substr($0, 2) }'
    else
        {
            find /proc/[0-9]*/cwd /proc/[0-9]*/exe -maxdepth 0 -printf '%h\t%f\t%l\n' 2>/dev/null || true
            find /proc/[0-9]*/fd -mindepth 1 -maxdepth 1 -lname "$target/*" -printf '%h\tfd\t%l\n' 2>/dev/null || true
        } | awk -F '\t' '{
            split($1, part, "/"); pid = part[3]; cmd = ""
            getline cmd < ("/proc/" pid "/comm"); close("/proc/" pid "/comm")
            print pid "\t" cmd "\t" ($2 == "exe" ? "txt" : $2) "\t" $3 }'
    fi
}

# Prints why target directory $1 is in use and succeeds, or fails when nothing
# uses it. Fails closed: an empty process list or a failed check counts as in
# use. A pipe, not a here-string or temp file, so it still works on a full disk.
in_use() {
    local target=$1 out status=0
    out=$(held_paths "$target" | awk -F '\t' -v t="$target/" -v c="$(dirname "$target")/" '
        { seen++ }
        !found && (substr($4 "/", 1, length(t)) == t ||
            ($3 == "cwd" && $2 ~ /^(cargo|rustc|cargo-nextest|nextest)$/ &&
                substr($4 "/", 1, length(c)) == c)) { print $2 " pid " $1; found = 1 }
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
        find "$(cd "$root" && pwd -P)" -xdev \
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
    [ -n "$t" ] || continue
    idle=$other_idle_minutes idle_text="24 hours"
    if [ "$t" = "$own_target" ]; then idle=$own_idle_minutes idle_text="$own_idle_minutes minutes"; fi
    size=$(size_of "$t")
    if user=$(in_use "$t"); then
        printf 'keep          %6s  %s  (in use: %s)\n' "$size" "$t" "$user"
    elif written_within "$t" "$idle"; then
        printf 'keep          %6s  %s  (written in the last %s)\n' "$size" "$t" "$idle_text"
    elif $delete && ! rm -rf "$t" 2>/dev/null; then
        printf 'failed        %6s  %s  (rm -rf failed; delete what is left by hand)\n' "$size" "$t"
    else
        printf '%-13s %6s  %s\n' "$action" "$size" "$t"
    fi
done < <(targets)

if ! command -v docker >/dev/null; then
    :
elif ! docker info >/dev/null 2>&1; then
    echo "skip          docker volumes  (Docker is not running)"
else
    trimmed=false
    for volume in reef-target reef-tmp; do
        docker volume inspect "$volume" >/dev/null 2>&1 || continue
        holder=$(docker ps -aq --filter "volume=$volume" 2>/dev/null | head -1 || true)
        if [ -n "$holder" ]; then
            echo "keep          docker volume $volume  (container $holder holds it)"
        elif ! $delete; then
            echo "would delete  docker volume $volume"
        elif docker volume rm "$volume" >/dev/null 2>&1; then
            echo "deleted       docker volume $volume"
            trimmed=true
        else
            echo "keep          docker volume $volume  (docker volume rm failed)"
        fi
    done
    if $trimmed && [ "$(uname -s)" = Darwin ] &&
        ! docker run --rm --privileged --pid=host alpine:3.22 nsenter -t 1 -m -- fstrim -a >/dev/null 2>&1; then
        echo "failed        fstrim of Docker Desktop's disk; the space returns to the host later"
    fi
fi

if $delete; then free_space; fi
