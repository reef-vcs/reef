#!/usr/bin/env bash
# Runs the Linux desktop app (R3.41) against a scratch daemon on a virtual
# display, with a real notification server, through S1 to S5:
#
#   scripts/shell-smoke-linux.sh <reef-app> <bin-dir>
#
# It needs xvfb, dbus (dbus-run-session, dbus-monitor), dunst and xdg-utils.

set -euo pipefail

if [[ "${REEF_SMOKE_SESSION:-0}" != "1" ]]; then
    export REEF_SMOKE_SESSION=1
    exec dbus-run-session -- xvfb-run -a "$0" "$@"
fi

if [[ $# -ne 2 ]]; then
    echo "usage: $0 <reef-app> <bin-dir>" >&2
    exit 2
fi

if [[ "${REEF_SMOKE_IN_CONTAINER:-0}" == "1" ]]; then
    # WebKitGTK's own sandbox cannot create namespaces inside a container.
    export WEBKIT_DISABLE_SANDBOX_THIS_IS_DANGEROUS=1
fi

# Nothing from the caller's Reef or XDG environment reaches the scratch
# daemon or the app.
while IFS= read -r var; do
    case "$var" in
        REEF_*|XDG_*) unset "$var" ;;
    esac
done < <(compgen -e)
unset GIT_DIR GIT_WORK_TREE

app_dir=$(cd "$(dirname "$1")" && pwd)
app="$app_dir/$(basename "$1")"
bin=$(cd "$2" && pwd)
reef="$bin/reef"
for binary in "$app" "$reef" "$bin/reef-daemon"; do
    if [[ ! -x "$binary" ]]; then
        echo "shell-smoke: no executable $binary" >&2
        exit 2
    fi
done

root=$(mktemp -d "${TMPDIR:-/tmp}/reef-shell-smoke.XXXXXX")
mkdir -m 700 "$root/run"
mkdir -p "$root/home" "$root/config" "$root/cache" "$root/data" "$root/state"
export HOME="$root/home"
export XDG_CONFIG_HOME="$root/config"
export XDG_CACHE_HOME="$root/cache"
export XDG_DATA_HOME="$root/data"
export XDG_RUNTIME_DIR="$root/run"
export REEF_STATE_DIR="$root/state"
export REEF_SOCKET="$root/state/daemon.sock"
export GIT_CONFIG_GLOBAL=/dev/null
export GIT_CONFIG_NOSYSTEM=1
export GIT_AUTHOR_NAME="Reef smoke"
export GIT_AUTHOR_EMAIL="smoke@example.com"
export GIT_COMMITTER_NAME="Reef smoke"
export GIT_COMMITTER_EMAIL="smoke@example.com"
export PATH="$bin:$PATH"

app_pid=""
monitor_pid=""
dunst_pid=""

cleanup() {
    local status=$?
    trap - EXIT
    set +e
    if [[ -n "$monitor_pid" ]]; then
        kill "$monitor_pid" 2>/dev/null
        wait "$monitor_pid" 2>/dev/null
    fi
    if [[ -n "$dunst_pid" ]]; then
        kill "$dunst_pid" 2>/dev/null
        wait "$dunst_pid" 2>/dev/null
    fi
    if [[ "$status" -ne 0 ]]; then
        echo "--- app.log ---" >&2
        cat "$root/app.log" >&2 2>/dev/null
        echo "--- bus.log ---" >&2
        cat "$root/bus.log" >&2 2>/dev/null
    fi
    if [[ -n "$app_pid" ]] && kill -0 "$app_pid" 2>/dev/null; then
        kill "$app_pid" 2>/dev/null
        wait "$app_pid" 2>/dev/null
    fi
    "$reef" daemon stop >/dev/null 2>&1
    rm -rf "$root"
    exit "$status"
}
trap cleanup EXIT

wait_until() { # seconds, description, command...
    local seconds=$1 what=$2
    shift 2
    local deadline=$((SECONDS + seconds))
    until "$@"; do
        if ((SECONDS >= deadline)); then
            echo "shell-smoke: timed out after ${seconds}s waiting for $what" >&2
            exit 1
        fi
        sleep 0.2
    done
}

service_owned() {
    dbus-send --session --print-reply --dest=org.freedesktop.DBus /org/freedesktop/DBus \
        org.freedesktop.DBus.GetNameOwner string:org.freedesktop.Notifications >/dev/null 2>&1
}

dunst >"$root/dunst.log" 2>&1 &
dunst_pid=$!
dbus-monitor --session "interface='org.freedesktop.Notifications'" >"$root/bus.log" 2>&1 &
monitor_pid=$!
wait_until 10 "the notification service" service_owned
sleep 1

# A scratch daemon's disk may be under the workspace floor on a CI runner.
printf '[watcher]\nbackend = "notify"\n\n[disk]\nfloor = "0"\n' >"$REEF_STATE_DIR/config.toml"

"$reef" daemon start
wait_until 30 "the daemon" "$reef" daemon status

repo="$root/repo"
mkdir -p "$repo"
git -C "$repo" init -q -b main
printf 'The smoke test repository.\n' >"$repo/README.md"
git -C "$repo" add README.md
git -C "$repo" commit -q -m "initial"
ws_json=$(cd "$repo" && "$reef" ws create -o json --purpose "shell smoke")
ws_path=$(printf '%s' "$ws_json" |
    node -p 'JSON.parse(require("fs").readFileSync(0, "utf8")).path')

REEF_LOG=reef_app=info,reef_shell=info "$app" >"$root/app.log" 2>&1 &
app_pid=$!

page_loaded() {
    grep -Eq 'the window loaded a page.*\.reef\.localhost' "$root/app.log" 2>/dev/null
}
wait_until 60 "the window to load the daemon's page" page_loaded

cd "$ws_path"
ask_json=$("$reef" ask @ -m smoke --tried smoke --client-session smoke -o json)
ask_id=$(printf '%s' "$ask_json" |
    node -p 'JSON.parse(require("fs").readFileSync(0, "utf8")).comment.id')

banner_posted() {
    node -e '
        const fs = require("fs");
        const calls = fs.readFileSync(process.argv[1], "utf8")
            .split(/^(?=method call )/m)
            .filter((call) => /member=Notify\b/.test(call));
        const ok = calls.some((call) =>
            call.includes("asks for help") &&
            /string "desktop-entry"[\s\S]{0,80}?string "Reef"/.test(call));
        process.exit(ok ? 0 : 1);
    ' "$root/bus.log" 2>/dev/null
}
wait_until 60 "a banner for the help request" banner_posted

root_pages() {
    node -e '
        const fs = require("fs");
        const strip = (line) => line.replace(/\x1b\[[0-9;]*m/g, "");
        const count = fs.readFileSync(process.argv[1], "utf8")
            .split("\n")
            .map(strip)
            .filter((line) =>
                line.includes("the window loaded a page") &&
                /\.reef\.localhost[^ ]*\/$/.test(line))
            .length;
        process.stdout.write(String(count));
    ' "$root/app.log" 2>/dev/null || true
}
before=$(root_pages)

"$app" reef://local/ >"$root/second.log" 2>&1 &
second_pid=$!
deadline=$((SECONDS + 10))
while kill -0 "$second_pid" 2>/dev/null; do
    if ((SECONDS >= deadline)); then
        echo "shell-smoke: the second instance did not exit within 10s" >&2
        kill "$second_pid" 2>/dev/null
        exit 1
    fi
    sleep 0.1
done
wait "$second_pid"

root_page_loaded() {
    [[ "$(root_pages)" -gt "$before" ]]
}
wait_until 10 "the window to open the linked page" root_page_loaded

"$reef" comment answer "$ask_id" -m ok

closed() {
    grep -q 'member=CloseNotification' "$root/bus.log" 2>/dev/null
}
wait_until 45 "CloseNotification after the answer" closed

"$app" --quit >"$root/quit.log" 2>&1
deadline=$((SECONDS + 10))
while kill -0 "$app_pid" 2>/dev/null; do
    if ((SECONDS >= deadline)); then
        echo "shell-smoke: the app did not exit within 10s" >&2
        exit 1
    fi
    sleep 0.1
done
wait "$app_pid" || true
"$reef" daemon status >/dev/null

# A first-instance --quit exits at once, before it can write the autostart
# item or start the daemon.
autostart="$HOME/.config/autostart/Reef.desktop"
rm -f "$autostart"
"$app" --quit >"$root/first-quit.log" 2>&1 &
first_quit_pid=$!
deadline=$((SECONDS + 10))
while kill -0 "$first_quit_pid" 2>/dev/null; do
    if ((SECONDS >= deadline)); then
        echo "shell-smoke: a first-instance --quit did not exit within 10s" >&2
        kill "$first_quit_pid" 2>/dev/null
        exit 1
    fi
    sleep 0.1
done
if ! wait "$first_quit_pid"; then
    echo "shell-smoke: a first-instance --quit exited nonzero" >&2
    cat "$root/first-quit.log" >&2
    exit 1
fi
if [[ -e "$autostart" ]]; then
    echo "shell-smoke: a first-instance --quit recreated $autostart" >&2
    cat "$root/first-quit.log" >&2
    exit 1
fi
echo "shell-smoke: S1 to S5 and a first-instance quit passed"
