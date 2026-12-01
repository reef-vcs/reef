// One conflict, read live (R3.35): its assignment and events, the conflict
// with its first files' hunks (never a snapshot), the help requests about it,
// and the instruction comments its sides declare. `RepoReader` reads it on the
// operations about its change; the follower records every move of an
// assignment as an operation, so nothing polls.
import { Code } from "@connectrpc/connect";
import { client, type Connection } from "../api/connection";
import { isPassing, isSessionInvalid, reefError, type ReefError } from "../api/errors";
import {
  ConflictAssignmentState,
  type ConflictAssignmentEvent,
} from "../gen/reef/api/v1/assignments_pb";
import { CommentKind, HelpState } from "../gen/reef/api/v1/comment_event_pb";
import { CommentService, type Comment } from "../gen/reef/api/v1/comments_pb";
import {
  ConflictKind,
  ConflictService,
  type Conflict,
  type ConflictAssignment,
} from "../gen/reef/api/v1/conflicts_pb";
import { HistoryService } from "../gen/reef/api/v1/history_pb";
import { OperationKind, type Operation } from "../gen/reef/api/v1/operations_pb";
import type { Repository } from "../gen/reef/api/v1/repositories_pb";
import type { FrameScheduler } from "../live/frame";
import type { OperationStore } from "../live/operations";
import type { PresenceStore } from "../live/presence";
import { RepoReader } from "../live/repo-reader";
import { hexFromEither, reverseHex } from "../ui/ids";
import { changeHexOf, instructionChanges } from "./conflict-logic";

/** Files a read shows with their hunks; the rest are a command. */
export const FILES_SHOWN = 20;
/** Events the history shows before `Show all`. */
export const EVENTS_SHOWN = 20;

export interface ConflictRead {
  /** The change's open assignment, else its newest closed one; null when it has none. */
  assignment: ConflictAssignment | null;
  /** Its events, oldest first, every page. */
  events: ConflictAssignmentEvent[];
  /** The conflict, with its first FILES_SHOWN files and their hunks; null when nothing reads. */
  conflict: Conflict | null;
  /** The commit `conflict` was read at when the assignment closed: the last conflicted one; "" when live. */
  before: string;
  /** The first page's `nextPageToken`: more files than shown. */
  moreFiles: string;
  /** Help requests about the assignment, open or answered. */
  help: Comment[];
  /** Instruction comment text by SHA-256, for the sides' declared instructions. */
  instructions: ReadonlyMap<string, string>;
}

export interface ConflictSnapshot {
  read: ConflictRead | null;
  repository: Repository | undefined;
  error: ReefError | null;
  fatal: ReefError | null;
  /** The last action's outcome, for `conflict-actions.ts`. */
  version: number;
}

/** `NOT_FOUND` from `GetConflictAssignment` for a change with no assignment. */
const ASSIGNMENT_NOT_FOUND = "ASSIGNMENT_NOT_FOUND";
/** `NOT_FOUND` from `GetConflict` for a commit that carries no conflict. */
const NOT_CONFLICTED = "NOT_CONFLICTED";
/** A revision that names no commit. */
const REVISION_NOT_FOUND = "REVISION_NOT_FOUND";

