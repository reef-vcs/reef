// An in-memory daemon for the landing page's tests (Connect's router
// transport): the queue, the batches and the changes the test sets, and a
// record of every request.
import { create, type MessageInitShape } from "@bufbuild/protobuf";
import { timestampFromMs } from "@bufbuild/protobuf/wkt";
import { createRouterTransport } from "@connectrpc/connect";
import type { Connection } from "../api/connection";
import {
  ChangeSchema,
  ChangeService,
  ListChangesResponseSchema,
  LogEntrySchema,
  type Change,
  type ListChangesRequest,
} from "../gen/reef/api/v1/changes_pb";
import {
  BatchMemberSchema,
  BatchState,
  BatchTrialSchema,
  LandedChangeSchema,
  LandingBatchSchema,
  LandingOutcome,
  LandingSchema,
  LandingService,
  ListBatchesResponseSchema,
  ListLandingsResponseSchema,
  type BatchMember,
  type BatchTrial,
  type Landing,
  type LandingBatch,
  type ListBatchesRequest,
  type ListLandingsRequest,
} from "../gen/reef/api/v1/landing_pb";
import {
  GetRepositoryResponseSchema,
  RepositorySchema,
  RepositoryService,
} from "../gen/reef/api/v1/repositories_pb";
import { hexFromEither } from "../ui/ids";

export const REPO = "a3dda866c7e8f343";
export const T = Date.UTC(2026, 10, 1, 12, 0, 0);

/** A queued landing of `changeId`, in the order the test sets. */
export function landing(
  id: string,
  changeId: string,
  init: MessageInitShape<typeof LandingSchema> = {},
): Landing {
  return create(LandingSchema, {
    id,
    repoId: REPO,
    destination: "main",
    outcome: LandingOutcome.QUEUED,
    changes: [create(LandedChangeSchema, { changeId })],
    createdAt: timestampFromMs(T),
    ...init,
  });
}

export function member(
  position: number,
  landingId: string,
  changeId: string,
  init: MessageInitShape<typeof BatchMemberSchema> = {},
): BatchMember {
  return create(BatchMemberSchema, { position, landingId, changeId, ...init });
}

export function trial(
  prefix: number,
  init: MessageInitShape<typeof BatchTrialSchema> = {},
): BatchTrial {
  return create(BatchTrialSchema, {
    prefix,
    createdAt: timestampFromMs(T),
    ...init,
  });
}

export function batch(
  id: string,
  init: MessageInitShape<typeof LandingBatchSchema> = {},
): LandingBatch {
  return create(LandingBatchSchema, {
    id,
    repoId: REPO,
    destination: "main",
    state: BatchState.TESTING,
    createdAt: timestampFromMs(T),
    ...init,
  });
}

export function change(id: string, description: string): Change {
  return create(ChangeSchema, { changeId: id, commitId: `${id.slice(0, 8)}c0ffee`, description });
}

export class FakePipelineDaemon {
  /** Returned in this order, as the daemon's queue order. */
  queued: Landing[] = [];
  batches: LandingBatch[] = [];
  changes: Change[] = [];
  /** Each page holds at most this many landings. */
  pageCap = Number.POSITIVE_INFINITY;
  failList: Error | undefined;
  failRepository: Error | undefined;
  readonly landingCalls: ListLandingsRequest[] = [];
  readonly batchCalls: ListBatchesRequest[] = [];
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
      service(LandingService, {
        listLandings: (request) => {
          this.landingCalls.push(request);
          if (!request.queueOrder) throw new Error("listLandings needs queueOrder");
          if (this.failList) throw this.failList;
          const skip = request.pageToken ? Number(request.pageToken) : 0;
          const size = Math.min(request.pageSize || 100, this.pageCap);
          const page = this.queued.slice(skip, skip + size);
          const next = skip + page.length;
          return create(ListLandingsResponseSchema, {
            landings: page,
            nextPageToken: next < this.queued.length ? String(next) : "",
          });
        },
        listBatches: (request) => {
          this.batchCalls.push(request);
          return create(ListBatchesResponseSchema, {
            batches: this.batches.slice(0, request.pageSize || 100),
          });
        },
      });
      service(ChangeService, {
        listChanges: (request) => {
          this.changeCalls.push(request);
          const terms = [...request.revset.matchAll(/change_id\(([^)]+)\)/g)]
            .map((match) => hexFromEither(match[1] ?? ""))
            .filter((id): id is string => id !== null);
          return create(ListChangesResponseSchema, {
            entries: this.changes
              .filter((change) => terms.includes(change.changeId))
              .map((change) => create(LogEntrySchema, { change })),
          });
        },
      });
    });
    return { transport, label: "test" };
  }
}
