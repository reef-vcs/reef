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
import {
  GetWorkspaceMapResponseSchema,
  WorkspaceService,
  type GetWorkspaceMapRequest,
} from "../gen/reef/api/v1/workspaces_pb";
import { daemonError } from "./fakes";
import type { FakeTree } from "./smartlog-daemon";

export const REPO = "a3dda866c7e8f343";
export const TRUNK = "c".repeat(32);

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
