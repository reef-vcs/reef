// An in-memory daemon for the conflict page's tests (Connect's router
// transport): the assignment, the conflict, the help requests and the
// explanations the test sets, and a record of every request (R3.35).
import { create, type MessageInitShape } from "@bufbuild/protobuf";
import { timestampFromMs } from "@bufbuild/protobuf/wkt";
import { Code, createRouterTransport } from "@connectrpc/connect";
import type { Connection } from "../api/connection";
import {
  ConflictAssignmentEventSchema,
  ConflictAssignmentReason,
  ConflictAssignmentState,
  type ConflictAssignmentEvent,
} from "../gen/reef/api/v1/assignments_pb";
import {
  ChangeSchema,
  ChangeService,
  ListChangesResponseSchema,
  LogEntrySchema,
  type Change,
  type ListChangesRequest,
} from "../gen/reef/api/v1/changes_pb";
import {
  CommentService,
  ListCommentsResponseSchema,
  type Comment,
  type ListCommentsRequest,
} from "../gen/reef/api/v1/comments_pb";
import {
  AssignConflictResponseSchema,
  ConflictAssignmentSchema,
  ConflictFileKind,
  ConflictFileSchema,
  ConflictHunkSchema,
  ConflictHunkTermSchema,
  ConflictKind,
  ConflictSchema,
  ConflictService,
  ConflictTermRole,
  ConflictTermSchema,
  GetConflictAssignmentResponseSchema,
  GetConflictResponseSchema,
  ListConflictAssignmentsResponseSchema,
  ReleaseConflictResponseSchema,
  type AssignConflictRequest,
  type Conflict,
  type ConflictAssignment,
  type ConflictFile,
  type ConflictHunk,
  type ConflictTerm,
  type GetConflictAssignmentRequest,
  type GetConflictRequest,
  type ListConflictAssignmentsRequest,
  type ReleaseConflictRequest,
} from "../gen/reef/api/v1/conflicts_pb";
import {
  ExplainChangesResponseSchema,
  HistoryService,
  type ChangeExplanation,
  type ExplainChangesRequest,
} from "../gen/reef/api/v1/history_pb";
import {
  GetRepositoryResponseSchema,
  RepositorySchema,
  RepositoryService,
} from "../gen/reef/api/v1/repositories_pb";
import { daemonError } from "./fakes";

export const REPO = "a3dda866c7e8f343";
export const T = Date.UTC(2026, 10, 1, 12, 0, 0);

/** An assignment of `id`, assigned by default. */
export function assignment(
  id: string,
  init: MessageInitShape<typeof ConflictAssignmentSchema> = {},
): ConflictAssignment {
  return create(ConflictAssignmentSchema, {
    id,
    changeId: "c1".padEnd(32, "0"),
    kind: ConflictKind.TREE,
    commitId: "c0ffee".padEnd(40, "0"),
    conflictId: "cfl_1",
    state: ConflictAssignmentState.ASSIGNED,
    reason: ConflictAssignmentReason.DEFAULT,
    filesTotal: 1,
    introduced: 1,
    attempts: 1,
    attemptLimit: 3,
    ...init,
  });
}

/** A conflict of `changeId`, two-sided, with no files until one is added. */
export function conflict(
  changeId: string,
  init: MessageInitShape<typeof ConflictSchema> = {},
): Conflict {
  return create(ConflictSchema, {
    id: `cfl_${changeId.slice(0, 8)}`,
    kind: ConflictKind.TREE,
    change: create(ChangeSchema, {
      changeId,
      commitId: `${changeId.slice(0, 8)}c0ffee`.padEnd(40, "0"),
      description: "a conflicted change",
    }),
    arity: 2,
    filesTotal: 0,
    ...init,
  });
}

export function term(
  index: number,
  role: ConflictTermRole,
  init: MessageInitShape<typeof ConflictTermSchema> = {},
): ConflictTerm {
  return create(ConflictTermSchema, { index, role, ...init });
}

export function file(
  path: string,
  init: MessageInitShape<typeof ConflictFileSchema> = {},
): ConflictFile {
  return create(ConflictFileSchema, {
    path,
    id: `file_${path}`,
    kind: ConflictFileKind.CONTENT,
    ...init,
  });
}

/** A conflicted hunk of `texts`, one term each, at line 2. */
export function hunk(
  texts: string[],
  init: MessageInitShape<typeof ConflictHunkSchema> = {},
): ConflictHunk {
  return create(ConflictHunkSchema, {
    resolved: false,
    terms: texts.map((text, index) =>
      create(ConflictHunkTermSchema, {
        index,
        text,
        startLine: 2,
        lineCount: text.split("\n").filter((line) => line !== "").length || 1,
      }),
    ),
    ...init,
  });
}

