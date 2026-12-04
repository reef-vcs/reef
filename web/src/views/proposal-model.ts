// The data of the proposal page (R3.31).
//
// `RepoReader` (live/repo-reader.ts) reads it live from the shared operation
// stream: any operation in the repository asks for one, a comment, a
// transition, a landing or the automatic service's queueing alike. Where the
// destination's policy judges the proposal, its AUTOMATIC presence entry is
// replaced when new evidence changes its status (R3.33, #362), and that asks
// for a read; where nothing judges it (status `OFF`), a read also follows the
// last one by `POLL_MS` while it is in review. `ListProposals` has no
// `at_operation`, so the page never reads at an operation.
//
// The proposal page reads the proposal as a unit, in this order of the page:
// the entry (`ListProposals` for its change, any state), the changes below it
// (R3.11's `dependencies`, with their entries), the policy's verdict
// (`EvaluatePolicy`, over the stack when it has one), the evidence, the
// change's parent (`GetChange`, the base a behavioral diff counts against),
// the comments, the transitions and the declared provenance. A failed policy read
// is shown in its section, and a failed parent read keeps the last base of
// the same commit, else leaves it unread; neither fails the page unless the
// session is invalid.
import { Code } from "@connectrpc/connect";
import { client, type Connection } from "../api/connection";
import { isPassing, type ReefError } from "../api/errors";
import {
  AutomaticState,
  ChangeService,
  type Change,
  type ProposalEntry,
} from "../gen/reef/api/v1/changes_pb";
import { CommentService, type Comment } from "../gen/reef/api/v1/comments_pb";
import { EvidenceService, type Evidence } from "../gen/reef/api/v1/evidence_pb";
import { LifecycleState, type ChangeTransition } from "../gen/reef/api/v1/lifecycle_pb";
import {
  PolicyService,
  type PolicyEvaluation,
  type StackMemberEvaluation,
} from "../gen/reef/api/v1/policy_pb";
import { ProvenanceService, type ProvenanceRecord } from "../gen/reef/api/v1/provenance_pb";
import type { Repository } from "../gen/reef/api/v1/repositories_pb";
import { PresenceKind, type Presence } from "../gen/reef/api/v1/presence_pb";
import type { FrameScheduler } from "../live/frame";
import { stateSignature } from "../live/kinds";
import type { OperationStore } from "../live/operations";
import type { PresenceStore } from "../live/presence";
import { RepoReader } from "../live/repo-reader";
import { hexFromEither } from "../ui/ids";
import type { DiffBase } from "./proposal-behavior";

export { POLL_MS } from "../live/repo-reader";

/** Every lifecycle state a proposal page may find its change in. */
export const ANY_STATE = [
  LifecycleState.DRAFT,
  LifecycleState.PROPOSED,
  LifecycleState.QUEUED,
  LifecycleState.LANDED,
  LifecycleState.DECLINED,
  LifecycleState.WITHDRAWN,
  LifecycleState.SUPERSEDED,
];

/** Comments the page reads at most, in pages; past it the page says so. */
export const COMMENTS_SHOWN = 1_000;

export const NOT_A_PROPOSAL = "NOT_A_PROPOSAL";

// ---- The proposal page ----

/** A change below the proposal (R3.11), with its entry when it has one. */
export interface StackMember {
  changeId: string;
  entry: ProposalEntry | undefined;
}

export interface ProposalRead {
  entry: ProposalEntry;
  /** The changes below it, bottom first. */
  stack: StackMember[];
  /** Its own evaluation; for a stack, as judged in it, and unset when the stack stops below it. */
  evaluation: PolicyEvaluation | undefined;
  /** For a stack, every change of it as the gate would judge it, bottom first. */
  members: StackMemberEvaluation[];
  /** The policy could not be read; the rest of the page stands. */
  policyError: ReefError | null;
  evidence: Evidence[];
  /** What a behavioral diff on the change's tree counts against. */
  base: DiffBase;
  /** Oldest first. */
  comments: Comment[];
  /** More than `COMMENTS_SHOWN`. */
  moreComments: boolean;
  /** Newest first. */
  transitions: ChangeTransition[];
  /** The newest provenance record of the change, if any (R3.04). */
  provenance: ProvenanceRecord | undefined;
}

export interface ProposalSnapshot {
  /** Null until the first read answers. */
  read: ProposalRead | null;
  repository: Repository | undefined;
  /** A failed refresh, or a first read the daemon has not answered; the last good read stays. */
  error: ReefError | null;
  /** The change is not a recorded proposal, or the repository is unknown: the page is replaced. */
  fatal: ReefError | null;
  version: number;
}

