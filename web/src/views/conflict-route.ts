import { href } from "../ui/router";

/** One change's conflict, by its change id (hex or jj's reverse hex). */
export function conflictHref(params: { repo: string; change: string }): string {
  return href(
    `/repos/${encodeURIComponent(params.repo)}/conflicts/${encodeURIComponent(params.change)}`,
  );
}
