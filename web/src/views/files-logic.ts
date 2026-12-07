// The Files page's pure parts (R3.38): paths, entry order, and what a
// file's bytes show.
import { EntryType, type FileEntry } from "../gen/reef/api/v1/files_pb";

/** Entries in one `ListFiles` page. */
export const PAGE = 1000;
/** Entries the page holds, across pages. */
export const MAX_ENTRIES = 5000;
/** Bytes of a file the page asks for and shows. */
export const MAX_SHOWN = 256 * 1024;
/** Bytes checked for a NUL to call a file binary, as the symbol index does. */
export const BINARY_PROBE = 8000;
/** Files kept by `file_id`. */
export const CACHED_FILES = 16;

/** Whether `path` names a directory: the root, or anything ending in `/`. */
export function isDirPath(path: string): boolean {
  return path === "" || path.endsWith("/");
}

/** The directory to list for `path`, without a trailing slash. */
export function dirOf(path: string): string {
  if (path === "") return "";
  if (path.endsWith("/")) return path.slice(0, -1);
  const slash = path.lastIndexOf("/");
  return slash < 0 ? "" : path.slice(0, slash);
}

/** The last component of `path`. */
export function nameOf(path: string): string {
  const trimmed = path.endsWith("/") ? path.slice(0, -1) : path;
  return trimmed.slice(trimmed.lastIndexOf("/") + 1);
}

/** Each directory of `path`, with the `path` value that opens it. */
export function crumbs(path: string): { name: string; path: string }[] {
  const trimmed = path.endsWith("/") ? path.slice(0, -1) : path;
  if (!trimmed) return [];
  const names = trimmed.split("/");
  if (!path.endsWith("/")) names.pop();
  const found: { name: string; path: string }[] = [];
  let prefix = "";
  for (const name of names) {
    prefix = `${prefix}${name}/`;
    found.push({ name, path: prefix });
  }
  return found;
}

/** The entries with directories first, otherwise in the daemon's order. */
export function sortEntries(entries: FileEntry[]): FileEntry[] {
  const rank = (entry: FileEntry) => (entry.type === EntryType.DIRECTORY ? 0 : 1);
  return [...entries].sort((a, b) => rank(a) - rank(b));
}

/** What a file of one revision shows. */
export type Shown =
  | { kind: "text"; lines: string[]; cut: boolean; size: bigint }
  | { kind: "binary"; size: bigint }
  | { kind: "symlink"; target: string }
  | { kind: "submodule" };

function textOf(bytes: Uint8Array): string {
  return new TextDecoder("utf-8").decode(bytes);
}

/** A file's first bytes as the page draws them: text, binary, or a link's target. */
export function decode(entry: FileEntry, content: Uint8Array, size: bigint): Shown {
  if (entry.type === EntryType.SYMLINK) return { kind: "symlink", target: textOf(content) };
  if (content.subarray(0, BINARY_PROBE).includes(0)) return { kind: "binary", size };
  const cut = size > BigInt(content.length);
  let text = textOf(content);
  if (cut) {
    const end = text.lastIndexOf("\n");
    text = end < 0 ? text : text.slice(0, end + 1);
  }
  const lines = text.split("\n");
  if (lines.at(-1) === "") lines.pop();
  return {
    kind: "text",
    lines: lines.map((line) => (line.endsWith("\r") ? line.slice(0, -1) : line)),
    cut,
    size,
  };
}
