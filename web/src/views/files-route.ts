// `/repos/<repo>/files` (R3.38): its parameters and links, apart from
// Files.tsx so other pages link here without loading it.
import { href } from "../ui/router";

export interface FilesParams {
  repo: string;
  /** The revision; empty for `trunk()`. */
  rev: string;
  /** Empty: the root; ending in `/`: that directory; else a file. */
  path: string;
  /** A selected line of the file, from 1. */
  line: string;
  /** An open search. */
  symbol: string;
  /** The point; empty for live. */
  at: string;
}

export function filesParams(repo: string, search: string): FilesParams {
  const query = new URLSearchParams(search);
  return {
    repo,
    rev: query.get("rev") ?? "",
    path: query.get("path") ?? "",
    line: query.get("line") ?? "",
    symbol: query.get("symbol") ?? "",
    at: query.get("at") ?? "",
  };
}

export function filesHref(params: Partial<FilesParams> & { repo: string }): string {
  return href(`/repos/${encodeURIComponent(params.repo)}/files`, {
    rev: params.rev,
    path: params.path,
    line: params.line,
    symbol: params.symbol,
    at: params.at,
  });
}
