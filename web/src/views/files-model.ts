// The Files page's reads (R3.38): a directory and a file of one revision at
// one point, and a symbol search, with what an unchanged file needs not read
// again. Plain values for the page to render.
import { create } from "@bufbuild/protobuf";
import { client, type Connection } from "../api/connection";
import { reefError } from "../api/errors";
import {
  EntryType,
  FileService,
  type FileEntry,
  type ListFilesResponse,
} from "../gen/reef/api/v1/files_pb";
import {
  SymbolIndexState,
  SymbolIndexStatusSchema,
  SymbolService,
  type SymbolIndexStatus,
  type SymbolOccurrence,
} from "../gen/reef/api/v1/symbols_pb";
import {
  CACHED_FILES,
  MAX_ENTRIES,
  MAX_SHOWN,
  PAGE,
  decode,
  dirOf,
  isDirPath,
  sortEntries,
  type Shown,
} from "./files-logic";
import { filesHref, type FilesParams } from "./files-route";

/** A search's answer, as the pane shows it. */
export type SearchAnswer =
  | { kind: "found"; symbols: SymbolOccurrence[]; truncated: boolean }
  | { kind: "not-indexed"; missing: string }
  | { kind: "disabled" };

/**
 * A cached file's key: the entry's type and blob id. The type is in it
 * because a symlink's target and a regular file's bytes can share a blob id.
 */
function cacheKey(entry: FileEntry): string {
  return `${String(entry.type)}\n${entry.fileId}`;
}

/** The page's cache, kept across scrub steps: files by type and content, one search. */
export class FileCache {
  private readonly files = new Map<string, Shown>();
  search: { key: string; answer: SearchAnswer } | null = null;

  get(entry: FileEntry): Shown | undefined {
    const key = cacheKey(entry);
    const found = this.files.get(key);
    if (found === undefined) return undefined;
    this.files.delete(key);
    this.files.set(key, found);
    return found;
  }

  set(entry: FileEntry, shown: Shown) {
    const key = cacheKey(entry);
    this.files.delete(key);
    this.files.set(key, shown);
    while (this.files.size > CACHED_FILES) {
      const oldest = this.files.keys().next().value;
      if (oldest === undefined) break;
      this.files.delete(oldest);
    }
  }
}

/** One read's answer. */
export interface FilesAnswer {
  /** The revision asked for, `trunk()` when empty. */
  rev: string;
  /** The commit read. */
  commitId: string;
  /** The directory listed. */
  dir: string;
  entries: FileEntry[];
  nextPageToken: string;
  file:
    | { path: string; entry: FileEntry | undefined; shown: Shown }
    | { path: string; missing: true }
    | null;
  search: SearchAnswer | null;
  /** Where to go instead: a file path ending in `/`, or a directory named as a file. */
  redirect?: string;
}

/** A read without a file, for a redirect: the caller navigates and renders nothing. */
function redirectTo(params: FilesParams, path: string): FilesAnswer {
  return {
    rev: params.rev,
    commitId: "",
    dir: dirOf(path),
    entries: [],
    nextPageToken: "",
    file: null,
    search: null,
    redirect: filesHref({ ...params, path, line: "" }),
  };
}

/** Whether an error's `type` metadata names a directory. */
function isDirectory(errorType: string): boolean {
  return errorType.includes("DIRECTORY");
}

export async function readFiles(
  connection: Connection,
  params: FilesParams,
  cache: FileCache,
): Promise<FilesAnswer> {
  const rev = params.rev || "trunk()";
  const dir = dirOf(params.path);
  const file = isDirPath(params.path) ? null : params.path;
  const files = client(connection, FileService);
  let listing: ListFilesResponse;
  try {
    listing = await files.listFiles({
      repo: params.repo,
      revision: rev,
      path: dir,
      atOperation: params.at,
      skipSnapshot: true,
      pageSize: PAGE,
    });
  } catch (thrown: unknown) {
    if (file === null && reefError(thrown).reason === "NOT_A_DIRECTORY") {
      return redirectTo(params, dir);
    }
    throw thrown;
  }
  const commitId = listing.commitId;
  const answer: FilesAnswer = {
    rev,
    commitId,
    dir,
    entries: sortEntries(listing.entries),
    nextPageToken: listing.nextPageToken,
    file: null,
    search: null,
  };
  if (file !== null) {
    const entry = listing.entries.find((candidate) => candidate.path === file);
    if (entry?.type === EntryType.DIRECTORY) return redirectTo(params, `${file}/`);
    const cached = entry?.fileId ? cache.get(entry) : undefined;
    if (entry?.type === EntryType.SUBMODULE) {
      answer.file = { path: file, entry, shown: { kind: "submodule" } };
    } else if (cached) {
      answer.file = { path: file, entry, shown: cached };
    } else if (!entry && listing.nextPageToken === "") {
      answer.file = { path: file, missing: true };
    } else {
      try {
        const response = await files.readFile({
          repo: params.repo,
          revision: commitId,
          path: file,
          atOperation: params.at,
          skipSnapshot: true,
          limit: BigInt(MAX_SHOWN),
        });
        const read = response.entry ?? entry;
        if (!read) throw new Error(`${file} was read without an entry`);
        const shown = decode(read, response.content, response.size);
        answer.file = { path: file, entry: read, shown };
        if (read.fileId && read.type !== EntryType.CONFLICT) cache.set(read, shown);
      } catch (thrown: unknown) {
        const error = reefError(thrown);
        if (error.reason === "PATH_NOT_FOUND") answer.file = { path: file, missing: true };
        else if (error.reason === "NOT_A_FILE" && isDirectory(error.metadata.type ?? "")) {
          return redirectTo(params, `${file}/`);
        } else throw thrown;
      }
    }
  }
  if (params.symbol) {
    const key = `${commitId}\n${params.symbol}`;
    if (cache.search?.key === key) answer.search = cache.search.answer;
    else {
      try {
        const found = await client(connection, SymbolService).searchSymbols({
          repo: params.repo,
          revision: commitId,
          atOperation: params.at,
          skipSnapshot: true,
          query: params.symbol,
          limit: 50,
        });
        const search: SearchAnswer = {
          kind: "found",
          symbols: found.symbols,
          truncated: found.truncated,
        };
        cache.search = { key, answer: search };
        answer.search = search;
      } catch (thrown: unknown) {
        const error = reefError(thrown);
        if (error.reason === "SYMBOLS_DISABLED") answer.search = { kind: "disabled" };
        else if (error.reason === "SYMBOLS_NOT_INDEXED") {
          // Not kept: the read after indexing searches again.
          answer.search = { kind: "not-indexed", missing: error.metadata.missing ?? "" };
        } else throw thrown;
      }
    }
  }
  return answer;
}

