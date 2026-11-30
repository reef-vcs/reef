// The Audit page's reads (R3.37): a file's lines and their changes, or the
// changes that touched a symbol. Plain objects for the page to render.
import { timestampFromDate } from "@bufbuild/protobuf/wkt";
import { client, type Connection } from "../api/connection";
import {
  type ChangeExplanation,
  HistoryService,
  type ExplainLinesResponse,
  type HistoryChange,
} from "../gen/reef/api/v1/history_pb";
import type { AuditParams } from "./audit-route";

/** A file's lines, or the changes that touched a symbol. */
export type AuditAnswer =
  | { kind: "lines"; lines: ExplainLinesResponse }
  | { kind: "symbol"; changes: ChangeExplanation[]; history: HistoryChange[] };

/** `N` or `N-M`, 1-based; both 0 for the whole file. */
export function parseLines(text: string): { start: number; end: number } {
  const trimmed = text.trim();
  if (!trimmed) return { start: 0, end: 0 };
  const match = /^(\d+)(?:-(\d+))?$/.exec(trimmed);
  if (!match) throw new Error(`--lines ${trimmed}: give N or N-M, 1-based`);
  const start = Number(match[1]);
  const end = match[2] === undefined ? start : Number(match[2]);
  if (start === 0 || end < start) throw new Error(`--lines ${trimmed}: give N or N-M, 1-based`);
  return { start, end };
}

function sinceTimestamp(text: string) {
  if (!text.trim()) return undefined;
  const at = new Date(text);
  if (Number.isNaN(at.getTime())) throw new Error(`--since ${text}: give an RFC 3339 time`);
  return timestampFromDate(at);
}

export async function readLines(connection: Connection, params: AuditParams): Promise<AuditAnswer> {
  const { start, end } = parseLines(params.lines);
  const lines = await client(connection, HistoryService).explainLines({
    repo: params.repo,
    revision: params.rev || "trunk()",
    path: params.path,
    startLine: start,
    endLine: end,
    includeText: true,
  });
  return { kind: "lines", lines };
}

export async function readSymbol(
  connection: Connection,
  params: AuditParams,
): Promise<AuditAnswer> {
  const history = await client(connection, HistoryService).queryChanges({
    repo: params.repo,
    symbols: [params.symbol],
    agents: params.by ? [params.by] : [],
    models: params.model ? [params.model] : [],
    since: sinceTimestamp(params.since),
    pageSize: 50,
  });
  const ids = history.changes.map((change) => change.changeId);
  const changes =
    ids.length === 0
      ? []
      : (
          await client(connection, HistoryService).explainChanges({
            repo: params.repo,
            changeIds: ids,
          })
        ).changes;
  return { kind: "symbol", changes, history: history.changes };
}