export class ConflictModel extends RepoReader<ConflictSnapshot> {
  /** The change's hex id, once a read learned it; `asks` compares operations to it. */
  private hex: string | undefined;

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
    if (this.snapshot.read === null && !isPassing(error)) {
      this.update({
        fatal:
          error.reason === REVISION_NOT_FOUND
            ? { ...error, message: `No change ${this.change} in this repository.` }
            : error,
      });
    } else {
      this.update({ error });
    }
  }

  /** The operations about this change; nothing else moves it. */
  protected override asks(operation: Operation): boolean {
    const hex = this.hex;
    if (!hex || operation.kind === OperationKind.UNDO) return true;
    if (operation.conflictEvents.some((event) => event.changeId === hex)) return true;
    if (operation.comments.some((comment) => comment.changeId === hex)) return true;
    const effects = operation.effects;
    if (!effects) return false;
    return (
      effects.changeCount > effects.changes.length ||
      effects.changes.some((change) => change.changeId === hex)
    );
  }

  protected presenceSignature(): string {
    return "";
  }

  protected inReview(): boolean {
    return false;
  }

  private revision(): string {
    const hex = hexFromEither(this.change);
    return hex ? reverseHex(hex) : this.change;
  }

  protected async read(repo: string): Promise<boolean> {
    const revision = this.revision();
    const conflicts = client(this.connection, ConflictService);
    let assignment: ConflictAssignment | null = null;
    let events: ConflictAssignmentEvent[] = [];
    try {
      const first = await conflicts.getConflictAssignment({
        repo,
        assignment: revision,
        pageSize: 1_000,
      });
      assignment = first.assignment ?? null;
      events = [...first.events];
      if (first.nextPageToken) {
        const next = await conflicts.getConflictAssignment({
          repo,
          assignment: revision,
          pageSize: 1_000,
          pageToken: first.nextPageToken,
        });
        events.push(...next.events);
      }
    } catch (thrown) {
      if (reefError(thrown).reason !== ASSIGNMENT_NOT_FOUND) throw thrown;
    }
    if (this.isStopped()) return true;

    const closed = assignment?.state === ConflictAssignmentState.CLOSED;
    const at = closed && assignment?.commitId ? assignment.commitId : revision;
    const kind =
      assignment && assignment.kind !== ConflictKind.UNSPECIFIED
        ? assignment.kind
        : ConflictKind.TREE;
    // The help requests are about the change the assignment names; the
    // conflict's own change id is the last resort once it has read.
    const asked = changeHexOf({ assignment, conflict: null }, this.change);
    const [conflict, help] = await Promise.all([
      this.readConflict(repo, at, kind, closed),
      assignment && asked
        ? this.readHelp(repo, asked, assignment)
        : Promise.resolve({ help: [], error: null }),
    ]);
    if (this.isStopped()) return true;
    const last = this.snapshot.read;
    const instructions =
      conflict.conflict && conflict.conflict.id !== last?.conflict?.id
        ? await this.readInstructions(repo, conflict.conflict)
        : (last?.instructions ?? new Map<string, string>());
    if (this.isStopped()) return true;
    const hex = changeHexOf({ assignment, conflict: conflict.conflict }, this.change);
    this.hex = hex || undefined;
    this.update({
      read: {
        assignment,
        events,
        conflict: conflict.conflict,
        before: conflict.before,
        moreFiles: conflict.moreFiles,
        help: help.help,
        instructions,
      },
      error: help.error,
      fatal: null,
    });
    // A help read that no answer came to is a read to run again, after the backoff.
    return help.error === null || !isPassing(help.error);
  }

  /** The conflict at `at`, or null: a closed one whose commit no longer reads was collected. */
  private async readConflict(
    repo: string,
    at: string,
    kind: ConflictKind,
    closed: boolean,
  ): Promise<{ conflict: Conflict | null; before: string; moreFiles: string }> {
    const before = closed ? at : "";
    try {
      const page = await client(this.connection, ConflictService).getConflict({
        repo,
        revision: at,
        kind,
        hunks: true,
        skipSnapshot: true,
        pageSize: FILES_SHOWN,
      });
      return { conflict: page.conflict ?? null, before, moreFiles: page.nextPageToken };
    } catch (thrown) {
      const error = reefError(thrown);
      if (error.reason === NOT_CONFLICTED) return { conflict: null, before, moreFiles: "" };
      // A closed conflict's commit may be collected while its assignment is kept.
      if (closed && error.code === Code.NotFound) {
        return { conflict: null, before, moreFiles: "" };
      }
      throw thrown;
    }
  }

  /** The help requests about `assignment`, open or answered. */
  private async readHelp(
    repo: string,
    hex: string,
    assignment: ConflictAssignment,
  ): Promise<{ help: Comment[]; error: ReefError | null }> {
    try {
      const page = await client(this.connection, CommentService).listComments({
        repo,
        changes: [hex],
        kinds: [CommentKind.HELP_REQUEST],
        helpStates: [HelpState.OPEN, HelpState.ANSWERED],
        pageSize: 50,
      });
      const help = page.comments.filter((comment) => comment.help?.assignmentId === assignment.id);
      return { help, error: null };
    } catch (thrown) {
      // The conflict still reads; the help shown stays, so an answer being
      // typed survives one failed read, and the error says why it is not new.
      const error = reefError(thrown);
      if (isSessionInvalid(error)) throw thrown;
      const shown = (this.snapshot.read?.help ?? []).filter(
        (comment) => comment.help?.assignmentId === assignment.id,
      );
      return { help: shown, error };
    }
  }

  /** The comment text behind each instruction the sides declare; a failure leaves it empty. */
  private async readInstructions(
    repo: string,
    conflict: Conflict,
  ): Promise<ReadonlyMap<string, string>> {
    const instructions = new Map<string, string>();
    const changeIds = instructionChanges(conflict);
    if (changeIds.length === 0) return instructions;
    try {
      const explained = await client(this.connection, HistoryService).explainChanges({
        repo,
        changeIds,
      });
      for (const change of explained.changes) {
        for (const instruction of change.instructions) {
          if (instruction.comment) instructions.set(instruction.sha256, instruction.comment.text);
        }
      }
    } catch {
      // The page reads whole without the text; a side says it is not in Reef.
    }
    return instructions;
  }
}