export class ProposalModel extends RepoReader<ProposalSnapshot> {
  constructor(
    connection: Connection,
    operations: OperationStore,
    presence: PresenceStore,
    frame: FrameScheduler,
    onSessionInvalid: () => void,
    repo: string,
    private readonly change: string,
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

  protected inReview(): boolean {
    const entry = this.snapshot.read?.entry;
    const state = entry?.lifecycle?.state;
    const open = state === LifecycleState.PROPOSED || state === LifecycleState.QUEUED;
    const judged = entry?.automatic !== undefined && entry.automatic.state !== AutomaticState.OFF;
    return open && !judged;
  }

  protected presenceSignature(entries: Iterable<Presence>): string {
    const changeId = this.snapshot.read?.entry.changeId;
    if (!changeId) return "";
    const mine = [...entries].filter((p) => p.changeId === changeId);
    return stateSignature(mine, PresenceKind.AUTOMATIC, "");
  }

  /** The change's comments, oldest first, page by page up to `COMMENTS_SHOWN`. */
  private async comments(repo: string, changeId: string) {
    const comments: Comment[] = [];
    let token = "";
    do {
      const page = await client(this.connection, CommentService).listComments({
        repo,
        changes: [changeId],
        pageSize: 200,
        pageToken: token,
      });
      comments.push(...page.comments);
      token = page.nextPageToken;
    } while (token && comments.length < COMMENTS_SHOWN);
    return { comments, more: token !== "" };
  }

  /**
   * The tree of the change's single parent, which policy counts a
   * behavioral diff against (`single_parent` in reef-lib): none for a
   * merge, a change on the root (whose parent has no parents) or a
   * conflicted parent (whose tree has no id). A failed read is returned
   * as `failed`, with its error, or null once an invalid session has ended
   * the page.
   */
  private async base(
    repo: string,
    change: Change | undefined,
  ): Promise<DiffBase | { kind: "failed"; error: ReefError | null }> {
    if (!change) return { kind: "unread" };
    const [parent, ...others] = change.parentCommitIds;
    if (parent === undefined || others.length > 0) return { kind: "none" };
    try {
      // `commit_id()`: a bare id would name a bookmark or tag called after it first.
      const read = await client(this.connection, ChangeService).getChange({
        repo,
        revision: `commit_id(${parent})`,
        skipSnapshot: true,
      });
      if (!read.change) return { kind: "unread" };
      const { parentCommitIds, treeId } = read.change;
      return parentCommitIds.length > 0 && treeId
        ? { kind: "parent", tree: treeId }
        : { kind: "none" };
    } catch (thrown) {
      return { kind: "failed", error: this.failed(thrown) };
    }
  }

  protected async read(repo: string): Promise<boolean> {
    const changes = client(this.connection, ChangeService);
    const listed = await changes.listProposals({
      repo,
      changes: [this.change],
      states: ANY_STATE,
    });
    if (this.isStopped()) return true;
    const hex = hexFromEither(this.change) ?? this.change;
    const entry =
      listed.entries.find((e) => e.changeId === hex) ??
      (listed.entries.length === 1 ? listed.entries[0] : undefined);
    if (!entry) {
      this.onError({
        code: Code.NotFound,
        kind: "not_found",
        reason: NOT_A_PROPOSAL,
        message:
          listed.entries.length > 1
            ? `${this.change} names more than one change in review.`
            : `${this.change} was never proposed in this repository.`,
        hint: "Open a proposal from the inbox.",
        next: [],
        metadata: {},
      });
      return true;
    }
    const changeId = entry.changeId;
    const below = entry.dependencies.map((d) => d.changeId);
    const commit = entry.change?.commitId ?? entry.lifecycle?.commitId ?? "";
    const policy = commit
      ? client(this.connection, PolicyService)
          .evaluatePolicy({ repo, revision: commit, stack: below.length > 0, skipSnapshot: true })
          .then(
            ({ evaluation, members }) => ({ evaluation, members, policyError: null }),
            (thrown: unknown) => ({
              evaluation: undefined,
              members: [],
              policyError: this.failed(thrown),
            }),
          )
      : Promise.resolve({ evaluation: undefined, members: [], policyError: null });
    const [stack, policyRead, evidence, baseRead, comments, transitions, provenance] =
      await Promise.all([
        below.length > 0
          ? changes.listProposals({ repo, changes: below, states: ANY_STATE })
          : Promise.resolve({ entries: [] as ProposalEntry[] }),
        policy,
        client(this.connection, EvidenceService).listEvidence({ repo, changeId, pageSize: 200 }),
        this.base(repo, entry.change),
        this.comments(repo, changeId),
        changes.listTransitions({ repo, changes: [changeId], pageSize: 100 }),
        client(this.connection, ProvenanceService).listProvenance({
          repo,
          changeIds: [changeId],
          pageSize: 1,
        }),
      ]);
    if (this.isStopped()) return true;
    // A verdict no answer came for this time: the last one of this commit stands.
    const { policyError } = policyRead;
    const last = this.snapshot.read;
    const sameCommit = last?.entry.change?.commitId === commit;
    const held = policyError && isPassing(policyError) && sameCommit ? last : null;
    // The last base of this commit stands when the parent read fails.
    const baseError = baseRead.kind === "failed" ? baseRead.error : null;
    const base: DiffBase =
      baseRead.kind !== "failed" ? baseRead : sameCommit ? last.base : { kind: "unread" };
    const members = new Map(stack.entries.map((e) => [e.changeId, e]));
    this.update({
      read: {
        entry,
        stack: below.map((id) => ({ changeId: id, entry: members.get(id) })),
        evaluation: (held ?? policyRead).evaluation,
        members: (held ?? policyRead).members,
        policyError,
        evidence: evidence.evidence,
        base,
        comments: comments.comments,
        moreComments: comments.more,
        transitions: transitions.transitions,
        provenance: provenance.records[0],
      },
      error: null,
      fatal: null,
    });
    return ![policyError, baseError].some((error) => error && isPassing(error));
  }
}
