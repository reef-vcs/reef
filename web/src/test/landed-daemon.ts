// An in-memory daemon for the landed history's tests (Connect's router
// transport): a destination's history, live and per operation, the
// explanations, the landings and the operations the test sets, the default
// identity and its passkeys, `StartRevert`'s fixed one-use challenge (#478)
// and `RevertChange`'s answer (R3.47 PR 2), and a record of every request.
import { create, type MessageInitShape } from "@bufbuild/protobuf";
import { timestampFromMs } from "@bufbuild/protobuf/wkt";
import { Code, ConnectError, createRouterTransport } from "@connectrpc/connect";
import type { Connection } from "../api/connection";
import {
  ChangeSchema,
  ChangeService,
  ListChangesResponseSchema,
  LogEntrySchema,
  RevertChangeResponseSchema,
  SignatureSchema,
  StartRevertResponseSchema,
  type Change,
  type ListChangesRequest,
  type RevertChangeRequest,
  type RevertChangeResponse,
  type StartRevertRequest,
  type StartRevertResponse,
} from "../gen/reef/api/v1/changes_pb";
import {
  ChangeExplanationSchema,
  ChangeOutcome,
  ExplainChangesResponseSchema,
  HistoryService,
  type ChangeExplanation,
  type ExplainChangesRequest,
} from "../gen/reef/api/v1/history_pb";
import {
  LandedChangeSchema,
  LandingOutcome,
  LandingSchema,
  LandingService,
  ListLandingsResponseSchema,
  type Landing,
  type ListLandingsRequest,
} from "../gen/reef/api/v1/landing_pb";
import {
  GetIdentityResponseSchema,
  IdentityService,
  ListPasskeysResponseSchema,
  type Passkey,
} from "../gen/reef/api/v1/identity_pb";
import {
  GetOperationResponseSchema,
  OperationService,
  type GetOperationRequest,
  type Operation,
} from "../gen/reef/api/v1/operations_pb";
import {
  GetRepositoryResponseSchema,
  RepositorySchema,
  RepositoryService,
} from "../gen/reef/api/v1/repositories_pb";
import { daemonError } from "./fakes";
import { person } from "./identity-daemon";
import { started } from "./oplog-daemon";

export const REPO = "a3dda866c7e8f343";
export const T = Date.UTC(2026, 11, 1, 12, 0, 0);
/** The operation a live read answers at. */
export const HEAD_OP = "f".repeat(128);

/** Change `n`: hex ids from `n`, a subject, and committed `n` minutes after `T`. */
export function change(n: number, init: MessageInitShape<typeof ChangeSchema> = {}): Change {
  const hex = n.toString(16);
  const signature = create(SignatureSchema, {
    name: "Ann",
    email: "ann@example.com",
    at: timestampFromMs(T + n * 60_000),
  });
  return create(ChangeSchema, {
    changeId: hex.padStart(32, "c"),
    commitId: hex.padStart(40, "0"),
    description: `Change ${String(n)}\n\nbody`,
    author: signature,
    committer: signature,
    ...init,
  });
}

/** A landing by the operation `op`, onto main. */
export function landing(op: string, init: MessageInitShape<typeof LandingSchema> = {}): Landing {
  return create(LandingSchema, {
    id: `lnd_${op.slice(0, 16)}`,
    repoId: REPO,
    destination: "main",
    outcome: LandingOutcome.LANDED,
    operationId: op,
    finishedAt: timestampFromMs(T),
    createdAt: timestampFromMs(T),
    ...init,
  });
}

/** What Reef recorded about `of`: an agent's records, and `landed` when given. */
export function explanation(of: Change, landed?: Landing): ChangeExplanation {
  return create(ChangeExplanationSchema, {
    changeId: of.changeId,
    commitId: of.commitId,
    subject: of.description.split("\n", 1)[0] ?? "",
    outcome: ChangeOutcome.LANDED,
    provenance: {
      changeId: of.changeId,
      latestRecord: { agent: "agent@e2e", context: { model: "m-1", task: "R3.47" } },
    },
    evidenceTotal: landed ? 2 : 0,
    ...(landed
      ? {
          landing: create(LandingSchema, {
            ...landed,
            changes: [create(LandedChangeSchema, { changeId: of.changeId })],
          }),
        }
      : {}),
  });
}

/** A page token: where the next page starts and the operation it reads. */
interface Token {
  skip: number;
  at: string;
}

