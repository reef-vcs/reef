# 0131. One git id for each commit

- Status: accepted
- Date: 2027-01-01
- Ticket: R4.16
- Amends: [0128](0128-reef-object-backend.md) (decision 17 and its open question on export; decision 8's store gains a file, its index a table), [0130](0130-change-ids-on-git-import.md) (what export does with a change id)

## Context

A repository on the Reef backend has no git objects, so what it sends to git is made from Reef's objects when it is sent. A git commit's id is the hash of its bytes, and its bytes name its parents' ids. So the id a commit gets is a fact about its whole history, and it has to be the same on the machine that migrated, on a colleague's clone, and after an index is rebuilt or a backup restored.

Decision 17 of [0128](0128-reef-object-backend.md) sketched the export, and two of its sentences do not give that.

- It writes a commit as its `git_origin` bytes when the pair is in `git_map`. Those bytes name the parents by id, so they are only right when every parent goes out under the id they name. A pair says nothing about that.
- The pair check compares jj's recorded change id. For a commit jj wrote with its `change-id` header off, jj holds the id in a table beside its own repository and nowhere in git, so only the machine that migrated knows it. A clone would give the commit another id, or none.

It also writes a commit whose pair fails from its fields, which gives a commit in old history a new id, and with it every commit after it, without saying so.

The Reef backend, unlike git, accepts any text as a name. A newline in one, written into a git commit, starts a header line of its own, such as a second `parent`. A git host with `receive.fsckObjects` on also refuses `<` or `>` in a name, a time before 1970, a zone over 99:59, a NUL in the message, a `.git` path, a `.gitmodules` that is not a file and a null submodule id. A commit like that, once landed, could never leave.

## Decision

### The repository's git hash

A Reef-backend repository has one git hash, SHA-1 or SHA-256, recorded in `.jj/repo/store/reef/git-hash` when its store is made: the source repository's at migration, SHA-1 for one made without git history. It is written once. It lies with the store, so a backup and a restore carry it. A store without it does not open, and nothing guesses it. The gate and the exporter take it from there and nowhere else, and an origin of the other hash is refused, whoever's commit it is.

No commit decides it. Taken from the origins in a history, a new branch with none would be held to another hash than the branch it joins, and one commit could set the hash of a repository that had none.

### The rule

`reef_lib::jj::git_export` holds it, as functions of one commit, the repository's hash, its parents' git ids and its tree's.

**A commit with an origin goes out as exactly the origin, or not at all.** It does when the origin says what the commit says: the same tree, parents, author, committer, message and signature, with the tree and parents computed from Reef's content. An origin with a `jj:trees` header is refused for a commit with one tree, since a conflict's `tree` header is only what git shows. A mismatch is refused and names the field. The change id is **not** compared. Its trees are computed as they are, whatever names they hold: the host has this history or refuses it for itself.

**A commit Reef wrote goes out as the bytes jj 0.47's git backend writes for it:**

| Reef | git |
| --- | --- |
| Tree and parents | `tree`, and one `parent` line each, the root commit left out |
| Author and committer | `name <email> seconds zone`: whole seconds rounded down; an empty name or email is `JJ_EMPTY_STRING`, as jj writes it |
| Change id | The `change-id` header, always |
| Description | The message, byte for byte |
| Milliseconds, predecessors, Reef signature | Left out: git has no place for them |
| A conflict | Refused: landed history has none (ADR 0063, 0064) |
| Files, modes, symlinks, submodules | As they are, old modes such as `100664` and `040000` among them |

A parent's id is the hash of its own origin, or for a parent Reef wrote its id by the same rule. The exporter works back to the nearest one known without recursion. It refuses a commit Reef wrote for what the gate below refuses in it.

Both halves depend on the commit and the repository's hash alone: no clock, no configuration, no record jj keeps, no commit pair. **The bytes are for ever.** A change to them gives every commit Reef wrote a new id on every git host, so vectors written by jj's backend and by git pin them, and a change to a vector is a breaking change.

### The landing gate

A landing on any Reef-backend destination refuses a commit that git cannot hold, whether or not there is a git remote, as `NOT_EXPORTABLE` with the commit, the path or field, and what to type. It is asked when the landing is judged and again when it is written, about each commit as it would land.

Every commit is checked for its names, emails, times and message, a commit with an origin too: a peer writes both the fields and the origin, so matching ones can still be what no git host takes. A commit with an origin is also computed in full and compared with it.

A tree entry is refused only in the commit that brings it in. One that a parent has, the same, at the same path, is history: it came from git, and neither removing it nor leaving it is this commit's doing. A merge may take it from any parent. Moved, copied or changed, it is new. A subtree that a parent has at its path is skipped whole, so this check costs what the change does.

Names are checked as `git fsck` checks them: `.git` as HFS+ and NTFS read it, and each part after a `\` as NTFS reads it; `.gitmodules` on anything but a file; `.gitattributes` on a directory or a submodule. `gix-validate`, which the dependency tree already had, answers for the first two.

The gate reads no id from `git_exports` and no commit pair, and writes neither. It does read `git_map`'s file and symlink pairs, as approvals trust that table: each is a hash this machine took of that object's own content. What it works out from objects' own bytes it keeps in memory while the store is open, which a restart ends and so does a garbage collection, at most 250,000 entries of each kind: the git ids of trees and commits, and the trees it found nothing to refuse anywhere under. An object never changes under its id, and the repository has one hash, so no entry goes stale. A remembered or stored id of a tree does not mean it was checked.

### The id cache

The object index gains `git_exports (kind, reef_id, git_id)`, added to an existing index on open under the same schema version. It holds what an export on this machine computed. Deleting it changes no id, only the time the next export takes; a rebuilt index starts empty; garbage collection drops a row with its object. It grants nothing: no gate or approval reads it, and nothing here writes a commit pair to `git_map`.

The exporter also reads `git_map` for files and symlinks, and not its tree rows.

### Recognizing our own commits

`recognize` takes the git bytes of a commit with the tree and parents a fetch resolved, and returns the commits of ours that have them, so that a fetch does not make a twin of a commit this repository sent. Candidates come from the pairs and origin claims for the bytes' id and from the commits with the change id in the bytes. None is believed: each candidate's own bytes are computed and compared. Commits that differ only in what git does not hold are all returned, the one this machine paired first. A peer can write the others, so a caller takes what the bookmark points to, then what the destination reaches.

## Consequences

- A team whose history holds a commit the rule refuses is told which, and why. An unpaired commit is refused, never written from its fields. How an export leaves with new ids, or takes an old tree from the git repository the migration left, is for the export itself.
- After a round trip through git, a commit whose origin has no `change-id` header shows the id [0130](0130-change-ids-on-git-import.md) derives, not the one jj had recorded.
- The gate and the export differ on purpose. Export gives history that came from git back as it was, whatever its fields and trees hold; the gate holds what a commit being landed says and brings in to the rules above. A host that refuses the old history refuses it from git too. A host that took that history before it turned its checks on is the case to know: it accepts the next commit while the directory that holds the old entry is unchanged, and refuses it once anything in that directory changes, which for an entry at the root is every later commit. git alone meets the same refusal, so the gate lets such a commit land.
- The export does not ask whether a commit with an origin has landed. A peer's forged commit that says its own tree truly carries a refused entry out through it, though no host has it. The gate refuses to land it, and nothing sends work that has not landed yet. The first pull request that does asks the gate's question of it first, whatever its origin says.
- The gate is not a host's own checks. An origin with no date, a zero-padded date, a zone of six digits or a NUL in a header matches its commit's fields and passes, and a strict host refuses it. So does what a host finds inside `.gitmodules` or `.gitattributes`.
- Landing a commit with an origin takes git's id of every file and tree of its snapshot, and of its parents back to the nearest origin. The first time after the store is opened that follows the number of files without a pair in `git_map`, which on a clone is all of them, and grows with a long run of Reef's own commits below. The daemon judges on the repository's one thread, so its other calls wait meanwhile (#818). On a lazy clone it can fetch files.
- A workspace leaves a submodule as it is and cannot check out a `.git` path, so no `reef` command takes either out of a change. The refusal names the `edit_files` tool for a submodule, and how to drop the change, which is all there is for a `.git` path or a submodule `edit_files` does not take.
- A clone has to learn the hash from its store, which does not carry it yet (R4.02, R4.03 PR 11).
- Nothing here sends anything to git. Publishing, the landing push and `reef repo export` come next in R4.16.

## Alternatives considered

- **Keep git's objects, written as each commit lands.** A second store to keep in step, which [0128](0128-reef-object-backend.md) rejected.
- **Write a commit the rule refuses from its fields.** It gets a new id, and so does everything after it, and the team would learn that from their git host.
- **Compare the change id too.** Only the migrating machine can, so machines would disagree.
- **Record each commit's git id in a header git carries.** The ids would differ from the ones jj gives the same commit.
- **Take the hash from the origins in the history.** Each landing would walk the history to learn it, and a branch with no origin behind it would be held to another hash than `main`.
- **Refuse an entry wherever a commit's tree holds it.** A repository whose history holds one could land nothing until someone removed it, and its export would refuse history the host already has.
