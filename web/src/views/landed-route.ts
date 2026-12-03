// `/repos/<repo>/landed` (R3.47): its parameters and links, apart from
// Landed.tsx so the switch and the feed link here without loading it.
import { hexFromEither } from "../ui/ids";
import { href } from "../ui/router";

export interface LandedParams {
  repo: string;
  /** A destination bookmark; empty for the trunk. */
  dest: string;
  /** A selected change, in hex; empty for none. */
  change: string;
  /** An operation: the history as of then; empty for live. */
  at: string;
}

export function landedParams(repo: string, search: string): LandedParams {
  const query = new URLSearchParams(search);
  return {
    repo,
    dest: query.get("dest") ?? "",
    change: hexFromEither(query.get("change") ?? "") ?? "",
    at: query.get("at") ?? "",
  };
}

export function landedHref(params: Partial<LandedParams> & { repo: string }): string {
  return href(`/repos/${encodeURIComponent(params.repo)}/landed`, {
    dest: params.dest,
    change: params.change,
    at: params.at,
  });
}