/** The next page of the answer's directory, appended, up to `MAX_ENTRIES`. */
export async function moreEntries(
  connection: Connection,
  params: FilesParams,
  answer: FilesAnswer,
): Promise<FilesAnswer> {
  if (!answer.nextPageToken) return answer;
  const listing = await client(connection, FileService).listFiles({
    repo: params.repo,
    revision: answer.rev,
    path: answer.dir,
    atOperation: params.at,
    skipSnapshot: true,
    pageSize: PAGE,
    pageToken: answer.nextPageToken,
  });
  const entries = sortEntries([...answer.entries, ...listing.entries]).slice(0, MAX_ENTRIES);
  return {
    ...answer,
    entries,
    nextPageToken: entries.length >= MAX_ENTRIES ? "" : listing.nextPageToken,
  };
}

/** The daemon's `wait` for one indexing call, which paces the next. */
export const INDEX_POLL_MS = 2_000;
/** A round's most polling before it gives up. */
export const INDEX_GIVE_UP_MS = 120_000;

/** One indexing call: starts or joins the tree's pass, waits up to 2 s. */
export async function indexOnce(
  connection: Connection,
  params: FilesParams,
  commitId: string,
): Promise<SymbolIndexStatus> {
  const response = await client(connection, SymbolService).indexSymbols({
    repo: params.repo,
    revision: commitId,
    atOperation: params.at,
    skipSnapshot: true,
    wait: { seconds: BigInt(INDEX_POLL_MS / 1000), nanos: 0 },
  });
  return response.status ?? create(SymbolIndexStatusSchema, {});
}

/** How a round ended. */
export type IndexEnd = "complete" | "gave-up" | "moved";

/**
 * One indexing round per page ("Indexing on the first search"): a call
 * joins the round running for the same commit, and every call follows the
 * last as soon as it returns, until the tree is complete, the point moved,
 * or two minutes passed.
 */
export class Indexer {
  private round: { commitId: string; done: Promise<IndexEnd> } | null = null;
  private movedTo = "";
  private stopped = false;

  constructor(private readonly now: () => number = Date.now) {}

  /** The page now shows `commitId`: a round for another one stops. */
  moved(commitId: string) {
    this.movedTo = commitId;
  }

  /** The page is gone: the round stops at its next return. */
  stop() {
    this.stopped = true;
  }

  start(
    connection: Connection,
    params: FilesParams,
    commitId: string,
    onStatus: (status: SymbolIndexStatus) => void,
  ): Promise<IndexEnd> {
    if (this.round?.commitId === commitId) return this.round.done;
    this.stopped = false;
    const began = this.now();
    const done = this.run(connection, params, commitId, onStatus, began).finally(() => {
      if (this.round?.commitId === commitId) this.round = null;
    });
    this.round = { commitId, done };
    return done;
  }

  private async run(
    connection: Connection,
    params: FilesParams,
    commitId: string,
    onStatus: (status: SymbolIndexStatus) => void,
    began: number,
  ): Promise<IndexEnd> {
    for (;;) {
      const status = await indexOnce(connection, params, commitId);
      onStatus(status);
      if (status.state === SymbolIndexState.COMPLETE) return "complete";
      if (this.stopped) return "moved";
      if (this.movedTo !== "" && this.movedTo !== commitId) return "moved";
      if (this.now() - began >= INDEX_GIVE_UP_MS) return "gave-up";
    }
  }
}
