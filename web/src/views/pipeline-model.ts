// The landing page's read (R3.34): the queue in the daemon's order, the open
// batch and the last day's, and the descriptions of the changes they hold.
// `RepoReader` reads it live from the shared operation stream. It asks on the
// operations that move a landing (transition, land, batch, undo) and on a
// job's claim or end (its presence signature), never on a snapshot; while
// something is queued or in flight it also polls, because a trial reused
// after a restart writes no operation and the minutes age the queue.
import { client, type Connection } from "../api/connection";
import { isPassing, type ReefError } from "../api/errors";
import { ChangeService } from "../gen/reef/api/v1/changes_pb";
import {
  BatchState,
  LandingService,
  type Landing,
  type LandingBatch,
} from "../gen/reef/api/v1/landing_pb";
import { OperationKind, type Operation } from "../gen/reef/api/v1/operations_pb";
import { PresenceKind, type Presence } from "../gen/reef/api/v1/presence_pb";
import type { Repository } from "../gen/reef/api/v1/repositories_pb";
import { timestampFromMs } from "@bufbuild/protobuf/wkt";
import type { FrameScheduler } from "../live/frame";
import type { OperationStore } from "../live/operations";
import type { PresenceStore } from "../live/presence";
import { RepoReader } from "../live/repo-reader";
import { hexFromEither, reverseHex } from "../ui/ids";
import { RECENT_MS, describedIds, pipeline } from "./pipeline-logic";

/** Landings the page holds at most: the daemon's `MAX_QUEUED`. */
const QUEUED_MAX = 1_000;
/** Batches the page asks for: the open one and the last day's ten. */
const BATCH_PAGE = 11;

export interface PipelineRead {
  /** The daemon's queue order, every page, at most 1,000. */
  queued: Landing[];
  /** `ListBatches`' answer, newest first. */
  batches: LandingBatch[];
  /** Hex change id -> first description line ("" for none). */
  subjects: ReadonlyMap<string, string>;
}

export interface PipelineSnapshot {
  read: PipelineRead | null;
  repository: Repository | undefined;
  error: ReefError | null;
  fatal: ReefError | null;
  version: number;
}

const firstLine = (description: string): string => description.split("\n", 1)[0] ?? "";

export class PipelineModel extends RepoReader<PipelineSnapshot> {
  constructor(
    connection: Connection,
    operations: OperationStore,
    presence: PresenceStore,
    frame: FrameScheduler,
    onSessionInvalid: () => void,
    repo: string,
  ) {
    super(connection, operations, presence, frame, onSessionInvalid, repo, {
      read: null,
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
    if (this.snapshot.read === null && !isPassing(error)) this.update({ fatal: error });
    else this.update({ error });
  }

  /** The operations that move a landing; a snapshot does not. */
  protected override asks(operation: Operation): boolean {
    return (
      operation.kind === OperationKind.TRANSITION ||
      operation.kind === OperationKind.LAND ||
      operation.kind === OperationKind.BATCH ||
      operation.kind === OperationKind.UNDO
    );
  }

  /** The repository's jobs as `<job_id>:<state>`: a claim or an end asks, progress does not. */
  protected presenceSignature(entries: Iterable<Presence>): string {
    const repoId = this.repoId;
    if (!repoId) return "";
    const jobs: string[] = [];
    for (const entry of entries) {
      if (entry.kind !== PresenceKind.JOB || entry.repoId !== repoId) continue;
      jobs.push(`${entry.job?.jobId ?? entry.id}:${String(entry.job?.state ?? 0)}`);
    }
    return jobs.sort().join(",");
  }

  protected inReview(): boolean {
    const read = this.snapshot.read;
    if (!read) return false;
    return (
      read.queued.length > 0 || read.batches.some((batch) => batch.state !== BatchState.FINISHED)
    );
  }

  /** Every page of the queue at the daemon's cap, in its order. */
  private async queue(repo: string): Promise<Landing[]> {
    const landings = client(this.connection, LandingService);
    const queued: Landing[] = [];
    let token = "";
    do {
      const page = await landings.listLandings({
        repo,
        queueOrder: true,
        pageSize: 1_000,
        pageToken: token,
      });
      queued.push(...page.landings);
      token = page.nextPageToken;
    } while (token && queued.length < QUEUED_MAX && !this.isStopped());
    return queued.slice(0, QUEUED_MAX);
  }

  protected async read(repo: string): Promise<boolean> {
    const landings = client(this.connection, LandingService);
    const [queued, listed] = await Promise.all([
      this.queue(repo),
      landings.listBatches({
        repo,
        finishedAfter: timestampFromMs(Date.now() - RECENT_MS),
        pageSize: BATCH_PAGE,
      }),
    ]);
    if (this.isStopped()) return true;
    const batches = listed.batches;
    const ids = describedIds(pipeline(queued, batches));
    const subjects = new Map<string, string>();
    if (ids.length > 0) {
      const revset = ids.map((id) => `change_id(${reverseHex(id)})`).join(" | ");
      const answer = await client(this.connection, ChangeService).listChanges({
        repo,
        revset,
        pageSize: 1_000,
        skipSnapshot: true,
      });
      if (this.isStopped()) return true;
      for (const entry of answer.entries) {
        const change = entry.change;
        if (!change) continue;
        const hex = hexFromEither(change.changeId);
        if (hex) subjects.set(hex, firstLine(change.description));
      }
    }
    this.update({ read: { queued, batches, subjects }, error: null, fatal: null });
    return true;
  }
}
