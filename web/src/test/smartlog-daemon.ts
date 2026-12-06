// An in-memory daemon for the smartlog's tests (Connect's router transport):
// a log the test sets as text (test/dag.ts), the reads the view makes, and a
// record of every request.
import { create } from "@bufbuild/protobuf";
import { timestampFromMs } from "@bufbuild/protobuf/wkt";
import { Code, createRouterTransport } from "@connectrpc/connect";
import type { Connection } from "../api/connection";
import {
  ChangeSchema,
  ChangeService,
  GraphEdgeKind,
  ListChangesResponseSchema,
  LogEntrySchema,
  type Change,
  type ListChangesRequest,
  type LogEntry,
} from "../gen/reef/api/v1/changes_pb";
import {
  DiffService,
  FileDiffSchema,
  GetDiffResponseSchema,
  SymbolChangeKind,
  type GetDiffRequest,
} from "../gen/reef/api/v1/diff_pb";
import { EvidenceService, ListEvidenceResponseSchema } from "../gen/reef/api/v1/evidence_pb";
import {
  EntryType,
  FileChangeKind,
  FileChangeSchema,
  FileEntrySchema,
  FileService,
  ListFilesResponseSchema,
  ReadFileResponseSchema,
  type FileEntry,
  type ListFilesRequest,
  type ReadFileRequest,
} from "../gen/reef/api/v1/files_pb";
import {
  ChangeActivitySchema,
  ChangeExplanationSchema,
  ChangeOutcome,
  ExplainChangesResponseSchema,
  ExplainLinesResponseSchema,
  ExplainedInstructionSchema,
  HistoryChangeSchema,
  HistoryService,
  LineSpanSchema,
  QueryChangesResponseSchema,
  SymbolTouchSchema,
  type QueryChangesRequest,
} from "../gen/reef/api/v1/history_pb";
import { ConflictSideProvenanceSchema } from "../gen/reef/api/v1/conflicts_pb";
import { CommentAuthorSchema, CommentSchema } from "../gen/reef/api/v1/comments_pb";
import { EvidenceResult, EvidenceSchema, SignatureCheck } from "../gen/reef/api/v1/evidence_pb";
import { LandingOutcome, LandingSchema } from "../gen/reef/api/v1/landing_pb";
import { TransitionActor } from "../gen/reef/api/v1/lifecycle_pb";
import { ProvenanceContextSchema, ProvenanceRecordSchema } from "../gen/reef/api/v1/provenance_pb";

import {
  GetIdentityResponseSchema,
  IdentityKind,
  IdentitySchema,
  IdentityService,
  ListPasskeysResponseSchema,
} from "../gen/reef/api/v1/identity_pb";
import {
  GetOperationResponseSchema,
  OperationService,
  type GetOperationRequest,
} from "../gen/reef/api/v1/operations_pb";
import { RepositorySchema } from "../gen/reef/api/v1/repositories_pb";
import {
  GetStatusResponseSchema,
  RepositoryStatusSchema,
  StatusService,
  type GetStatusRequest,
} from "../gen/reef/api/v1/status_pb";
import {
  IndexSymbolsResponseSchema,
  SearchSymbolsResponseSchema,
  SymbolIndexState,
  SymbolIndexStatusSchema,
  SymbolService,
  type IndexSymbolsRequest,
  type SearchSymbolsRequest,
  type SymbolIndexStatus,
  type SymbolOccurrence,
} from "../gen/reef/api/v1/symbols_pb";
import { WorkspaceSchema } from "../gen/reef/api/v1/workspaces_pb";
import { dag } from "./dag";
import { daemonError, operation } from "./fakes";

export const REPO = "a3dda866c7e8f343";

const KINDS = {
  direct: GraphEdgeKind.DIRECT,
  indirect: GraphEdgeKind.INDIRECT,
  missing: GraphEdgeKind.MISSING,
};

