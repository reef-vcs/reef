// The landed history's read (R3.47): the destination's first-parent history
// at the scrubbed operation, newest first, each commit explained with the
// landing that put it there. Live, it reads again only on what moves a
// destination (a landing, an undo, another jj client or git), joins the new
// page to what it holds, and keeps each explanation once its landing is
// recorded. A landing's record is written just after its operation, so a
// read right after one that finds the newest commit unexplained reads again
// a few times, a second apart.
import { Code, ConnectError } from "@connectrpc/connect";
import { client, type Connection } from "../api/connection";
import { isPassing, type ReefError } from "../api/errors";
import { ChangeService, type Change } from "../gen/reef/api/v1/changes_pb";
import { HistoryService, type ChangeExplanation } from "../gen/reef/api/v1/history_pb";
import { LandingOutcome, LandingService } from "../gen/reef/api/v1/landing_pb";
import { OperationKind, OperationService, type Operation } from "../gen/reef/api/v1/operations_pb";
import type { Repository } from "../gen/reef/api/v1/repositories_pb";
import { after, type Cancel } from "../live/backoff";
import type { FrameScheduler } from "../live/frame";
import type { OperationStore } from "../live/operations";
import type { PresenceStore } from "../live/presence";
import { RepoReader } from "../live/repo-reader";
import {
  CAP,
  PAGE,
  SETTLE_MS,
  SETTLE_TRIES,
  destinationLabel,
  destinationRevset,
  mergeNewest,
} from "./landed-logic";
import type { LandedParams } from "./landed-route";

/** Change ids `ExplainChanges` takes at once. */
const EXPLAIN_BATCH = 100;
/** How soon after a landing's operation a read without its record settles. */
const SETTLE_WINDOW_MS = 2_000;

export interface LandedRead {
  /** What the page calls the destination. */
  label: string;
  /** Newest first, at most CAP. */
  entries: Change[];
  /** The next page's token and the operation the pages read at; token "" at the end. */
  older: { token: string; at: string };
  /** By commit id. */
  explanations: ReadonlyMap<string, ChangeExplanation>;
  /** Distinct destinations of the newest 100 LANDED landings, newest first. */
  destinations: string[];
}

export interface LandedSnapshot {
  read: LandedRead | null;
  repository: Repository | undefined;
  frozenAt: Operation | undefined;
  loadingOlder: boolean;
  error: ReefError | null;
  fatal: ReefError | null;
  version: number;
}

const changesOf = (entries: { change?: Change | undefined }[]): Change[] =>
  entries.flatMap((entry) => (entry.change ? [entry.change] : []));

export class LandedModel extends RepoReader<LandedSnapshot> {
  private readonly revset: string;
  private frozen: Operation | undefined;
  private destinations: string[] | undefined;
  /** When the newest LAND operation arrived. */
  private landSeenAt = Number.NEGATIVE_INFINITY;
  private settleTries = 0;
  private settle: Cancel | undefined;
  /** The read or older page under way; the next waits for it, so neither drops the other's commits. */
  private busy: Promise<unknown> = Promise.resolve();

  constructor(
    connection: Connection,
    operations: OperationStore,
    presence: PresenceStore,
    frame: FrameScheduler,
    onSessionInvalid: () => void,
    private readonly params: LandedParams,
  ) {
    super(connection, operations, presence, frame, onSessionInvalid, params.repo, {
      read: null,
      repository: undefined,
      frozenAt: undefined,
      loadingOlder: false,
      error: null,
      fatal: null,
      version: 0,
    });
    this.revset = destinationRevset(params.dest);
  }

  override start(): () => void {
    const stop = super.start();
    return () => {
      stop();
      this.settle?.();
    };
  }

  protected onRepository(repository: Repository | undefined) {
    this.update({ repository });
  }

  protected onError(error: ReefError | null) {
    if (!error) return;
    if (this.snapshot.read === null && !isPassing(error)) this.update({ fatal: error });
    else this.update({ error });
  }

  /** What moves a destination: a landing, an undo, a fetch, another jj client or git. A point is read once. */
  protected override asks(operation: Operation): boolean {
    if (this.params.at) return false;
    if (operation.kind === OperationKind.LAND) {
      this.landSeenAt = Date.now();
      this.settleTries = 0;
      return true;
    }
    return (
      operation.kind === OperationKind.UNDO ||
      operation.kind === OperationKind.FETCH ||
      operation.kind === OperationKind.EXTERNAL ||
      operation.kind === OperationKind.IMPORT_REFS
    );
  }

  protected inReview(): boolean {
    return false;
  }

  protected presenceSignature(): string {
    return "";
  }

  /** Runs `run` after the read or older page under way. */
  private exclusive<T>(run: () => Promise<T>): Promise<T> {
    const next = this.busy.then(run, run);
    this.busy = next.catch(() => undefined);
    return next;
  }

  protected read(repo: string): Promise<boolean> {
    return this.exclusive(() => this.readNow(repo));
  }

