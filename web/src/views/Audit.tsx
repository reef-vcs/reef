// `/repos/<repo>/audit` (R3.37): why a file's lines exist, or which changes
// touched a symbol, with each change's card. Read at the head and re-read
// when a new operation arrives; never at an operation (AT_OPERATION).
import { useEffect, useRef, useState, useSyncExternalStore } from "react";
import type { Connection } from "../api/connection";
import { isSessionInvalid, reefError, type ReefError } from "../api/errors";
import { useAgain } from "../api/streams";
import type { FrameScheduler } from "../live/frame";
import { Paced } from "../live/paced";
import type { Live } from "../live/share";
import type { OperationWindow } from "../log/window";
import { shellQuote } from "../graph/revset";
import { Copy } from "../ui/Copy";
import { useDevMode } from "../ui/dev-mode";
import { ErrorView } from "../ui/ErrorView";
import { shortId } from "../ui/ids";
import { Link, navigate } from "../ui/router";
import { Visible } from "../ui/visible";
import { type AuditAnswer, readLines, readSymbol } from "./audit-model";
import { type AuditParams, auditHref } from "./audit-route";
import { filesHref } from "./files-route";
import { Explanation } from "./Explanation";

function useAudit(
  connection: Connection,
  params: AuditParams,
  cause: string,
  onSessionInvalid: () => void,
) {
  const key = [
    params.path,
    params.lines,
    params.rev,
    params.symbol,
    params.by,
    params.model,
    params.since,
  ].join("\u0000");
  const [answer, setAnswer] = useState<{ key: string; answer: AuditAnswer } | null>(null);
  const [error, setError] = useState<{ key: string; error: ReefError } | null>(null);
  const again = useAgain(connection, error?.key === key ? error.error : null, true);
  // The current params, kept apart from the effect's dependencies: RepoFrame
  // rebuilds the object every render, and a click that only selects a change
  // must not re-annotate the file.
  const latest = useRef({ connection, params, key, onSessionInvalid });
  const alive = useRef(true);
  const paced = useRef<Paced | null>(null);
  useEffect(() => {
    latest.current = { connection, params, key, onSessionInvalid };
  });
  useEffect(() => {
    alive.current = true;
    paced.current = new Paced(async () => {
      const { connection, params, key, onSessionInvalid } = latest.current;
      try {
        const answer = params.symbol
          ? await readSymbol(connection, params)
          : await readLines(connection, params);
        if (alive.current) {
          setError(null);
          setAnswer({ key, answer });
        }
      } catch (thrown: unknown) {
        if (alive.current) {
          const error = reefError(thrown);
          if (isSessionInvalid(error)) onSessionInvalid();
          else setError({ key, error });
        }
      }
      return true;
    });
    return () => {
      alive.current = false;
      paced.current?.stop();
    };
  }, []);
  const asked = useRef({
    key: "",
    cause: "",
    again: -1,
    connection: null as Connection | null,
    onSessionInvalid: null as (() => void) | null,
  });
  useEffect(() => {
    const before = asked.current;
    if (
      before.key === key &&
      before.cause === cause &&
      before.again === again &&
      before.connection === connection &&
      before.onSessionInvalid === onSessionInvalid
    ) {
      return;
    }
    asked.current = { key, cause, again, connection, onSessionInvalid };
    const current = latest.current.params;
    if (!current.path && !current.symbol) return;
    paced.current?.request();
  }, [connection, key, cause, again, onSessionInvalid]);
  return {
    answer: answer?.key === key ? answer.answer : null,
    error: error?.key === key ? error.error : null,
  };
}

function Form({ params }: { params: AuditParams }) {
  const [path, setPath] = useState(params.path);
  const [lines, setLines] = useState(params.lines);
  const [rev, setRev] = useState(params.rev);
  const [symbol, setSymbol] = useState(params.symbol);
  return (
    <form
      className="audit-form"
      onSubmit={(event) => {
        event.preventDefault();
        navigate(
          auditHref({
            repo: params.repo,
            path: symbol ? "" : path,
            lines: symbol ? "" : lines,
            rev: symbol ? "" : rev,
            symbol,
          }),
        );
      }}
    >
      <label>
        File
        <input
          value={path}
          onChange={(event) => {
            setPath(event.target.value);
          }}
        />
      </label>
      <label>
        Lines
        <input
          value={lines}
          placeholder="N or N-M"
          onChange={(event) => {
            setLines(event.target.value);
          }}
        />
      </label>
      <label>
        Revision
        <input
          value={rev}
          placeholder="@ in a workspace, else trunk()"
          onChange={(event) => {
            setRev(event.target.value);
          }}
        />
      </label>
      <label>
        Symbol
        <input
          value={symbol}
          onChange={(event) => {
            setSymbol(event.target.value);
          }}
        />
      </label>
      <button type="submit">Explain</button>
    </form>
  );
}

