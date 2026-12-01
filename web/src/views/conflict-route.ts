import { href } from "../ui/router";

/** The repository's open conflicts, the resolver queue first. */
export function conflictsHref(params: { repo: string }): string {
  return href(`/repos/${encodeURIComponent(params.repo)}/conflicts`);
}

/** One change's conflict, by its change id (hex or jj's reverse hex). */
export function conflictHref(params: { repo: string; change: string }): string {
  return href(
    `/repos/${encodeURIComponent(params.repo)}/conflicts/${encodeURIComponent(params.change)}`,
  );
}
