# Leaving Reef for plain git

A repository in Reef's own format can be written out as an ordinary git repository, which needs nothing of Reef to use. Commits that came from git keep their ids, and a commit Reef wrote has the same id on every machine ([ADR 0131](adr/0131-one-git-id-for-each-commit.md)).

```sh
reef repo export ../repo.git
cd ../repo.git
git push <url> 'refs/heads/*' 'refs/tags/*'
```

A git-backed repository needs no export: it is git already, and `reef repo export` says how to push it. Push its branches by name. Do not use `git push --mirror` or `git clone --mirror` on it: they take `refs/jj/keep/*` along, the commits jj keeps, drafts among them.

## `reef repo export <dir>`

| Option | What it does |
| --- | --- |
| `<dir>` | Where to make the bare repository. Nothing is there, and the directory above it is. A relative path is from your directory. |
| `--repo <REPO>` | A repository id, id prefix, or path inside it. The one you are in by default. |
| `--bookmark <NAME>` | Export this bookmark too. Repeatable. |
| `--from-git <DIR>` | The git repository this one was migrated from, for its annotated tags. Found by itself on the machine that migrated. |

It is an administrator's call, so it does not run against a remote daemon (`--remote`). Piped, it prints JSON; `-o text` is for reading. Each export writes the whole history, so it needs room for it on the volume of `<dir>`. Interrupting the command, or stopping the daemon, ends the export and leaves `<dir>` absent. No garbage collection or backup runs beside it, and one export runs at a time. Everything else in the repository goes on.

## Which branches go

- The default bookmark (`trunk()`), which becomes `HEAD`.
- Every landing destination.
- Every bookmark whose commit is on a git remote.
- Each `--bookmark` you name.

No other branch leaves, so no draft leaves unasked. Each one left is listed by name. Tags go when their commit is in the history of an exported branch.

Work you add with `--bookmark` may not have landed. The export holds every commit that is neither landed nor on a git remote to what a landing asks of names, paths, authors, times and messages ([landing.md](landing.md)), and refuses with the commit and the path if git cannot hold one.

## What comes along

- Every commit of the exported branches, with its files, modes, symlinks and submodule entries, and its author, committer and message. A commit that came from git goes out as the bytes it had. A commit Reef wrote carries its change id in the `change-id` header jj reads.
- Tags. An annotated tag keeps its message and signature when the machine that migrated does the export, or when you give `--from-git`. Otherwise it becomes a plain tag, and the answer names it.
- Signatures of commits that came from git.

## What does not

- Evidence, sign-offs, comments, proposals and reviews, beyond what [landed history's trailers](landing.md) already say.
- Drafts, and every branch that is not listed above.
- The operation log, so there is nothing to `reef undo` in the export.
- Commit times finer than a second, the predecessors of rewritten commits, and Reef's own signatures.
- The content of Git LFS files. The pointers are exported, and the answer counts them. Send the files with `git lfs push` from wherever you have them.
- Anything git holds that Reef never took in, such as notes and stashes. The answer names them when the git repository this was migrated from is at hand.

## After it

The answer lists what was written, what was left out and why, and the command that pushes the result. To bring an older export or a host up to date, export to a new directory and `git push` from it: git's own rules keep what others pushed.

A directory named `reef-export-unfinished-…` beside `<dir>` is what a killed export left, or one that another export is still writing. The answer names it and does not touch it. Delete it when no export is running.

## If it refuses

| What it says | What to do |
| --- | --- |
| Something is there already | Name a new directory. |
| A commit cannot be written to git | Leave that branch out, or rewrite the commit so that git can hold it. |
| An object is not found | This repository does not hold it. Restore a backup (`reef restore`), or export on a machine that holds it. |
| An old tree its files do not give | Give the git repository this was migrated from with `--from-git`. |