export function Audit({
  connection,
  onSessionInvalid,
  window: win,
  params,
}: {
  connection: Connection;
  live: Live;
  frame: FrameScheduler;
  onSessionInvalid: () => void;
  window: OperationWindow;
  params: AuditParams;
}) {
  const snapshot = useSyncExternalStore(win.subscribe, win.getSnapshot);
  const cause = snapshot.records?.[0]?.id ?? "";
  const { answer, error } = useAudit(connection, params, cause, onSessionInvalid);
  const dev = useDevMode();
  const selected =
    answer?.kind === "lines" ? params.change || answer.lines.changes[0]?.changeId : "";
  const change =
    answer?.kind === "lines"
      ? answer.lines.changes.find((candidate) => candidate.changeId === selected)
      : undefined;
  const command = (() => {
    const parts = ["reef explain"];
    if (params.symbol) {
      parts.push("--symbol", shellQuote(params.symbol));
      if (params.by) parts.push("--by", shellQuote(params.by));
      if (params.model) parts.push("--model", shellQuote(params.model));
      if (params.since) parts.push("--since", shellQuote(params.since));
    } else {
      parts.push(shellQuote(params.path));
      if (params.lines) parts.push("--lines", shellQuote(params.lines));
      if (params.rev) parts.push("-r", shellQuote(params.rev));
    }
    parts.push("--repo", shellQuote(params.repo));
    return parts.join(" ");
  })();
  const lastLine = answer?.kind === "lines" ? answer.lines.spans.at(-1)?.endLine : undefined;
  return (
    <section className="audit">
      <Form params={params} />
      {params.path && (
        <p className="audit-browse">
          <Link to={filesHref({ repo: params.repo, path: params.path, rev: params.rev })}>
            Browse
          </Link>
        </p>
      )}
      {error && <ErrorView error={error} />}
      {!answer && !error && <p className="secondary">Reading.</p>}
      {answer?.kind === "lines" && (
        <>
          <div className="audit-lines">
            <table aria-label="Lines">
              <thead>
                <tr>
                  <th>Line</th>
                  <th>Text</th>
                  <th>Change</th>
                </tr>
              </thead>
              <tbody>
                {answer.lines.spans.map((span) => {
                  const row = answer.lines.changes.find(
                    (candidate) => candidate.changeId === span.changeId,
                  );
                  return (
                    <tr
                      key={`${String(span.startLine)}-${span.changeId}`}
                      aria-selected={span.changeId === change?.changeId}
                      tabIndex={0}
                      onClick={() => {
                        navigate(auditHref({ ...params, change: span.changeId }), {
                          replace: true,
                        });
                      }}
                    >
                      <td className="mono">
                        {span.endLine > span.startLine
                          ? `${String(span.startLine)}-${String(span.endLine)}`
                          : String(span.startLine)}
                      </td>
                      <td>
                        <pre className="mono">
                          <Visible text={span.text} />
                        </pre>
                      </td>
                      <td>
                        <span className="mono">{shortId(span.changeId)}</span> {row?.subject ?? ""}
                      </td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
            {answer.lines.spansTruncated && lastLine !== undefined && (
              <p className="secondary">
                More lines: narrow the range.{" "}
                <Link
                  to={auditHref({
                    ...params,
                    lines: String(lastLine + 1),
                    change: "",
                  })}
                >
                  From line {String(lastLine + 1)}
                </Link>
              </p>
            )}
          </div>
          <div className="detail-pane">
            {change ? (
              <Explanation repo={params.repo} explanation={change} />
            ) : (
              <p className="secondary">Select a line's change.</p>
            )}
          </div>
        </>
      )}
      {answer?.kind === "symbol" && (
        <div className="audit-symbol">
          {answer.changes.length === 0 && <p className="secondary">No change touched it.</p>}
          {answer.changes.map((explained) => {
            const history = answer.history.find(
              (candidate) => candidate.changeId === explained.changeId,
            );
            return (
              <details key={explained.changeId} open={explained.changeId === params.change}>
                <summary>
                  <span className="mono">{shortId(explained.changeId)}</span>{" "}
                  {explained.subject || "(no subject)"}
                </summary>
                {history && history.touches.length > 0 && (
                  <p className="secondary">
                    {history.touches.map((touch) => `${touch.change} ${touch.symbol}`).join(", ")}
                  </p>
                )}
                <Explanation repo={params.repo} explanation={explained} />
              </details>
            );
          })}
        </div>
      )}
      {dev && (
        <p className="command">
          <code>{command}</code> <Copy text={command} />
        </p>
      )}
    </section>
  );
}
