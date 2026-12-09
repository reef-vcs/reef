// The Map page's reads (R3.36): one repository's workspace map at head,
// refreshed on its operations, and the focus directory's listing at trunk
// when trunk moves. Plain values for the page to render.
import { client, type Connection } from "../api/connection";
import { reefError, type ReefError } from "../api/errors";
import { EntryType, FileService } from "../gen/reef/api/v1/files_pb";
import { OperationKind, type Operation } from "../gen/reef/api/v1/operations_pb";
import type { Repository } from "../gen/reef/api/v1/repositories_pb";
import { WorkspaceService, type GetWorkspaceMapResponse } from "../gen/reef/api/v1/workspaces_pb";
import type { FrameScheduler } from "../live/frame";
import type { OperationStore } from "../live/operations";
import type { PresenceStore } from "../live/presence";
import { RepoReader } from "../live/repo-reader";
import { REPOSITORY_NOT_FOUND } from "./fleet-model";
import { PAGE, nameOf } from "./files-logic";

export interface MapSnapshot {
  /** The map read at head; undefined before the first answer. */
  map: GetWorkspaceMapResponse | undefined;
  /** The focus's directories at trunk, by name. */
  listing: string[];
  repository: Repository | undefined;
  error: ReefError | null;
  fatal: ReefError | null;
  version: number;
}

/** Operations that move no tree and no working copy: they ask for no read. */
const QUIET: ReadonlySet<OperationKind> = new Set([
  OperationKind.DESCRIBE,
  OperationKind.COMMENT,
  OperationKind.CONFLICT_ASSIGNMENT,
  OperationKind.TRANSITION,
  OperationKind.PUBLISH,
]);

/** The map's reads: the whole tree's, or one focus directory's. */
export class MapModel extends RepoReader<MapSnapshot> {
  /** The trunk commit and focus the listing was read at. */
  private listed: { trunk: string; focus: string } | undefined;

  constructor(
    connection: Connection,
    operations: OperationStore,
    presence: PresenceStore,
    frame: FrameScheduler,
    onSessionInvalid: () => void,
    repo: string,
    /** The focus, without its trailing `/`; empty for the root. */
    private readonly focus: string,
  ) {
    super(connection, operations, presence, frame, onSessionInvalid, repo, {
      map: undefined,
      listing: [],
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
    if (error === null) return;
    if (error.reason === REPOSITORY_NOT_FOUND && this.snapshot.map === undefined) {
      this.update({ fatal: error });
    } else {
      // The last good map stays; the error shows above it.
      this.update({ error });
    }
  }

  protected override asks(operation: Operation): boolean {
    return !QUIET.has(operation.kind);
  }

  protected presenceSignature(): string {
    return "";
  }

  protected inReview(): boolean {
    return false;
  }

  protected async read(repo: string): Promise<boolean> {
    const map = await client(this.connection, WorkspaceService).getWorkspaceMap({
      repo,
      path: this.focus,
    });
    if (this.isStopped()) return true;
    let listing = this.snapshot.listing;
    const trunk = map.trunkCommitId;
    const listed = this.listed;
    if (
      trunk !== "" &&
      (listed === undefined || listed.trunk !== trunk || listed.focus !== this.focus)
    ) {
      // A focus that exists only in a workspace's change is not in trunk's tree.
      try {
        const answer = await client(this.connection, FileService).listFiles({
          repo,
          revision: trunk,
          path: this.focus,
          skipSnapshot: true,
          pageSize: PAGE,
        });
        if (this.isStopped()) return true;
        listing = answer.entries
          .filter((entry) => entry.type === EntryType.DIRECTORY)
          .map((entry) => nameOf(entry.path));
      } catch (thrown: unknown) {
        if (this.isStopped()) return true;
        const error = reefError(thrown);
        if (error.reason !== "PATH_NOT_FOUND" && error.reason !== "NOT_A_DIRECTORY") throw thrown;
        listing = [];
      }
      this.listed = { trunk, focus: this.focus };
    }
    this.update({ map, listing, error: null, fatal: null });
    return true;
  }
}
