# 0131. One git id for each commit

- Status: accepted
- Date: 2027-01-01
- Ticket: R4.16
- Amends: [0128](0128-reef-object-backend.md) (decision 17 and its open question on export; decision 8's index gains a table), [0130](0130-change-ids-on-git-import.md) (what export does with a change id)

## Context

A repository on the Reef backend has no git objects, so what it sends to git is made from Reef's objects when it is sent. A git commit's id is the hash of its bytes, and its bytes name its parents' ids. So the id a commit gets is a fact about its whole history, and it has to be the same on the machine that migrated, on a colleague's clone, and after an index is rebuilt or a backup restored.

Decision 17 of [0128](0128-reef-object-backend.md) sketched the export, and two of its sentences do not give that.

- It writes a commit as its `git_origin` bytes when the pair is in `git_map`. Those bytes name the parents by id, so they are only right when every parent goes out under the id they name. A pair says nothing about that.
- The pair check compares jj's recorded change id. For a commit jj wrote with its `change-id` header off, jj holds the id in a table beside its own repository and nowhere in git, so only the machine that migrated knows it. A clone would give the commit another id, or none.

It also writes a commit whose pair fails from its fields, which gives a commit in old history a new id, and with it every commit after it, without saying so.

The Reef backend, unlike git, accepts any text as a name. A newline in one, written into a git commit, starts a header line of its own, such as a second `parent`. A git host with `receive.fsckObjects` on also refuses `<` or `>` in a name, a time before 1970, a zone over 99:59, a NUL in the message, a `.git` path, a symlinked `.gitmodules` and a null submodule id. A commit like that, once landed, could never leave.

## Decision

### The rule

`reef_lib::jj::git_export` holds it, as functions of one commit, its parents' git ids and its tree's.

**A commit with an origin goes out as exactly the origin, or not at all.** It does when the origin says what the commit says: the same tree, parents, author, committer, message and signature, with the tree and parents computed from Reef's content. An origin with a `jj:trees` header is refused for a commit with one tree, since a conflict's `tree` header is only what git shows. A mismatch is refused and names the field. The change id is **not** compared.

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

A parent's id is the hash of its own origin, or for a parent Reef wrote its id by the same rule. The exporter works back to the nearest one known without recursion.

The git hash, SHA-1 or SHA-256, is that of the origins in the history, SHA-1 when there are none.

Both halves depend on the commit alone: no clock, no configuration, no record jj keeps, no commit pair. **The bytes are for ever.** A change to them gives every commit Reef wrote a new id on every git host, so vectors written by jj's backend and by git pin them, and a change to a vector is a breaking change.

### The landing gate

A landing on any Reef-backend destination refuses a commit that git cannot hold, whether or not there is a git remote, as `NOT_EXPORTABLE` with the commit, the path or field, and what to do. It is asked when the landing is judged and again when it is written, about each commit as it would land. Every commit is checked for its names, emails, times and message, a commit with an origin too: a peer writes both the fields and the origin, so matching ones can still be what no git host takes. The tree of a commit Reef wrote is then checked for names and submodules, without hashing any file. A commit with an origin is computed in full.

Names are checked as `git fsck` checks them, through `gix-validate`, which the dependency tree already had: `.git` as HFS+ and NTFS read it, each part after a `\` as NTFS reads it, and `.gitmodules` on a symlink.

The gate reads no id that was remembered. It walks the whole tree, and keeps in memory, for the life of the process, which trees it found exportable.

### The id cache

The object index gains `git_exports (kind, reef_id, git_id)`, added to an existing index on open under the same schema version. It holds what this machine computed. Deleting it changes no id, only the time the next export takes; a rebuilt index starts empty; garbage collection drops a row with its object. It grants nothing: no gate or approval reads it, and nothing here writes a commit pair to `git_map`.

The exporter also reads `git_map` for files and symlinks. Every such row is a hash this machine took of that object's own content, so hashing it again gives the same answer. It does not read `git_map`'s tree rows: the migrator records them without asking whether git would accept the names in the tree, so a machine with the rows would answer where one without them refuses.

### Recognizing our own commits

`recognize` takes the git bytes of a commit with the tree and parents a fetch resolved, and returns the commits of ours that have them, so that a fetch does not make a twin of a commit this repository sent. Candidates come from the origin claims and pairs for the bytes' id and from the commits with the change id in the bytes. None is believed: each one's id is computed. Commits that differ only in what git does not hold are all returned, and the caller chooses.

## Consequences

- A team whose history holds a commit the rule refuses is told which, and why. An unpaired commit is refused, never written from its fields. How an export leaves with new ids, or takes an old tree from the git repository the migration left, is for the export itself.
- After a round trip through git, a commit whose origin has no `change-id` header shows the id [0130](0130-change-ids-on-git-import.md) derives, not the one jj had recorded.
- The gate and the export differ on purpose. Export gives history that came from git back as it was, whatever its fields hold; the gate holds what it is about to land to the field rules above.
- The gate is not a host's own checks. What a host refuses in an origin's bytes and Reef's fields do not carry (a second `author` line, say) passes, and so does what it finds inside `.gitmodules` or `.gitattributes`.
- The gate asks about what lands. History already on a destination is held to it only where the landing commit's tree still has it.
- Landing a commit with an origin computes git's ids of its parents back to the nearest origin, reading no remembered one, which takes time in a long history of Reef's own commits, and on a lazy clone can fetch files.
- A new root branch in a SHA-256 history has no origin behind it, so a submodule in it is held to SHA-1 and refused.
- Nothing here sends anything to git. Publishing, the landing push and `reef repo export` come next in R4.16.

## Alternatives considered

- **Keep git's objects, written as each commit lands.** A second store to keep in step, which [0128](0128-reef-object-backend.md) rejected.
- **Write a commit the rule refuses from its fields.** It gets a new id, and so does everything after it, and the team would learn that from their git host.
- **Compare the change id too.** Only the migrating machine can, so machines would disagree.
- **Record each commit's git id in a header git carries.** The ids would differ from the ones jj gives the same commit.