export class FakeLandedDaemon {
  /** The live history, newest first. */
  history: Change[] = [];
  /** The history at an operation, by its full id. */
  readonly at = new Map<string, Change[]>();
  /** By change id; a change with none is explained with no landing. */
  readonly explained = new Map<string, ChangeExplanation>();
  landings: Landing[] = [];
  readonly operations = new Map<string, Operation>();
  failList: Error | undefined;
  failLandings: Error | undefined;
  /** Holds each list answer until it resolves. */
  holdList: Promise<void> | undefined;
  /** Holds each later page's answer, read when the request arrived, until it resolves. */
  holdOlder: Promise<void> | undefined;
  readonly listCalls: ListChangesRequest[] = [];
  readonly explainCalls: ExplainChangesRequest[] = [];
  readonly landingCalls: ListLandingsRequest[] = [];
  readonly getCalls: GetOperationRequest[] = [];
  readonly identity = person("ann");
  /** The default identity's live passkeys. */
  passkeys: Passkey[] = [];
  revert: RevertChangeResponse | Error = create(RevertChangeResponseSchema, {});
  readonly revertCalls: RevertChangeRequest[] = [];
  /** What `StartRevert` answers, or throws; unset for the fixed challenge. */
  startRevert: StartRevertResponse | Error | undefined;
  readonly startRevertCalls: StartRevertRequest[] = [];

  connection(): Connection {
    const transport = createRouterTransport(({ service }) => {
      service(RepositoryService, {
        getRepository: () =>
          create(GetRepositoryResponseSchema, {
            repository: create(RepositorySchema, { id: REPO, root: "/src/reef" }),
          }),
      });
      service(ChangeService, {
        listChanges: async (request) => {
          this.listCalls.push(request);
          if (this.failList) throw this.failList;
          await this.holdList;
          const token: Token = request.pageToken
            ? (JSON.parse(request.pageToken) as Token)
            : { skip: 0, at: request.atOperation || HEAD_OP };
          const history =
            token.at === HEAD_OP ? this.history : (this.at.get(token.at) ?? this.history);
          const size = request.pageSize || 50;
          const page = history.slice(token.skip, token.skip + size);
          const next = token.skip + page.length;
          if (request.pageToken) await this.holdOlder;
          return create(ListChangesResponseSchema, {
            entries: page.map((change) => create(LogEntrySchema, { change })),
            atOperation: token.at,
            nextPageToken:
              next < history.length ? JSON.stringify({ skip: next, at: token.at }) : "",
          });
        },
        startRevert: (request) => {
          this.startRevertCalls.push(request);
          if (this.startRevert instanceof Error) throw this.startRevert;
          if (this.startRevert) return this.startRevert;
          return create(StartRevertResponseSchema, {
            ...started(this),
            destination: request.destination || "main",
          });
        },
        revertChange: (request) => {
          this.revertCalls.push(request);
          if (this.revert instanceof Error) throw this.revert;
          return this.revert;
        },
      });
      service(IdentityService, {
        getIdentity: () => create(GetIdentityResponseSchema, { identity: this.identity }),
        listPasskeys: () => create(ListPasskeysResponseSchema, { passkeys: this.passkeys }),
      });
      service(HistoryService, {
        explainChanges: (request) => {
          this.explainCalls.push(request);
          return create(ExplainChangesResponseSchema, {
            changes: request.changeIds.map((id) => {
              const found = this.explained.get(id);
              if (found) return found;
              const of = [...this.history, ...[...this.at.values()].flat()].find(
                (c) => c.changeId === id,
              );
              return of ? explanation(of) : create(ChangeExplanationSchema, { changeId: id });
            }),
          });
        },
      });
      service(LandingService, {
        listLandings: (request) => {
          this.landingCalls.push(request);
          if (this.failLandings) throw this.failLandings;
          return create(ListLandingsResponseSchema, { landings: this.landings });
        },
      });
      service(OperationService, {
        getOperation: (request) => {
          this.getCalls.push(request);
          const found =
            this.operations.get(request.operationId) ??
            [...this.operations.values()].find((o) => o.id.startsWith(request.operationId));
          if (!found) {
            throw daemonError(Code.NotFound, {
              reason: "OPERATION_NOT_FOUND",
              hint: "List operations with reef op log.",
            });
          }
          return create(GetOperationResponseSchema, { operation: found });
        },
      });
    });
    return { transport, label: "test" };
  }
}

/** A failure the daemon sends for any call. */
export const unavailable = () => new ConnectError("the daemon is restarting", Code.Unavailable);