  private async readNow(repo: string): Promise<boolean> {
    // A point does not move: a resumed stream does not read it again.
    if (this.isStopped() || (this.frozen && this.snapshot.read)) return true;
    if (this.params.at && !this.frozen) {
      const { operation } = await client(this.connection, OperationService).getOperation({
        repo,
        operationId: this.params.at,
      });
      if (this.isStopped()) return true;
      if (!operation) throw new ConnectError("The daemon returned no operation.", Code.NotFound);
      this.frozen = operation;
    }
    const page = await client(this.connection, ChangeService).listChanges({
      repo,
      revset: this.revset,
      atOperation: this.frozen?.id ?? "",
      skipSnapshot: true,
      pageSize: PAGE,
    });
    if (this.isStopped()) return true;
    const held = this.snapshot.read;
    const newest = changesOf(page.entries);
    const merged = held && !this.frozen ? mergeNewest(held.entries, newest) : null;
    const entries = merged?.joined ? merged.entries.slice(0, CAP) : newest;
    const older =
      merged?.joined && held ? held.older : { token: page.nextPageToken, at: page.atOperation };
    const explanations = await this.explain(repo, entries, held?.explanations, PAGE);
    if (this.isStopped()) return true;
    if (this.destinations === undefined) this.destinations = await this.readDestinations(repo);
    if (this.isStopped()) return true;
    this.update({
      read: {
        label: destinationLabel(this.params.dest, entries, [
          ...entries.flatMap(
            (entry) => explanations.get(entry.commitId)?.landing?.destination ?? [],
          ),
          ...this.destinations,
        ]),
        entries,
        older,
        explanations,
        destinations: this.destinations,
      },
      frozenAt: this.frozen,
      error: null,
      fatal: null,
    });
    this.settleIfUnrecorded(entries, explanations);
    return true;
  }

  /** The next page of older commits, appended and explained; one at a time, up to CAP. */
  async loadOlder(): Promise<void> {
    const held = this.snapshot.read;
    if (!held || !this.repoId || this.snapshot.loadingOlder) return;
    if (!held.older.token || held.entries.length >= CAP) return;
    this.update({ loadingOlder: true });
    await this.exclusive(() => this.loadOlderNow());
  }

  private async loadOlderNow(): Promise<void> {
    const read = this.snapshot.read;
    const repo = this.repoId;
    if (this.isStopped()) return;
    if (!read || !repo || !read.older.token || read.entries.length >= CAP) {
      this.update({ loadingOlder: false });
      return;
    }
    try {
      const page = await client(this.connection, ChangeService).listChanges({
        repo,
        revset: this.revset,
        atOperation: read.older.at,
        skipSnapshot: true,
        pageSize: PAGE,
        pageToken: read.older.token,
      });
      if (this.isStopped()) return;
      const entries = [...read.entries, ...changesOf(page.entries)].slice(0, CAP);
      const explanations = await this.explain(repo, entries, read.explanations, 0);
      if (this.isStopped()) return;
      this.update({
        read: {
          ...read,
          entries,
          explanations,
          older: { token: page.nextPageToken, at: page.atOperation },
        },
        loadingOlder: false,
        error: null,
      });
    } catch (thrown) {
      if (this.isStopped()) return;
      const error = this.failed(thrown);
      this.update({ loadingOlder: false, ...(error ? { error } : {}) });
    }
  }

  /**
   * The explanations of `entries` by commit id, 100 change ids a call. Those
   * held are kept, except the newest `fresh` entries' without a landing,
   * which are asked again: a landing's record may have arrived since.
   */
  private async explain(
    repo: string,
    entries: readonly Change[],
    held: ReadonlyMap<string, ChangeExplanation> | undefined,
    fresh: number,
  ): Promise<Map<string, ChangeExplanation>> {
    const kept = new Map<string, ChangeExplanation>();
    const asked: Change[] = [];
    entries.forEach((entry, i) => {
      const known = held?.get(entry.commitId);
      if (known && (known.landing || i >= fresh)) kept.set(entry.commitId, known);
      else asked.push(entry);
    });
    const history = client(this.connection, HistoryService);
    for (let i = 0; i < asked.length; i += EXPLAIN_BATCH) {
      const batch = asked.slice(i, i + EXPLAIN_BATCH);
      const { changes } = await history.explainChanges({
        repo,
        changeIds: batch.map((entry) => entry.changeId),
      });
      if (this.isStopped()) return kept;
      const byChange = new Map(changes.map((explained) => [explained.changeId, explained]));
      for (const entry of batch) {
        const explained = byChange.get(entry.changeId);
        if (explained) kept.set(entry.commitId, explained);
      }
    }
    return kept;
  }

  /** The destinations Reef lands onto, newest first; none when the read fails. */
  private async readDestinations(repo: string): Promise<string[]> {
    try {
      const { landings } = await client(this.connection, LandingService).listLandings({
        repo,
        outcomes: [LandingOutcome.LANDED],
        pageSize: 100,
      });
      return [...new Set(landings.map((landing) => landing.destination).filter(Boolean))];
    } catch {
      return [];
    }
  }

  /** Reads again soon when a landing just ran and the newest commit has no record of it yet. */
  private settleIfUnrecorded(
    entries: readonly Change[],
    explanations: ReadonlyMap<string, ChangeExplanation>,
  ) {
    const newest = entries[0];
    const recorded = newest ? Boolean(explanations.get(newest.commitId)?.landing) : true;
    const settling = this.settleTries > 0 || Date.now() - this.landSeenAt <= SETTLE_WINDOW_MS;
    if (this.frozen || recorded || !settling || this.settleTries >= SETTLE_TRIES) {
      this.settleTries = 0;
      return;
    }
    this.settleTries++;
    this.settle?.();
    this.settle = after(SETTLE_MS, () => {
      this.settle = undefined;
      this.refreshNow();
    });
  }
}
