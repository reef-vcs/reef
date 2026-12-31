# 0020. Local backup format

- Status: accepted
- Date: 2026-10-22
- Ticket: R1.18
- Amended by: [0056](0056-evidence-artifact-store-and-retention.md) (the layout gains `repos/<id>/artifacts/`, copied before each repository's jj state), [0057](0057-operator-identities-and-session-keys.md) (the identity authority's key, `<state>/identity/authority.pem`, is never in a backup, and a restore retires the restored authority), [0128](0128-reef-object-backend.md) (what a backup copies for a Reef-backend repository)

## Context

The design's durability section sorts the daemon's state into classes. Two are authoritative:

- each repository's jj state: objects, operations, views, and operation heads;
- Reef's SQLite metadata: repositories, workspace records, leases, the reclaim log, and the snapshot index.

The rest are caches rebuilt from those two: workspace directories, base caches, working-copy state, and jj's index. Phase 1's exit criterion is that a backup taken while agents are writing restores to a daemon that serves the same changes and operation log, with no workspace lost and no lease reclaimed on the first tick.

What jj-lib 0.46.0 writes under `.jj/repo`:

- `op_store/operations/<id>` and `op_store/views/<id>`: one immutable file per object.
- `op_heads/heads/<id>`: an empty file per head. A new head is written after the operation it names, and only then are the old heads removed.
- `store/`: the backend. It holds `store/git` for an internal git repository, or `store/git_target` naming a colocated `.git`. It also holds `store/extra/`, the git backend's change-id table: immutable table files plus a `heads/` file naming the current one.
- `index/`: `type`, `op_links/`, `segments/`, `changed_paths/`. All of it except `type` is rebuildable, and jj rebuilds it into empty directories on load.
- `workspace_store/` and `submodule_store/`: small mutable files.

Every store directory has a `type` file that jj reads on load. Git's loose objects and packs are immutable. Only `git gc` rewrites or removes them, and R1.17 runs it under the maintenance lock.

Reef writes every jj operation from the repository's thread (ADR 0012), so pausing that thread stops operation writes. A `jj` CLI on the user's root is outside that lock. SQLite runs in WAL mode with the daemon as its only writer, and its online backup API copies a live database page by page, restarting a step whose pages change.

## Decision