/** Hex ids for test names: `a2` is commit `a2` of change `a2`, padded with zeros. */
export function hexId(name: string): string {
  let hex = "";
  for (let i = 0; i < name.length; i++) hex += name.charCodeAt(i).toString(16);
  return hex.padEnd(32, "0").slice(0, 32);
}

/** One explained change for the Audit page's tests. */
function changeExplanation(changeId: string, subject: string, withRecord: boolean) {
  return create(ChangeExplanationSchema, {
    changeId,
    commitId: changeId.replace(/^./, "c"),
    subject,
    outcome: ChangeOutcome.LANDED,
    provenance: withRecord
      ? create(ConflictSideProvenanceSchema, {
          changeId,
          latestRecord: create(ProvenanceRecordSchema, {
            id: "r".repeat(64),
            commitId: changeId.replace(/^./, "c"),
            changeId,
            agent: "agent-a",
            kind: "explicit",
            context: create(ProvenanceContextSchema, {
              model: "example/model-y",
              harness: "claude-code/2.1.332",
              task: "T-2",
              instructionSha256: "i".repeat(64),
            }),
            signature: SignatureCheck.VALID,
          }),
          records: 3n,
          sessionsTotal: 1,
        })
      : undefined,
    instructions: withRecord
      ? [
          create(ExplainedInstructionSchema, {
            sha256: "i".repeat(64),
            records: 3,
            comment: create(CommentSchema, {
              id: "cmt_0000000000000001",
              changeId,
              text: "also handle <b>None</b>",
              author: create(CommentAuthorSchema, { actor: TransitionActor.HUMAN, agent: "a" }),
            }),
          }),
        ]
      : [],
    instructionsTotal: withRecord ? 1 : 0,
    landing: withRecord
      ? create(LandingSchema, {
          id: "lnd_7928c170045c03cc",
          destination: "main",
          outcome: LandingOutcome.LANDED,
          operationId: "op00000000000001",
          finishedAt: timestampFromMs(1_761_919_380_000),
        })
      : undefined,
    evidence: withRecord
      ? [
          create(EvidenceSchema, {
            evidenceId: "e".repeat(64),
            kind: "signoff",
            result: EvidenceResult.PASS,
          }),
        ]
      : [],
    evidenceTotal: withRecord ? 1 : 0,
  });
}

/** What a test may set on a change beyond its ids and edges. */
export type ChangeFields = Partial<
  Pick<
    Change,
    | "description"
    | "bookmarks"
    | "tags"
    | "workspaceIds"
    | "jjWorkspaces"
    | "empty"
    | "conflict"
    | "divergent"
    | "hidden"
  >
>;

/** A path of the Files fakes' tree: its type, bytes, or blob id. */
export type FakeTree = Record<string, { type?: EntryType; content?: string; fileId?: string }>;

/**
 * Log entries from test/dag.ts's text. Change ids are hex (`hexId`), commit
 * ids are the names; `fields` adds to a change by commit name.
 */
export function entries(text: string, fields: Record<string, ChangeFields> = {}): LogEntry[] {
  return dag(text).map((node) =>
    create(LogEntrySchema, {
      change: create(ChangeSchema, {
        changeId: hexId(node.changeId),
        commitId: node.id,
        immutable: node.immutable,
        description: `${node.id}: a change\n\nwith a body`,
        committer: {
          name: "Ann",
          email: "ann@example.com",
          at: timestampFromMs(1_761_919_380_000),
        },
        ...fields[node.id],
      }),
      edges: node.edges.map((edge) => ({ commitId: edge.parent, kind: KINDS[edge.kind] })),
    }),
  );
}

