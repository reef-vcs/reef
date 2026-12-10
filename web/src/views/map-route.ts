// `/repos/<repo>/map` (R3.36): its parameters and links, apart from
// WorkspaceMap.tsx so other pages link here without loading it.
import { href } from "../ui/router";

export interface MapParams {
  repo: string;
  /** The focus: empty for the root, else a directory ending in `/`. */
  path: string;
  /** The selected row: a file, or a directory ending in `/`. */
  sel: string;
}

export function mapParams(repo: string, search: string): MapParams {
  const query = new URLSearchParams(search);
  const path = (query.get("path") ?? "").replace(/^\/+/, "");
  return {
    repo,
    path: path === "" || path.endsWith("/") ? path : `${path}/`,
    sel: query.get("sel") ?? "",
  };
}

export function mapHref(params: Partial<MapParams> & { repo: string }): string {
  return href(`/repos/${encodeURIComponent(params.repo)}/map`, {
    path: params.path,
    sel: params.sel,
  });
}
