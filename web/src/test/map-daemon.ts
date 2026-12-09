// An in-memory daemon for the Map page's tests (Connect's router transport):
// the workspace map the test sets, the focus's tree, and a record of every
// request.
import { create, type MessageInitShape } from "@bufbuild/protobuf";
import { Code, createRouterTransport } from "@connectrpc/connect";
import type { Connection } from "../api/connection";
import {
  EntryType,
  FileEntrySchema,
  FileService,
  ListFilesResponseSchema,
  type FileEntry,
  type ListFilesRequest,
} from "../gen/reef/api/v1/files_pb";
import {
  GetRepositoryResponseSchema,
  RepositorySchema,
  RepositoryService,
  type GetRepositoryRequest,
} from "../gen/reef/api/v1/repositories_pb";
import { timestampFromMs } from "@bufbuild/protobuf/wkt";
import {
  GetWorkspaceMapResponseSchema,
  MapAreaSchema,
  MappedWorkspaceSchema,
  OverlapSchema,
  WorkspaceService,
  type GetWorkspaceMapRequest,
  type MapArea,
  type MappedWorkspace,
  type Overlap,
} from "../gen/reef/api/v1/workspaces_pb";
import { daemonError } from "./fakes";
import type { FakeTree } from "./smartlog-daemon";

export const REPO = "a3dda866c7e8f343";
export const TRUNK = "c".repeat(32);
/** The fixture's time, for what a workspace was written. */
export const T = Date.UTC(2026, 11, 1, 12, 0, 0);

/** An area of a change: a file, or a directory ending in `/` holding `files` of them. */
export function mapArea(path: string, files = 1): MapArea {
  return create(MapAreaSchema, { path, files });
}

/** A workspace on the map, as `GetWorkspaceMap` lists one. */
export function mapped(
  id: string,
  init: MessageInitShape<typeof MappedWorkspaceSchema> = {},
): MappedWorkspace {
  return create(MappedWorkspaceSchema, {
    workspaceId: id,
    owner: "ann@host",
    purpose: "fix the parser",
    changeId: `${id.slice(0, 8)}${"0".repeat(24)}`,
    commitId: `${id.slice(0, 8)}${"c".repeat(32)}`,
    writtenAt: timestampFromMs(T),
    ...init,
  });
}

/** An overlap of another workspace, active unless told otherwise. */
export function overlapOf(
  other: string,
  paths: string[],
  init: { active?: boolean; pathCount?: number } = {},
): Overlap {
  return create(OverlapSchema, {
    changeId: `${other.slice(0, 8)}${"0".repeat(24)}`,
    workspaceId: other,
    owner: "bob@host",
    active: init.active ?? true,
    paths,
    pathCount: init.pathCount ?? paths.length,
  });
}

export class FakeMapDaemon {
  /** What `GetWorkspaceMap` answers; the test may set any field. */
  map: MessageInitShape<typeof GetWorkspaceMapResponseSchema> = {
    repoId: REPO,
    atOperation: "op-1",
    trunkCommitId: TRUNK,
    path: "",
  };
  /** The tree `ListFiles` answers from, as `FakeRepoDaemon`'s. */
  tree: FakeTree = {};
  failMap: Error | undefined;
  failFiles: Error | undefined;
  failRepository: Error | undefined;
  /** Holds each `GetWorkspaceMap` answer until it resolves. */
  holdMap: Promise<void> | undefined;
  readonly mapCalls: GetWorkspaceMapRequest[] = [];
  readonly fileCalls: ListFilesRequest[] = [];
  readonly repositoryCalls: GetRepositoryRequest[] = [];

  /** The focus's entries: its directories by path, and files by path. */
  private children(dir: string) {
    const prefix = dir === "" ? "" : `${dir}/`;
    const found: FileEntry[] = [];
    for (const [path, info] of Object.entries(this.tree)) {
      if (!path.startsWith(prefix) || path === prefix) continue;
      const rest = path.slice(prefix.length);
      if (rest === "") continue;
      const isDir = path.endsWith("/");
      if (!isDir && rest.includes("/")) continue;
      if (isDir && rest.slice(0, -1).includes("/")) continue;
      found.push(
        create(FileEntrySchema, {
          path: path.replace(/\/$/, ""),
          type: isDir ? EntryType.DIRECTORY : EntryType.FILE,
          fileId: isDir ? "" : (info.fileId ?? path),
        }),
      );
    }
    return found.sort((a, b) => (a.path < b.path ? -1 : a.path > b.path ? 1 : 0));
  }

  connection(): Connection {
    const transport = createRouterTransport(({ service }) => {
      service(RepositoryService, {
        getRepository: (request) => {
          this.repositoryCalls.push(request);
          if (this.failRepository) throw this.failRepository;
          return create(GetRepositoryResponseSchema, {
            repository: create(RepositorySchema, { id: REPO, root: "/src/reef" }),
          });
        },
      });
      service(WorkspaceService, {
        getWorkspaceMap: async (request) => {
          this.mapCalls.push(request);
          await this.holdMap;
          if (this.failMap) throw this.failMap;
          return create(GetWorkspaceMapResponseSchema, this.map);
        },
      });
      service(FileService, {
        listFiles: (request) => {
          this.fileCalls.push(request);
          if (this.failFiles) throw this.failFiles;
          const entries = this.children(request.path);
          if (request.path !== "" && entries.length === 0 && !this.tree[`${request.path}/`]) {
            throw daemonError(
              Code.NotFound,
              { reason: "PATH_NOT_FOUND", metadata: { path: request.path } },
              `${request.path} names nothing at trunk`,
            );
          }
          return Promise.resolve(
            create(ListFilesResponseSchema, {
              entries,
              commitId: request.revision,
              atOperation: request.atOperation,
            }),
          );
        },
      });
    });
    return { transport, label: "test" };
  }
}
