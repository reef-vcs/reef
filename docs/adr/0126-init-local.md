# 0126. `reef init --local` sets Reef up for one user

- Status: accepted
- Date: 2026-12-19
- Ticket: #192
- Amends: [0052](0052-harness-packages.md) (which files `reef init` writes)

## Context

`reef init` writes Reef's instructions and MCP entry into the files a repository's agents read: a section in `AGENTS.md` and `CLAUDE.md`, Reef's entry in `.mcp.json`, `.codex/config.toml` and `opencode.json`, and Reef's own skill and rule files. In a team's repository those files are tracked and maintained by the team. Running `reef init` there to try Reef edited them, and committing the edits would have set Reef up for everyone, with an MCP entry that fails for anyone without Reef installed. Nothing in the output said so.

Each harness reads files of its own, and only some have a variant one user keeps out of git: Claude Code reads `CLAUDE.local.md` beside `CLAUDE.md`. Codex and opencode read a user-level configuration (`$CODEX_HOME/config.toml`, `~/.config/opencode/opencode.json`), and in the project only the file a team shares (`.codex/config.toml`, `opencode.json`), with no variant for one user. Claude Code keeps a user's own project MCP servers in `~/.claude.json`, a state file that Reef does not edit. `AGENTS.md` has no variant: Codex's `AGENTS.override.md` replaces `AGENTS.md` rather than adding to it. Git ignores any path listed in `.git/info/exclude`, which is never committed, and Reef's snapshots read the same file (`reef_lib::jj::ignore`), so a listed file reaches no change.

## Decision

1. **`reef init --local` writes only files git does not show.** Each file `reef init` can write has a local form in its table (`Harness::local`): the same file for Reef's own skill and rule files and for user-level files, a local variant (`CLAUDE.md` becomes `CLAUDE.local.md`), the user-level file (`.codex/config.toml` and `opencode.json`), or none, with the reason shown as a skipped file (`AGENTS.md`, and `.mcp.json`, whose reason names `claude mcp add --scope local reef -- reef mcp`). Every untracked file it writes or keeps in the repository gets a line in `.git/info/exclude`. A file git tracks is skipped (`tracked by git`), so `--local` never edits one, and so is a file inside a submodule or another nested repository, whose changes this repository's `info/exclude` cannot hide. Git runs with `-C <root>` and without `GIT_DIR` and the other variables that name another repository. With `--agents auto`, an agent also counts when its directory is in the home directory (`~/.claude`, `~/.codex`), as for `--user`, because a team's repository may show no agent but the one this user runs. `--local` adds no user-level skill unless `--user` is also given. `--local` needs a git working tree whose top is the repository's root, and is a usage error otherwise.
2. **Plain `reef init` writes what it wrote before, and says when it edits a tracked file.** It asks git which of its files are tracked (`tracked` in its JSON), and when it writes one, its output carries a `hint` and a `next` of the same command with `--local`. The hint names the tracked files it edited and the shared files it created, which the user undoes and deletes before running `--local`. When git cannot list tracked files, plain `init` goes on without the hint.
3. **One plan serves both.** The plan is a list of (file, tracked, action), built from one `git ls-files` run over every file it may write. `Scope::Local` carries the git repository, so local mode cannot run without one.

The set `--local` writes depends only on the harnesses selected, never on which files happen to exist or be tracked, so it does not create `AGENTS.md` or `.mcp.json` in a repository that has none.

## Consequences

- A user tries Reef on a team's repository and `git status` stays empty.
- Codex's and opencode's MCP entries from `--local` are in the user's configuration, so they apply in every repository on this machine, as `--user`'s do.
- Claude Code gets Reef's guide from `CLAUDE.local.md` and the skill, and its MCP server only after the user runs the command in the skip reason or installs the plugin.
- `reef init` now runs `git` twice when the repository is a git working tree. When git is missing, plain `init` marks nothing tracked and prints no hint.
- A harness that gains an untracked project file is a change to `Harness::local`.

## Alternatives considered

- **Make `--local` the default when tracked files have other authors.** Reading authorship is slow in a large repository, and a default that changes with history surprises the person who set it up for the team. The hint makes the choice visible instead.
- **Write `AGENTS.md`, `.mcp.json`, `.codex/config.toml` or `opencode.json` when the team has none, and exclude it.** The team could commit its own later, and git would then overwrite the ignored copy without a word. A set that depends on the tree is also harder to predict.
- **Edit `~/.claude.json` for Claude Code's MCP server.** It is Claude Code's state file, rewritten while Claude Code runs. Its own command and the plugin are the supported ways in.
- **Use Codex's `AGENTS.override.md`.** It hides the team's `AGENTS.md` from Codex.
- **Read tracked files through the daemon.** That adds an RPC and an API revision for what one `git` run answers, and `--no-register` and `--check` must work without a daemon.
