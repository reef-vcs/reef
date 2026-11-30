// `/repos/<repo>/audit` (R3.37): its parameters and links, apart from
// Audit.tsx so other pages link here without loading it. R3.38's file
// browser links each file here.
import { href } from "../ui/router";

export interface AuditParams {
  repo: string;
  /** The file, repository-relative. */
  path: string;
  /** `N` or `N-M`, 1-based. */
  lines: string;
  /** The revision; empty for the page's default. */
  rev: string;
  /** A symbol, for symbol mode. */
  symbol: string;
  /** Only changes this agent wrote. */
  by: string;
  /** Only changes whose provenance declared this model. */
  model: string;
  /** Only changes written since then. */
  since: string;
  /** The selected change. */
  change: string;
}

export function auditParams(repo: string, search: string): AuditParams {
  const query = new URLSearchParams(search);
  return {
    repo,
    path: query.get("path") ?? "",
    lines: query.get("lines") ?? "",
    rev: query.get("rev") ?? "",
    symbol: query.get("symbol") ?? "",
    by: query.get("by") ?? "",
    model: query.get("model") ?? "",
    since: query.get("since") ?? "",
    change: query.get("change") ?? "",
  };
}

export function auditHref(params: Partial<AuditParams> & { repo: string }): string {
  return href(`/repos/${encodeURIComponent(params.repo)}/audit`, {
    path: params.path,
    lines: params.lines,
    rev: params.rev,
    symbol: params.symbol,
    by: params.by,
    model: params.model,
    since: params.since,
    change: params.change,
  });
}
