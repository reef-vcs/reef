# Instruction webhooks

A runner you control can be told that a confirmed instruction waits for its
session, so it can claim the instruction and resume or restart the session.
Reef never starts an agent itself.

Delivery is not in this release. Reef reads and checks `[[webhooks]]` entries
in `config.toml`, and `reef config show` prints them; nothing is sent until the
next release.

## Configuration

Webhook endpoints live in `config.toml` only. No RPC, CLI command or remote
token adds, changes or lists a URL with its path. The daemon reads them at
start, so a change needs a restart (`reef daemon stop`, then `reef daemon
start`).

```toml
[[webhooks]]
name = "runner"                                  # required; [a-z0-9][a-z0-9-]{0,31}, unique
url = "http://127.0.0.1:8787/reef"               # required; https, or http to a loopback host
secret_file = "/Users/alice/.config/reef/runner.secret"   # required; absolute; 0600; whsec_ lines
repos = []                                       # repository ids (16 hex) or registered roots; empty: every repository
harnesses = []                                   # the target's declared harness, e.g. "claude-code"; empty: any, and none
quote = false                                    # ask this runner for a quote before confirmation (next release)
delay = "0s"                                     # wait before the first attempt: 0s to 1h
allow_private = false                            # admit private and carrier-grade NAT addresses (never link-local or metadata)
```

| Key | Meaning |
| --- | --- |
| `name` | The endpoint's name, 1 to 32 characters of `a-z`, `0-9` and `-`, starting with a letter or digit; unique among entries |
| `url` | Where the daemon posts. `https` to any host, or `http` only to `localhost` or a loopback IP literal. Any port from 1 to 65535. No user, password or fragment. `localhost` is used directly, never resolved |
| `secret_file` | An absolute path to the signing secret file, readable only by its owner (`0600` or `0400`). It holds one to four non-blank lines, each `whsec_` followed by standard base64 of 24 to 64 bytes; the first line is the current secret and further lines are kept for rotation. The daemon does not read it at config load |
| `repos` | Repository ids (16 hex characters) or registered roots this entry matches; empty matches every repository |
| `harnesses` | The target's declared harness names, each at most 64 bytes; empty matches any harness, and instructions whose target declared none |
| `quote` | Whether to ask this runner for a quote before confirmation (next release) |
| `delay` | How long to wait before the first attempt, from `0s` to `1h` |
| `allow_private` | Admit private and carrier-grade NAT addresses. Link-local and the cloud metadata addresses are never admitted |

There are at most eight entries. An invalid entry stops the daemon's start with
the key named, as `webhooks[0].url`. `reef config show` prints every entry with
every key and its defaults filled in; the URL is printed whole, and the secret
is never in the config file.