1. **A backup is a directory the caller names**, absolute, outside the state directory, and new or empty. Its layout:

   ```text
   manifest.json                written first; rewritten last with "complete": true
   reef.sqlite3                 the whole database, through SQLite's online backup API
   repos/<id>/artifacts/        the stored artifacts, sha256/ only (added by 0056)
   repos/<id>/repo/             .jj/repo, without the index's contents
   repos/<id>/git/              a colocated repository's .git, without index, logs/, hooks/, *.lock
   repos/<id>/heads.json        the operation heads, written last
   ```

   The manifest records:
   - `version` (1, or 2 when `missing` is not empty), `created_at`, `daemon_instance_id`, `reef_version`, `jj_lib_version`, and `state_dir`;
   - per repository: id, root, `.jj/repo` path, whether it was colocated when copied, op heads, files, bytes, how long its thread was paused, and `left_out`: the git data it uses that the backup does not hold (an entry whose git directory is another entry's `.git`, a second workspace of a colocated repository, has that entry's id in `git_in` instead, which a reef that does not know the field ignores);
   - the database's pages and bytes;
   - `complete`;
   - `missing`: the repositories the backup could not copy, each with its id, root and why.

   *(amended for #746)* A repository that cannot be read does not end the backup. Its directory is removed, `missing` names it, the rest is written with `complete: true`, and the RPC ends with an error (reason `BACKUP_PARTIAL`, naming the count and the manifest) rather than its done step, so a client that knows nothing of `missing` still sees a failure.

   A repository is listed in `repos` only if its copy holds what a restore opens: at least one operation head; each head's operation and view, not empty (the root operation has no file); each `type` file jj reads to open a repository, naming a store Reef loads; and for a git store `store/git_target`, the git directory's `objects`; and no link a restore would refuse, one out of the copy where the data belongs (`.jj/repo`, the artifacts, and a git directory's `objects`, `refs`, `reftable`, `packed-refs`, `HEAD` and `shallow`). Its `.jj/repo` and git directory are held open from the start, and it is listed only if their paths still name them after the copy, since a walk takes a directory that went away for files removed meanwhile. One moved away and back during the copy is not noticed. No commit or tree is read, so none of this shows that every object is there.

   The git directory is the one `store/git_target` names when the backup reads it, not the one there was at registration: `jj git colocation enable` and `disable` move it. The manifest's `colocated` says what the copy holds, and restore follows it. Where `store/git_target` names `store/git`, that is what is copied, even where a `.git` links to it, so that a restore into an empty place makes what `git_target` names. A `git_target` that names a `gitdir:` file, as in a git worktree or submodule, makes the repository `missing`: the git data is elsewhere, and a restore would not write the file. A git directory elsewhere (`jj git init --git-repo`, or the `.git` of another jj workspace of the repository) and the object directories a repository borrows from (`objects/info/alternates`) are not copied. The repository is listed all the same, since calling it missing would end every backup of it with exit 8; its `left_out` names each path, and `reef backup` and `reef restore` print them. Of a git directory elsewhere only `objects` is looked for.

   Only a failure to read one repository counts against it: a full disk, an exhausted process, a destination that cannot be written, a failed database copy, a busy Reef cache, or a daemon that is stopping ends the backup, without `complete`. So does a copy that cannot be read back. So does a destination that was moved, unmounted or replaced: nothing is created at or above it again, and the backup is marked complete only if its path still names the directory the backup began in, with the database in it. For a Reef-backend repository an I/O or SQLite error while its cache is copied also ends the backup, since it does not say which side failed. Sockets, FIFOs and devices are not copied: they hold no repository data (git's fsmonitor keeps a socket in `.git`).

   **The version is 2 when `missing` is not empty, and 1 otherwise.** A reef from before `missing` would restore a partial backup as a full one, leaving repositories out without a word, and someone could then delete the older full backup. It refuses version 2 instead (`… is backup format 2; this reef reads format 1`). Restoring a partial backup therefore takes a reef that knows it. A full backup's manifest stays in format 1, which every version reads; whether an older reef restores it also depends on the database's schema version, which it refuses when newer than its own.

   `repos/<id>/repo/` opens in jj as it is: `index/` holds its `type` file and empty directories, and `op_heads/heads/` holds the heads in `heads.json`. *(addition: the brief said "without `index/`", but jj will not load a repository without `index/type`.)*

2. **Order.** The backup holds the maintenance lock throughout, so GC, quiesce, and another backup are refused (`Unavailable`).
   1. `meta.last_backup_started_at`.
   2. A passive WAL checkpoint, then the online backup from a second, read-only connection: `backup.sqlite_pages_per_step` pages a step, 10 ms apart. Heartbeats keep writing.
   3. Per repository, the immutable operation and view files and the extra-metadata tables are copied first, without the pause. Then, with its thread paused, the op heads are read, and then the extra-metadata heads. After both reads, the pause copies the immutable files written since the first pass, the workspace and submodule stores, and every `type` file. Reading heads before the files they reach makes the copy consistent even against a writer outside the pause. *(addition: the brief's list missed `store/extra/`, without which no change id resolves; the first pass took the pause on the medium fixture from 106 ms to 6 ms.)*
   4. Without the pause, the git repository is copied: refs, `packed-refs`, `HEAD`, and `config` first, objects after. Every copied ref therefore names an object the copy has. Mtimes are preserved, so `git gc --prune` sees the same ages after a restore. Objects written meanwhile are harmless extras, because jj writes objects before the operations that name them.
   5. Each repository's heads go into `repo/` and `heads.json`. Once every repository is done, the manifest is rewritten with `complete: true` and `meta.last_backup_at` is set. *(amended for #743)* Before that rewrite every file and directory in the backup is synced, and the manifest is synced after it. When the backup creates its directory, the parents that name the new directories are synced too; one that may not be read cannot be opened for that, and the daemon warns and goes on. Each sync is one `fsync`. On Linux that flushes the drive's cache, once for each file. On macOS it does not, so one `F_FULLFSYNC` follows them all, since one for each file costs milliseconds each; a destination whose filesystem cannot do that gets the `fsync`s only, and the daemon warns.

   The database is copied before the jj state. Every workspace row therefore names commits and operations that the copied heads reach.

3. **Quiesce is a standalone RPC** for filesystem snapshots of the state directory. `Quiesce { repo, max_ms }` takes the maintenance lock, holds off automatic snapshots of every workspace (watcher events still mark them dirty) and lease expiry ticks, pauses the repository threads after their queued jobs, starts refusing `Heartbeat` (`Unavailable` with the resume time), and only then checkpoints the WAL (`TRUNCATE`). A request that writes a row outside the repository threads (`Register`, the start of a `Create`) can still add to the WAL afterwards, so the filesystem snapshot must take the whole state directory, the `-wal` and `-shm` files with the database. A named repository that is not open is refused rather than reported held. Snapshot, Create, Release, Move, and Gc wait behind the paused threads up to their own deadlines. `Resume { token }` ends it, and so does the quiesce itself at `min(max_ms or quiesce_max, quiesce_max)`. A crashed caller therefore cannot wedge the daemon. On resume every active lease gets at least `lease.grace` from now. Shutdown resumes first.

4. **Restore is offline.** `reef restore <dir> [--into] [--repo] [--root] [--force]` runs in-process and takes the state directory's `daemon.lock` (`Unavailable` while a daemon runs). It checks everything before it writes anything, and refuses:
   - a manifest without `complete`;
   - a format (above 2) or schema newer than the binary;
   - an existing database, unless `--force`;
   - a repository whose live op heads are not all in `heads.json`, unless `--force`;
   - *(amended for #746)* a backup inside a repository's live `.jj/repo` or artifacts, which the restore moves aside, and a live `.git` that leads into the live `.jj/repo`;
   - *(amended for #761)* a link out of the backup where the repository's data belongs, and a live `.git` or `.jj/repo` it cannot write into. Any other link in a git directory is restored as a link, unless something live other than the same link is in its place, which is kept.

   It then writes, in order:
   - **Each `.jj/repo` copy, staged** beside its target, so a failed copy changes nothing.
   - **The database.** The old one is renamed aside with its `-wal` and `-shm`, so SQLite cannot replay them over the copy.
   - **Each file written into a live directory** goes to a temporary name (`tmp_obj_reef_<pid>.lock` at the top of the directory copied into, where git reads no file it does not know) and is renamed, so a name there always has a whole file, after a failure or a kill too. A live loose object, pack or pack index that has not the backup's bytes is replaced only when the backup's file holds what its name says. Another file under `objects` is the live repository's and stays, unless it is how the backup's begins, as a copy cut off leaves it.
   - *(amended for #795)* **A damaged file of the backup is not copied**, whether or not the live repository has a file of its name, since a good copy may be there under another, in a pack. Every file of an `objects` directory (each submodule's too) that can be checked is: a loose object inflates to its name; a pack, pack index, reverse index, `multi-pack-index` or commit-graph ends with the checksum of the rest. A pack or index also holds its pack's checksum, which is compared with its name, but counts only where the live pack or index of that name does hold it, since git once named packs otherwise. The report lists what was left out: `damaged` where the live file was kept, `not_restored` where there is none, with what can be done about each. Where the restore creates the `.git`, there is no other copy, and what git does with each decides: a damaged loose object is left out (git reports it corrupt, and writes no good copy over it, while an absent one can be fetched); so are a reverse index, a `multi-pack-index` and a commit-graph (git works without them, and fails with damaged ones); a damaged pack or pack index is copied and named, since git still reads what is whole in the pack, and reads nothing from a pack without an index. The new `.git` is put together as `.jj/git.restore-<nanos>` and renamed, so a restore run again after a kill finds none and decides as the first did.
   - *(amended for #795)* **A damaged `multi-pack-index` or commit-graph of the live repository** is kept, and named with the command that writes it again. The restore does not run it.
   - **A source that goes away** fails the copy: each directory copied is held open and its path must still name it at the end, and a restore takes no missing file for one removed meanwhile. What is staged is removed when the restore fails.
   - *(amended for #795)* **What a killed restore left** (`repo.restore-*`, `artifacts.restore-*`, `git.restore-*`, `tmp_obj_reef_*.lock`) is named and not removed. A restore into another state directory can write the same repository under a lock this one does not see, so nothing shows that no restore is using them.
   - **Each staged copy, renamed into place**, the live `.jj/repo` renamed aside first. A `.jj/repo` that two entries name, as two workspaces of one repository do, is restored once: from the colocated entry, whose `.git` was copied with it, or else from the last (#774). What was replaced (the old database, each old `.jj/repo`) is kept under a `.replaced-<nanos>` name and listed in the report: the way back from a `--force`. Nothing removes it. *(addition)*
   - **A colocated `.git`.** If missing, it is created from the copy, without git's index (jj's next colocated command writes it). Otherwise the copy's objects are added (none removed), and its loose refs, `packed-refs`, `HEAD`, and `config` are written over. Loose refs the copy lacks are left alone; a ref only in the live `packed-refs` goes with it.
   - *(amended for #757)* **No commit loses its only name.** Before anything in a git directory (the `.git`, and each submodule's under `modules`) is written over, each ref, and each commit that a file the copy will replace names (`HEAD`, `ORIG_HEAD`, a linked worktree's `HEAD`), that the backup does not hold with the same object gets a ref in that git directory, `refs/reef/replaced/<nanos>/<name without refs/>`: `…/heads/main`, `…/tags/v1`, `…/HEAD`. Once everything is written, those whose name still holds the object are removed again, so what stays is what the restore moved or removed. A restore that fails first keeps them all, and the next run keeps its own beside them. A ref under `refs/reef/replaced/` that would go with `packed-refs` is written loose under its own name. git keeps their objects from `git gc`. jj imports only `refs/heads`, `refs/tags` and `refs/remotes`, so it makes no bookmarks of them and shows none of their commits. The report lists them with the commands that bring a commit back. Reef never removes them: a person does, with `git update-ref -d`. A name whose object the repository lacks gets no ref, since git fails on a broken one, and is named in the report. A git directory with reftable tables the backup does not hold is refused before anything changes, since its refs cannot be read. A reflog of a submodule or a linked worktree that is there is kept, as the `.git`'s own is, which no backup has.
   - **The `default` working copy, with `--root` on a directory that has none.** It is recreated through `LocalWorkingCopy::init`, with the `type` file written by hand, and its commit's files are checked out.
   - **The restored database.** With `--root`, the repository's new paths. With `--into` another state directory, every path under the old one, moved. R1.15's restart grace on every active lease. `last_backup_at` set to the backup's time. `restored_from`, `restored_at`, and `rematerialize_pending`.

   *(amended for #746)* A step that fails once the database is in place, or anything is set aside, ends the restore with an error that says it is not finished and names every `.replaced-` copy. Nothing is rolled back.

5. **Rematerialization on demand.** With `rematerialize_pending` set, the next start rematerializes every active workspace instead of reclaiming one whose directory is gone:
   - It uses the jj workspace's commit in the restored view, or the row's commit if the view has none.
   - The working-copy state always goes, even when it survived: after a `--force` restore it can name an operation the restore took back, and jj's staleness check then fails every snapshot for good. *(addition)*
   - A missing directory is built from the base of that commit's tree, its new working copy seeded from the base's state, and the row records the commit and base. A directory still there is kept as it is, with its base (an overlay's lower layer is that base), and its new working copy is reset to the commit, so the next snapshot records whatever is on disk, edits since the backup included.
   - The jj workspace gets a new working copy (no operation), or is created again on the commit if the view lacks it.
   - One that fails, or whose repository is not open, is left unloaded, not reclaimed, and the flag stays set until every one succeeds.

   A new directory uses the commit's tree, not the row's original `base_tree_id`. A directory built from the original base under a working copy recorded at a later commit would snapshot as a revert of everything since. *(addition)*

6. **Retention is a GC floor.** R1.17's `keep_newer` widens the undo window to `backup.retention` while `last_backup_at` is within it. Nothing a recent backup references is pruned, so restoring that backup never meets a missing object.

## Consequences

- The jj part of a backup restores by file copy alone. `repos/<id>/repo` is a `.jj/repo`: copied over a root's, `jj op log` works there. A backup is also inspectable with jj, without Reef.
- jj's index is never backed up and is rebuilt on first load. The first open after a restore costs a reindex.
- A restored workspace whose directory was lost loses edits made after its last snapshot before the backup. That loss is bounded by the watcher's debounce: directories are caches. One whose directory survived keeps them, and its first snapshot rehashes every file.
- `--force` is the only way to go backwards in time. It sets aside operations and database rows newer than the backup; they stay on disk under `.replaced-<nanos>` names, and a colocated repository's git refs under `refs/reef/replaced/`, until someone removes them. The quickstart (R1.24) says so.
- The pause per repository covers what was written since the first pass, plus a listing of the operation store: never the objects. On the medium fixture with 204 operations it is 6 ms.
- A `git gc` someone runs by hand in a colocated repository during a backup is outside the maintenance lock, and could rewrite packs mid-copy. That is documented, not prevented.
- A backup is restartable only from the start; Phase 1 has no incremental backup. Stores and base caches are not backed up. A restored workspace whose store is missing is marked `store-missing` until `reef store build`.

## Alternatives considered

**`tar` of the state directory with the daemon stopped.** Simple and complete, but it stops every agent for the length of the copy, and it covers only state under the state directory, not each repository's `.jj/repo`. It stays the documented fallback.

**Backing up working-copy state and workspace directories too.** They are caches by design. Copying them multiplies the backup by the number of workspaces and still loses edits since the last snapshot. Rematerializing from the restored commit gives the same result.

**Keeping the old `refs/`, `packed-refs` and `HEAD` as files beside the `.replaced-` directory** (#757). The names would be on disk, but git would not count them: `git gc` could prune the commits, and getting one back would mean reading those files by hand.

**Copying the SQLite file.** It is unsafe with WAL and a live writer: a copy can catch the database and its WAL at different moments. The online backup API exists for this.

**Holding the repository thread for the whole copy, objects included.** It is simpler to reason about, but it stops every snapshot for minutes on a large colocated repository. Reading heads before the immutable files they reach gives the same consistency with a pause of milliseconds.
