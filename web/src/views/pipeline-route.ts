// `/repos/<repo>/landing` (R3.34): its link, apart from Pipeline.tsx so the
// nav links here without importing the page.
import { href } from "../ui/router";

export function pipelineHref(params: { repo: string }): string {
  return href(`/repos/${encodeURIComponent(params.repo)}/landing`);
}
