// One repository read live (R3.31, moved out of the proposal page's model for
// every live page, R3.34).
//
// Nothing is read until the shared operation stream is live, so an operation
// recorded after a read arrives on it and asks for another, and refreshes are
// paced (live/paced.ts). An operation of the repository asks for one unless
// `asks` declines it: a snapshot, on an active repository, would otherwise ask
// on every write. Evidence records no operation, so a page whose state can
// move with no event polls `POLL_MS` while `inReview` says so.
import { client, type Connection } from "../api/connection";
import { isPassing, isSessionInvalid, reefError, type ReefError } from "../api/errors";
import { streamsOf } from "../api/streams";
import type { Operation } from "../gen/reef/api/v1/operations_pb";
import type { Presence } from "../gen/reef/api/v1/presence_pb";
import { RepositoryService, type Repository } from "../gen/reef/api/v1/repositories_pb";
import { FrameNotifier, type FrameScheduler } from "./frame";
import type { OperationBatch, OperationStore } from "./operations";
import { after, type Cancel } from "./backoff";
import { Paced } from "./paced";
import type { PresenceStore } from "./presence";

/** How long after a read the next one comes while something is in review: evidence records no operation. */
export const POLL_MS = 10_000;

/** A read of one repository, refreshed on its operations, one in flight. */
export abstract class RepoReader<S extends { version: number }> {
  protected snapshot: S;
  protected repoId: string | undefined;
  protected stopped = false;
  private readonly notifier: FrameNotifier;
  private readonly paced: Paced;
  private requested = false;
  private waiting = false;
  private poll: Cancel | undefined;

  private signature = "";

  constructor(
    protected readonly connection: Connection,
    private readonly operations: OperationStore,
    private readonly presence: PresenceStore,
    frame: FrameScheduler,
    protected readonly onSessionInvalid: () => void,
    protected readonly repo: string,
    initial: S,
  ) {
    this.notifier = new FrameNotifier(frame);
    this.paced = new Paced(() => this.refresh());
    this.snapshot = initial;
  }

  subscribe = (listener: () => void): (() => void) => this.notifier.subscribe(listener);

  getSnapshot = (): S => this.snapshot;

  start(): () => void {
    const unsubscribe = this.operations.subscribe((batch) => {
      this.onBatch(batch);
    });
    const unsubscribePresence = this.presence.subscribe(() => {
      this.onPresence();
    });
    const unsubscribeResume = streamsOf(this.connection).onResume(() => {
      if (this.requested) this.paced.requestNow();
    });
    if (this.operations.live) this.requestFirst();
    return () => {
      this.stopped = true;
      unsubscribe();
      unsubscribeResume();
      unsubscribePresence();
      this.paced.stop();
      this.poll?.();
    };
  }

  /** A method, so a check after an await is not narrowed away. */
  protected isStopped(): boolean {
    return this.stopped;
  }

  /** Reads again now: after the page's own write, which the stream also reports. */
  refreshNow() {
    this.paced.requestNow();
  }

  /** Whether all of it was answered. */
  protected abstract read(repo: string): Promise<boolean>;

  /** Whether evidence may arrive with no event: in review, and judged by nothing. */
  protected abstract inReview(): boolean;

  /** The live presence entries whose change asks for a read, as one string. */
  protected abstract presenceSignature(entries: Iterable<Presence>): string;

  /** Whether an operation of the repository asks for a read; every one by default. */
  // eslint-disable-next-line @typescript-eslint/no-unused-vars -- the hook's parameter names what a subclass decides on.
  protected asks(_operation: Operation): boolean {
    return true;
  }

  protected update(patch: Partial<S>) {
    this.snapshot = { ...this.snapshot, ...patch, version: this.snapshot.version + 1 };
    this.notifier.notify();
  }

  /** A failed read: an invalid session ends the page; any other error is the model's. */
  protected failed(thrown: unknown): ReefError | null {
    const error = reefError(thrown);
    if (isSessionInvalid(error)) {
      this.onSessionInvalid();
      return null;
    }
    return error;
  }

  /** The next read `POLL_MS` from now while in review; a hidden tab only waits again. */
  private arm() {
    this.poll?.();
    this.poll = undefined;
    if (this.isStopped() || !this.inReview()) return;
    this.poll = after(POLL_MS, () => {
      this.poll = undefined;
      if (typeof document !== "undefined" && document.visibilityState === "hidden") this.arm();
      else this.paced.request();
    });
  }

  private onPresence() {
    const signature = this.presenceSignature(this.presence.entries.values());
    if (signature === this.signature) return;
    this.signature = signature;
    if (this.requested && this.operations.live) this.paced.request();
  }

  private requestFirst() {
    if (this.requested) return;
    this.requested = true;
    this.paced.request();
  }

  private onBatch(batch: OperationBatch) {
    let ask = batch.reset || this.waiting;
    for (const operation of batch.operations) {
      if ((this.repoId === undefined || operation.repoId === this.repoId) && this.asks(operation)) {
        ask = true;
      }
    }
    if (batch.live && !this.requested) {
      this.requestFirst();
      return;
    }
    if (!ask || !this.requested) return;
    this.waiting = !batch.live;
    if (batch.live) this.paced.request();
  }

  private refresh(): Promise<boolean> | undefined {
    if (this.stopped) return undefined;
    if (!this.operations.live) {
      this.waiting = true;
      return undefined;
    }
    return this.readRepo();
  }

  private async readRepo(): Promise<boolean> {
    try {
      if (this.repoId === undefined) {
        const { repository } = await client(this.connection, RepositoryService).getRepository({
          repo: this.repo,
        });
        if (this.isStopped()) return true;
        this.repoId = repository?.id || this.repo;
        this.onRepository(repository);
      }
      return await this.read(this.repoId);
    } catch (thrown) {
      if (this.isStopped()) return true;
      const error = this.failed(thrown);
      this.onError(error);
      return error === null || !isPassing(error);
    } finally {
      this.arm();
    }
  }

  protected abstract onRepository(repository: Repository | undefined): void;

  protected abstract onError(error: ReefError | null): void;
}
