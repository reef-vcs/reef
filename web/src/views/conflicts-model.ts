// The Conflicts tab's read (R3.35): the repository's open conflict
// assignments in the daemon's order, the resolver queue first, and the first
// lines of their changes' descriptions. `RepoReader` reads it live on the
// operations that move an assignment or a description, never on a snapshot.
import { client, type Connection } from "../api/connection";
import { isPassing, type ReefError } from "../api/errors";
import { ChangeService } from "../gen/reef/api/v1/changes_pb";
import { ConflictService, type ConflictAssignment } from "../gen/reef/api/v1/conflicts_pb";
import { OperationKind, type Operation } from "../gen/reef/api/v1/operations_pb";
import type { Repository } from "../gen/reef/api/v1/repositories_pb";
import type { FrameScheduler } from "../live/frame";
import type { OperationStore } from "../live/operations";
import type { PresenceStore } from "../live/presence";
import { RepoReader } from "../live/repo-reader";
import { hexFromEither, reverseHex } from "../ui/ids";

/** Open assignments a repository holds at most. */
export const OPEN_MAX = 1_000;
/** A page of `ListConflictAssignments`. */
const PAGE = 200;
/** Changes whose descriptions one read asks for. */
export const DESCRIBED_MAX = 200;

const ASKING: ReadonlySet<OperationKind> = new Set([
  OperationKind.CONFLICT_ASSIGNMENT,
  OperationKind.UNDO,
  OperationKind.DESCRIBE,
]);

export interface ConflictsSnapshot {
  /** The open assignments in the daemon's order; null before the first read. */
  assignments: ConflictAssignment[] | null;
  /** First description lines by hex change id. */
  subjects: ReadonlyMap<string, string>;
  repository: Repository | undefined;
  error: ReefError | null;
  fatal: ReefError | null;
  version: number;
}

export class ConflictsModel extends RepoReader<ConflictsSnapshot> {
  constructor(
    connection: Connection,
    operations: OperationStore,
    presence: PresenceStore,
    frame: FrameScheduler,
    onSessionInvalid: () => void,
    repo: string,
  ) {
    super(connection, operations, presence, frame, onSessionInvalid, repo, {
      assignments: null,
      subjects: new Map(),
      repository: undefined,
      error: null,
      fatal: null,
      version: 0,
    });
  }

  protected onRepository(repository: Repository | undefined) {
    this.update({ repository });
  }

  protected onError(error: ReefError | null) {
    if (!error) return;
    if (this.snapshot.assignments === null && !isPassing(error)) this.update({ fatal: error });
    else this.update({ error });
  }

  protected override asks(operation: Operation): boolean {
    return ASKING.has(operation.kind);
  }

  protected presenceSignature(): string {
    return "";
  }

  protected inReview(): boolean {
    return false;
  }

  protected async read(repo: string): Promise<boolean> {
    const conflicts = client(this.connection, ConflictService);
    const assignments: ConflictAssignment[] = [];
    let pageToken = "";
    do {
      const page = await conflicts.listConflictAssignments({ repo, pageSize: PAGE, pageToken });
      if (this.isStopped()) return true;
      assignments.push(...page.assignments);
      pageToken = page.nextPageToken;
    } while (pageToken && assignments.length < OPEN_MAX);
    const subjects = new Map<string, string>();
    const ids = [
      ...new Set(
        assignments.flatMap((row) => {
          const hex = hexFromEither(row.changeId);
          return hex ? [hex] : [];
        }),
      ),
    ].slice(0, DESCRIBED_MAX);
    if (ids.length > 0) {
      const answer = await client(this.connection, ChangeService).listChanges({
        repo,
        revset: ids.map((id) => `change_id(${reverseHex(id)})`).join(" | "),
        pageSize: 1_000,
        skipSnapshot: true,
      });
      if (this.isStopped()) return true;
      for (const entry of answer.entries) {
        const hex = entry.change && hexFromEither(entry.change.changeId);
        if (hex) subjects.set(hex, entry.change?.description.split("\n", 1)[0] ?? "");
      }
    }
    this.update({ assignments, subjects, error: null, fatal: null });
    return true;
  }
}