export class FakeRepoDaemon {
  log: LogEntry[] = [];
  /** The operation every read is at, unless asked for another. */
  head = "op-1";
  /** Each page holds at most this many entries, as if cut by the 3 MiB limit. */
  pageCap = Number.POSITIVE_INFINITY;
  readonly listCalls: ListChangesRequest[] = [];
  readonly statusCalls: GetStatusRequest[] = [];
  readonly diffCalls: GetDiffRequest[] = [];
  readonly historyCalls: QueryChangesRequest[] = [];
  explainCalls = 0;
  /** Holds each `ExplainLines` answer until it resolves. */
  holdExplain: Promise<void> | undefined;
  failExplain: Error | undefined;
  readonly operationCalls: GetOperationRequest[] = [];
  /** Holds each `ListChanges` answer until it resolves. */
  hold: Promise<void> | undefined;
  failList: Error | undefined;
  /** Thrown by the next `GetStatus` only. */
  failStatusOnce: Error | undefined;
  failHistory: Error | undefined;
  /** `GetOperation` answers with no operation. */
  noOperation = false;
  readonly workspaces = [create(WorkspaceSchema, { id: "ws00000000000001", owner: "agent-a" })];
  /** The Files page's tree: a path, and what it is. A path ending in `/` is a directory. */
  tree: FakeTree = {};
  /** The commit `ListFiles` and `ReadFile` answer with. */
  treeCommit = "c".repeat(32);
  /** Entries one `ListFiles` page holds. */
  filePage = 1000;
  failFiles: Error | undefined;
  /** Holds the next `ListFiles` call's answer until it resolves. */
  holdFiles: Promise<void> | undefined;
  readonly fileCalls: ListFilesRequest[] = [];
  readonly readCalls: ReadFileRequest[] = [];
  readonly searchCalls: SearchSymbolsRequest[] = [];
  /** What `SearchSymbols` finds. */
  searchAnswer: SymbolOccurrence[] = [];
  searchTruncated = false;
  failSearch: Error | undefined;
  failIndex: Error | undefined;
  /** One `IndexSymbols` status per call; the last repeats. */
  indexStatuses: SymbolIndexStatus[] = [];
  readonly indexCalls: IndexSymbolsRequest[] = [];
  /** Called after an `IndexSymbols` call is recorded, with its number. */
  onIndex: ((call: number) => void) | undefined;
  /** Holds every `IndexSymbols` call after the first until it resolves. */
  holdIndex: Promise<void> | undefined;

  private typeOf(path: string, info: FakeTree[string]): EntryType {
    return info.type ?? (path.endsWith("/") ? EntryType.DIRECTORY : EntryType.FILE);
  }

  /** The entries directly under `dir`, in path order. */
  private children(dir: string): FileEntry[] {
    const prefix = dir === "" ? "" : `${dir}/`;
    const entries: FileEntry[] = [];
    for (const [path, info] of Object.entries(this.tree)) {
      if (!path.startsWith(prefix)) continue;
      const rest = path.slice(prefix.length);
      if (rest === "") continue;
      const type = this.typeOf(path, info);
      if (type === EntryType.DIRECTORY) {
        if (!rest.endsWith("/") || rest.slice(0, -1).includes("/")) continue;
      } else if (rest.includes("/")) continue;
      const named = path.endsWith("/") ? path.slice(0, -1) : path;
      entries.push(
        create(FileEntrySchema, {
          path: named,
          type,
          fileId:
            type === EntryType.DIRECTORY || type === EntryType.CONFLICT
              ? ""
              : (info.fileId ?? hexId(info.content ?? named)),
        }),
      );
    }
    entries.sort((a, b) => (a.path < b.path ? -1 : a.path > b.path ? 1 : 0));
    return entries;
  }

