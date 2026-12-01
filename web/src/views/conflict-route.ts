// `/repos/<repo>/conflicts/<change>` (R3.35): its link, apart from the page so
// the inbox, the smartlog and a workspace link here without importing it.
import { href } from "../ui/router";

/** One change's conflict, by its change id (hex or jj's reverse hex). */
export function conflictHref(params: { repo: string; change: string }): string {
  return href(
    `/repos/${encodeURIComponent(params.repo)}/conflicts/${encodeURIComponent(params.change)}`,
  );
}