export class FakeConflictDaemon {
  assignment: ConflictAssignment | null = assignment("asg_1");
  events: ConflictAssignmentEvent[] = [];
  /** By the revision `getConflict` is asked for. */
  conflicts = new Map<string, Conflict>();
  help: Comment[] = [];
  explained: ChangeExplanation[] = [];
  assignments: ConflictAssignment[] = [];
  changes: Change[] = [];
  /** The first `GetConflict` page's token. */
  moreFiles = "";
  failAssignment: Error | undefined;
  failConflict: Error | undefined;
  failComments: Error | undefined;
  failExplain: Error | undefined;
  failAssign: Error | undefined;
  failRelease: Error | undefined;
  failList: Error | undefined;
  failChanges: Error | undefined;
  failRepository: Error | undefined;
  readonly assignmentCalls: GetConflictAssignmentRequest[] = [];
  readonly conflictCalls: GetConflictRequest[] = [];
  readonly commentCalls: ListCommentsRequest[] = [];
  readonly explainCalls: ExplainChangesRequest[] = [];
  readonly assignCalls: AssignConflictRequest[] = [];
  readonly releaseCalls: ReleaseConflictRequest[] = [];
  readonly listCalls: ListConflictAssignmentsRequest[] = [];
  readonly changeCalls: ListChangesRequest[] = [];

  connection(): Connection {
    const transport = createRouterTransport(({ service }) => {
      service(RepositoryService, {
        getRepository: () => {
          if (this.failRepository) throw this.failRepository;
          return create(GetRepositoryResponseSchema, {
            repository: create(RepositorySchema, { id: REPO, root: "/src/reef" }),
          });
        },
      });
      service(ConflictService, {
        getConflictAssignment: (request) => {
          this.assignmentCalls.push(request);
          if (this.failAssignment) throw this.failAssignment;
          if (!this.assignment) {
            throw daemonError(Code.NotFound, { reason: "ASSIGNMENT_NOT_FOUND" });
          }
          return create(GetConflictAssignmentResponseSchema, {
            assignment: this.assignment,
            events: this.events,
          });
        },
        getConflict: (request) => {
          this.conflictCalls.push(request);
          if (this.failConflict) throw this.failConflict;
          const found = this.conflicts.get(request.revision);
          if (!found) throw daemonError(Code.NotFound, { reason: "NOT_CONFLICTED" });
          return create(GetConflictResponseSchema, {
            conflict: found,
            nextPageToken: this.moreFiles,
          });
        },
        assignConflict: (request) => {
          this.assignCalls.push(request);
          if (this.failAssign) throw this.failAssign;
          return create(AssignConflictResponseSchema, { assignment: this.assignment ?? undefined });
        },
        releaseConflict: (request) => {
          this.releaseCalls.push(request);
          if (this.failRelease) throw this.failRelease;
          return create(ReleaseConflictResponseSchema, {
            assignment: this.assignment ?? undefined,
          });
        },
        listConflictAssignments: (request) => {
          this.listCalls.push(request);
          if (this.failList) throw this.failList;
          return create(ListConflictAssignmentsResponseSchema, { assignments: this.assignments });
        },
      });
      service(CommentService, {
        listComments: (request) => {
          this.commentCalls.push(request);
          if (this.failComments) throw this.failComments;
          return create(ListCommentsResponseSchema, {
            comments: this.help.slice(0, request.pageSize || 100),
          });
        },
      });
      service(HistoryService, {
        explainChanges: (request) => {
          this.explainCalls.push(request);
          if (this.failExplain) throw this.failExplain;
          return create(ExplainChangesResponseSchema, { changes: this.explained });
        },
      });
      service(ChangeService, {
        listChanges: (request) => {
          this.changeCalls.push(request);
          if (this.failChanges) throw this.failChanges;
          return create(ListChangesResponseSchema, {
            entries: this.changes.map((change) => create(LogEntrySchema, { change })),
          });
        },
      });
    });
    return { transport, label: "test" };
  }
}

/** An event of one move, for the history tests. */
export function event(
  seq: number,
  init: MessageInitShape<typeof ConflictAssignmentEventSchema> = {},
): ConflictAssignmentEvent {
  return create(ConflictAssignmentEventSchema, {
    id: `cae_${String(seq)}`,
    seq: BigInt(seq),
    changeId: "c1".padEnd(32, "0"),
    conflictId: "cfl_1",
    toState: ConflictAssignmentState.ASSIGNED,
    reason: ConflictAssignmentReason.DEFAULT,
    at: timestampFromMs(T),
    ...init,
  });
}