  connection(): Connection {
    const transport = createRouterTransport(({ service }) => {
      service(ChangeService, {
        listChanges: async (request) => {
          this.listCalls.push(request);
          await this.hold;
          if (this.failList) throw this.failList;
          const skip = request.pageToken ? Number(request.pageToken) : 0;
          const size = Math.min(request.pageSize || 100, this.pageCap);
          const page = this.log.slice(skip, skip + size);
          const next = skip + page.length;
          return create(ListChangesResponseSchema, {
            entries: page,
            nextPageToken: next < this.log.length ? String(next) : "",
            atOperation: request.atOperation || this.head,
          });
        },
      });
      service(StatusService, {
        getStatus: (request) => {
          this.statusCalls.push(request);
          const fail = this.failStatusOnce;
          this.failStatusOnce = undefined;
          if (fail) throw fail;
          return create(GetStatusResponseSchema, {
            repository: create(RepositorySchema, { id: REPO, root: "/src/reef" }),
            atOperation: request.atOperation,
            repositoryStatus: create(RepositoryStatusSchema, {
              trunkBookmark: "main",
              activeWorkspaces: this.workspaces,
              activeWorkspaceCount: this.workspaces.length,
            }),
          });
        },
      });
      service(DiffService, {
        getDiff: (request) => {
          this.diffCalls.push(request);
          return create(GetDiffResponseSchema, {
            files: [
              create(FileDiffSchema, {
                change: create(FileChangeSchema, {
                  path: "src/a.rs",
                  kind: FileChangeKind.MODIFIED,
                }),
                linesAdded: 3,
                linesRemoved: 1,
              }),
            ],
            totalFiles: 120,
            atOperation: request.atOperation || this.head,
          });
        },
      });
      service(HistoryService, {
        queryChanges: (request) => {
          this.historyCalls.push(request);
          if (this.failHistory) throw this.failHistory;
          if (request.symbols.length > 0) {
            return create(QueryChangesResponseSchema, {
              changes: ["a".repeat(32), "b".repeat(32)].map((changeId) =>
                create(HistoryChangeSchema, {
                  changeId,
                  outcome: ChangeOutcome.LANDED,
                  touches: [
                    create(SymbolTouchSchema, {
                      symbol: "parse",
                      name: "parse",
                      change: SymbolChangeKind.CHANGED,
                      path: "lib.py",
                    }),
                  ],
                }),
              ),
            });
          }
          return create(QueryChangesResponseSchema, {
            changes: [
              create(HistoryChangeSchema, {
                changeId: request.changes[0] ?? "",
                outcome: ChangeOutcome.OPEN,
                activity: [
                  create(ChangeActivitySchema, {
                    agent: "agent-a",
                    workspaceId: "ws00000000000001",
                    operations: 4,
                  }),
                ],
                activityCount: 1,
              }),
            ],
          });
        },
        explainLines: async () => {
          this.explainCalls += 1;
          await this.holdExplain;
          if (this.failExplain) throw this.failExplain;
          const base = changeExplanation("a".repeat(32), "base", false);
          const changed = changeExplanation("b".repeat(32), "strip x", true);
          return create(ExplainLinesResponseSchema, {
            commitId: "c".repeat(32),
            path: "lib.py",
            lineCount: 2,
            spans: [
              create(LineSpanSchema, {
                startLine: 1,
                endLine: 1,
                commitId: "d".repeat(32),
                changeId: base.changeId,
                originLine: 1,
                text: "def parse(x):\n",
              }),
              create(LineSpanSchema, {
                startLine: 2,
                endLine: 2,
                commitId: "e".repeat(32),
                changeId: changed.changeId,
                originLine: 2,
                text: "    return x.strip()\n",
              }),
            ],
            changes: [base, changed],
            changesTotal: 2,
            atOperation: "op00000000000001",
          });
        },
        explainChanges: (request) =>
          create(ExplainChangesResponseSchema, {
            changes: request.changeIds.map((changeId, index) =>
              changeExplanation(changeId, index === 0 ? "touch" : "strip x", true),
            ),
          }),
      });
      service(IdentityService, {
        getIdentity: () =>
          create(GetIdentityResponseSchema, {
            identity: create(IdentitySchema, {
              id: "idn_0000000000000001",
              name: "arsood",
              kind: IdentityKind.PERSON,
              isDefault: true,
            }),
          }),
        listPasskeys: () => create(ListPasskeysResponseSchema, {}),
      });
      service(EvidenceService, {
        listEvidence: () => create(ListEvidenceResponseSchema, {}),
      });
      service(FileService, {
        listFiles: async (request) => {
          this.fileCalls.push(request);
          if (this.failFiles) throw this.failFiles;
          const held = this.tree[request.path];
          if (held && this.typeOf(request.path, held) !== EntryType.DIRECTORY) {
            throw daemonError(
              Code.FailedPrecondition,
              {
                reason: "NOT_A_DIRECTORY",
                metadata: { path: request.path, type: "ENTRY_TYPE_FILE" },
              },
              `${request.path} is not a directory`,
            );
          }
          const entries = this.children(request.path);
          const skip = request.pageToken ? Number(request.pageToken) : 0;
          const size = Math.min(request.pageSize || 100, this.filePage);
          const page = entries.slice(skip, skip + size);
          const next = skip + page.length;
          const answer = create(ListFilesResponseSchema, {
            entries: page,
            nextPageToken: next < entries.length ? String(next) : "",
            commitId: this.treeCommit,
            atOperation: request.atOperation,
          });
          if (this.holdFiles) {
            const held = this.holdFiles;
            this.holdFiles = undefined;
            await held;
          }
          return answer;
        },
        readFile: (request) => {
          this.readCalls.push(request);
          if (this.failFiles) throw this.failFiles;
          const info = this.tree[request.path];
          if (!info) {
            throw daemonError(
              Code.NotFound,
              { reason: "PATH_NOT_FOUND", metadata: { path: request.path } },
              `${request.path} is not in the tree`,
            );
          }
          const type = this.typeOf(request.path, info);
          if (type === EntryType.DIRECTORY || type === EntryType.SUBMODULE) {
            throw daemonError(
              Code.FailedPrecondition,
              {
                reason: "NOT_A_FILE",
                metadata: { path: request.path, type: `ENTRY_TYPE_${EntryType[type]}` },
              },
              `${request.path} is not a file`,
            );
          }
          const content = new TextEncoder().encode(info.content ?? "");
          const offset = Number(request.offset);
          const limit =
            request.limit === 0n || request.limit > 1_048_576n ? 1_048_576 : Number(request.limit);
          return create(ReadFileResponseSchema, {
            entry: create(FileEntrySchema, {
              path: request.path,
              type,
              fileId: info.fileId ?? hexId(info.content ?? request.path),
            }),
            content: content.slice(offset, offset + limit),
            size: BigInt(content.length),
            commitId: this.treeCommit,
            atOperation: request.atOperation,
          });
        },
      });
      service(SymbolService, {
        searchSymbols: (request) => {
          this.searchCalls.push(request);
          if (this.failSearch) throw this.failSearch;
          return create(SearchSymbolsResponseSchema, {
            symbols: this.searchAnswer,
            truncated: this.searchTruncated,
            commitId: this.treeCommit,
            atOperation: request.atOperation,
          });
        },
        indexSymbols: async (request) => {
          this.indexCalls.push(request);
          this.onIndex?.(this.indexCalls.length);
          if (this.failIndex) throw this.failIndex;
          if (this.holdIndex && this.indexCalls.length > 1) await this.holdIndex;
          const status =
            this.indexStatuses[
              Math.min(this.indexCalls.length - 1, this.indexStatuses.length - 1)
            ] ?? create(SymbolIndexStatusSchema, { state: SymbolIndexState.NOT_INDEXED });
          return create(IndexSymbolsResponseSchema, { status, atOperation: request.atOperation });
        },
      });
      service(OperationService, {
        getOperation: (request) => {
          this.operationCalls.push(request);
          if (this.noOperation) return create(GetOperationResponseSchema, {});
          return create(GetOperationResponseSchema, {
            operation: operation(`${request.operationId}-full`, REPO, 1_761_919_380_000, {
              agent: "agent-a",
            }),
          });
        },
      });
    });
    return { transport, label: "test" };
  }
}
