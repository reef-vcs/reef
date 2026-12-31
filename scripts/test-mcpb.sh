#!/usr/bin/env bash
# Checks an MCPB bundle as a client would run it (R2.25): its manifest
# validates and names this release and the target's platform, both binaries
# run, and the server the manifest starts lists the manifest's tools over
# stdio and answers a call through its own `reef-daemon`, autostarted from
# the bundle. Needs node (the pinned mcpb CLI), jq and python3. Each step that
# can wait has a limit; a step that reaches it is named and killed.
#
#   scripts/test-mcpb.sh <bundle.mcpb> <version> <target>

set -euo pipefail

if [[ $# -ne 3 ]]; then
    echo "usage: $0 <bundle.mcpb> <version> <target>" >&2
    exit 2
fi
bundle=$1 version=$2 target=$3
mcpb="@anthropic-ai/mcpb@${MCPB_VERSION:-2.1.2}"
# Short: the daemon's socket lives under the state directory, and a Unix
# socket's path is at most about 100 bytes.
# Resolved, as `reef` resolves its own path to find `reef-daemon` (macOS's
# /tmp is a link).
# Two steps: `cd ""` succeeds, so a failed `mktemp` inside `cd` would leave the current
# directory as `tmp`, for the cleanup to remove.
tmp=$(mktemp -d /tmp/reef-mcpb.XXXXXX)
tmp=$(cd "$tmp" && pwd -P)
state="$tmp/state"

# `limit <seconds> <what> <command...>`: macOS has no `timeout`. The command gets a process
# group of its own, which is killed whole if it has not ended in time.
limit() {
    python3 -I -c '
import os, signal, subprocess, sys

seconds, what = int(sys.argv[1]), sys.argv[2]
signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
child = subprocess.Popen(sys.argv[3:], start_new_session=True)
try:
    status = child.wait(seconds)
    sys.exit(status if status >= 0 else 128 - status)
except subprocess.TimeoutExpired:
    sys.exit(f"error: {what} did not end within {seconds} s")
finally:
    if child.returncode is None:
        os.killpg(child.pid, signal.SIGKILL)
' "$@"
}

cleanup() {
    REEF_STATE_DIR="$state" limit 30 "daemon stop" "$tmp/x/reef" --no-autostart daemon stop >/dev/null 2>&1 || true
    # A daemon that did not stop does not outlive the test.
    pkill -KILL -f "$tmp/x/reef" 2>/dev/null || true
    rm -rf "$tmp"
}
trap cleanup EXIT

fail() { echo "error: $*" >&2; exit 1; }

daemon_log() {
    echo "--- the daemon's log, its last 100 lines:" >&2
    tail -n 100 "$state"/logs/daemon.log.* >&2 2>/dev/null || echo "(none: no daemon wrote one)" >&2
}

mkdir -p "$tmp/x"
unzip -q "$bundle" -d "$tmp/x"
manifest="$tmp/x/manifest.json"
limit 120 "npx $mcpb validate" npx --yes "$mcpb" validate "$manifest" >/dev/null
case "$target" in
    *-apple-darwin) platform=darwin ;;
    *) platform=linux ;;
esac
[[ "$(jq -r .version "$manifest")" == "$version" ]] || fail "manifest version is not $version"
[[ "$(jq -c .compatibility.platforms "$manifest")" == "[\"$platform\"]" ]] || fail "manifest platform is not $platform"
for bin in reef reef-daemon; do
    [[ -x "$tmp/x/$bin" ]] || fail "$bin is missing or not executable"
    limit 60 "$bin --version" "$tmp/x/$bin" --version | grep -qE "^$bin ${version//./\\.}( |$)" ||
        fail "$bin does not print $version"
done

# The server as the manifest starts it, with `${__dirname}` the bundle.
command=$(jq -r '.server.mcp_config.command' "$manifest")
# shellcheck disable=SC2016 # the manifest's literal placeholder
command=${command//'${__dirname}'/$tmp/x}
# Not mapfile: macOS's bash is 3.2.
args=()
while IFS= read -r arg; do args+=("$arg"); done < <(jq -r '.server.mcp_config.args[]' "$manifest")
jq -r '.tools[].name' "$manifest" >"$tmp/expected"
env -u REEF_SOCKET -u REEF_CONFIG -u REEF_WORKSPACE REEF_STATE_DIR="$state" HOME="$tmp" \
    python3 -I - "$command" "${args[@]}" >"$tmp/result" <<'PY' || { daemon_log; exit 1; }
import contextlib, json, os, signal, subprocess, sys

LIMIT = 60  # seconds, for each wait on the server
server = subprocess.Popen(
    sys.argv[1:], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, start_new_session=True)

def fail_after_limit(failure):
    def expired(*_):
        raise SystemExit(f"error: the server {failure} within {LIMIT} s")
    signal.signal(signal.SIGALRM, expired)
    signal.alarm(LIMIT)

def send(message):
    server.stdin.write(json.dumps(message) + "\n")
    server.stdin.flush()

def request(id, method, params=None):
    fail_after_limit(f"did not answer {method}")
    send({"jsonrpc": "2.0", "id": id, "method": method, "params": params or {}})
    for line in server.stdout:
        message = json.loads(line)
        if message.get("id") == id:
            return message
    raise SystemExit(f"error: the server closed before answering {method}")

try:
    request(1, "initialize", {
        "protocolVersion": "2025-06-18", "capabilities": {},
        "clientInfo": {"name": "test-mcpb", "version": "0"}})
    send({"jsonrpc": "2.0", "method": "notifications/initialized"})
    tools = [tool["name"] for tool in request(2, "tools/list")["result"]["tools"]]
    call = request(3, "tools/call", {"name": "list_repositories", "arguments": {}})["result"]
    fail_after_limit("did not exit after its stdin closed")
    server.stdin.close()
    server.wait()
    signal.alarm(0)
    print(json.dumps({"tools": tools, "is_error": call.get("isError", False)}))
finally:
    # Its process group, so nothing it started outlives it either.
    if server.returncode is None:
        with contextlib.suppress(OSError):
            os.killpg(server.pid, signal.SIGKILL)
PY
diff <(jq -r '.tools[]' "$tmp/result") "$tmp/expected" || fail "the server's tools differ from the manifest's"
[[ "$(jq -r .is_error "$tmp/result")" == false ]] || fail "list_repositories failed: $(cat "$tmp/result")"

# The call autostarted the bundle's own daemon.
status=$(REEF_STATE_DIR="$state" limit 60 "daemon status" "$tmp/x/reef" --no-autostart daemon status -o json) ||
    { daemon_log; exit 1; }
pid=$(jq -r .pid <<<"$status")
if [[ -e "/proc/$pid/exe" ]]; then
    exe=$(readlink "/proc/$pid/exe")
else
    exe=$(ps -o comm= -p "$pid")
fi
[[ "$exe" == "$tmp/x/reef-daemon" ]] || fail "the daemon is $exe, not the bundle's"
echo "ok: $(basename "$bundle"): $(wc -l <"$tmp/expected" | tr -d ' ') tools, daemon $exe"
