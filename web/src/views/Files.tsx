// `/repos/<repo>/files` (R3.38): a revision's tree at the header scrubber's
// operation, a file as text, the symbols found in it, and its Audit page.
// Every read passes `at`, so the listing, the file and the search describe
// one view; live, it reads again on each new operation as the Audit page does.
import { useEffect, useRef, useState, useSyncExternalStore } from "react";
import { type Connection } from "../api/connection";
import { isSessionInvalid, reefError, type ReefError } from "../api/errors";
import { useAgain } from "../api/streams";
import { EntryType, type FileEntry } from "../gen/reef/api/v1/files_pb";
import { SymbolKind, type SymbolIndexStatus } from "../gen/reef/api/v1/symbols_pb";
import { shellQuote } from "../graph/revset";
import { Paced } from "../live/paced";
import type { FrameScheduler } from "../live/frame";
import type { Live } from "../live/share";
import type { OperationWindow } from "../log/window";
import { AtBanner } from "../ui/AtBanner";
import { Copy } from "../ui/Copy";
import { useDevMode } from "../ui/dev-mode";
import { ErrorView } from "../ui/ErrorView";
import { shortId } from "../ui/ids";
import { Link, navigate } from "../ui/router";
import { Visible, hasHidden } from "../ui/visible";
import { auditHref } from "./audit-route";
import { crumbs, isDirPath, nameOf } from "./files-logic";
import { FileCache, Indexer, moreEntries, readFiles, type FilesAnswer } from "./files-model";
import { filesHref, type FilesParams } from "./files-route";
import { mapHref } from "./map-route";

const KIND_WORDS: Partial<Record<SymbolKind, string>> = {
  [SymbolKind.MODULE]: "module",
  [SymbolKind.CLASS]: "class",
  [SymbolKind.STRUCT]: "struct",
  [SymbolKind.INTERFACE]: "interface",
  [SymbolKind.ENUM]: "enum",
  [SymbolKind.TYPE]: "type",
  [SymbolKind.FUNCTION]: "function",
  [SymbolKind.METHOD]: "method",
  [SymbolKind.FIELD]: "field",
  [SymbolKind.VARIABLE]: "variable",
  [SymbolKind.CONSTANT]: "constant",
  [SymbolKind.MACRO]: "macro",
};

function useFiles(
  connection: Connection,
  params: FilesParams,
  cause: string,
  onSessionInvalid: (error: ReefError) => void,
) {
  // The line is not part of it: selecting one reads nothing.
  const key = [params.rev, params.path, params.symbol, params.at].join("\u0000");
  const cache = useRef(new FileCache());
  const [answer, setAnswer] = useState<{ key: string; answer: FilesAnswer } | null>(null);
  const [error, setError] = useState<{ key: string; error: ReefError } | null>(null);
  const retried = useAgain(connection, error?.key === key ? error.error : null, true);
  const latest = useRef({ connection, params, onSessionInvalid, key });
  const alive = useRef(true);
  const paced = useRef<Paced | null>(null);
  useEffect(() => {
    latest.current = { connection, params, onSessionInvalid, key };
  });
  useEffect(() => {
    alive.current = true;
    paced.current = new Paced(async () => {
      const { connection, params, onSessionInvalid, key } = latest.current;
      try {
        const found = await readFiles(connection, params, cache.current);
        if (!alive.current) return true;
        if (found.redirect) {
          navigate(found.redirect, { replace: true });
          return true;
        }
        setError(null);
        setAnswer({ key, answer: found });
      } catch (thrown: unknown) {
        if (!alive.current) return true;
        const error = reefError(thrown);
        if (isSessionInvalid(error)) onSessionInvalid(error);
        else setError({ key, error });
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
    retried: -1,
    connection: null as Connection | null,
    onSessionInvalid: null as ((error: ReefError) => void) | null,
  });
  useEffect(() => {
    const before = asked.current;
    if (
      before.key === key &&
      before.cause === cause &&
      before.retried === retried &&
      before.connection === connection &&
      before.onSessionInvalid === onSessionInvalid
    ) {
      return;
    }
    asked.current = { key, cause, retried, connection, onSessionInvalid };
    paced.current?.request();
  }, [connection, key, cause, retried, onSessionInvalid]);
  // Stable, so an effect may hold it without asking again on every render.
  const [again] = useState(() => () => paced.current?.request());
  const [more] = useState(() => async (current: FilesAnswer) => {
    // The point and the answer this asks from, kept: a scrub or a live
    // operation may install another listing before this one answers.
    const { connection, params, key } = latest.current;
    const added = await moreEntries(connection, params, current);
    if (!alive.current) return;
    setAnswer((prev) =>
      prev?.key === key && prev.answer === current ? { key, answer: added } : prev,
    );
  });
  return {
    answer: answer?.key === key ? answer.answer : null,
    error: error?.key === key ? error.error : null,
    again,
    more,
  };
}

/**
 * The page's inputs. Each input is keyed by its own parameter, so a Clear, a
 * link or Back shows what the URL reads and keeps a draft in the other field
 * and its focus.
 */
function Form({ params }: { params: FilesParams }) {
  return (
    <form
      className="files-form"
      onSubmit={(event) => {
        event.preventDefault();
        const field = new FormData(event.currentTarget);
        navigate(
          filesHref({
            ...params,
            rev: textOf(field, "rev"),
            symbol: textOf(field, "symbol"),
          }),
        );
      }}
    >
      <label>
        Revision
        <input
          key={params.rev}
          name="rev"
          defaultValue={params.rev}
          placeholder="trunk() by default"
        />
      </label>
      <label>
        Find symbol
        <input key={params.symbol} name="symbol" defaultValue={params.symbol} />
      </label>
      <button type="submit">Browse</button>
    </form>
  );
}

/** A form field's text, empty when it names nothing. */
function textOf(field: FormData, name: string): string {
  const value = field.get(name);
  return typeof value === "string" ? value : "";
}

/** A file's size in bytes. */
function sizeOf(size: bigint): string {
  return `${String(size)} bytes`;
}

function badges(entry: FileEntry | undefined): string[] {
  const found: string[] = [];
  if (entry?.type === EntryType.EXECUTABLE) found.push("executable");
  if (entry?.type === EntryType.CONFLICT) found.push("conflicted");
  return found;
}

const ENTRY_BADGES: Partial<Record<EntryType, string>> = {
  [EntryType.SYMLINK]: "symlink",
  [EntryType.SUBMODULE]: "submodule",
  [EntryType.EXECUTABLE]: "executable",
  [EntryType.CONFLICT]: "conflicted",
};

function Listing({
  params,
  answer,
  onMore,
}: {
  params: FilesParams;
  answer: FilesAnswer;
  onMore: () => Promise<void>;
}) {
  const [error, setError] = useState<ReefError | null>(null);
  return (
    <div className="files-list">
      <h3 className="mono">
        <Visible text={answer.dir ? `${answer.dir}/` : "/"} />
      </h3>
      {error && <ErrorView error={error} />}
      {answer.entries.length === 0 && !error && <p className="secondary">Nothing here.</p>}
      <ul className="files-entries">
        {answer.entries.map((entry) => {
          const directory = entry.type === EntryType.DIRECTORY;
          const badge = ENTRY_BADGES[entry.type];
          return (
            <li key={entry.path}>
              <Link
                className="mono"
                to={filesHref({
                  ...params,
                  path: directory ? `${entry.path}/` : entry.path,
                  line: "",
                })}
              >
                <Visible text={directory ? `${nameOf(entry.path)}/` : nameOf(entry.path)} />
              </Link>
              {badge && <span className="secondary"> {badge}</span>}
            </li>
          );
        })}
      </ul>
      {answer.nextPageToken && (
        <button
          type="button"
          onClick={() => {
            setError(null);
            onMore().catch((thrown: unknown) => {
              setError(reefError(thrown));
            });
          }}
        >
          Show more
        </button>
      )}
    </div>
  );
}

function FilePane({ params, answer }: { params: FilesParams; answer: FilesAnswer }) {
  const dev = useDevMode();
  const file = answer.file;
  const selected = useRef<HTMLTableRowElement | null>(null);
  useEffect(() => {
    selected.current?.scrollIntoView({ block: "center" });
  }, [params.path, params.line, answer.commitId]);
  if (!file) return null;
  if ("missing" in file) {
    return (
      <div className="files-file">
        <p className="secondary">
          <span className="mono">
            <Visible text={file.path} />
          </span>{" "}
          is not in{" "}
          <span className="mono">
            <Visible text={answer.rev} />
          </span>{" "}
          at this point.
        </p>
      </div>
    );
  }
  const shown = file.shown;
  const command = `reef file read ${shellQuote(file.path)} -r ${shellQuote(answer.commitId)} --repo ${shellQuote(params.repo)}${params.at ? ` --at-op ${shellQuote(params.at)}` : ""}`;
  return (
    <div className="files-file">
      <h3 className="mono">
        <Visible text={file.path} />
      </h3>
      <p className="secondary">
        {shown.kind === "text" && sizeOf(shown.size)}
        {shown.kind === "binary" && `Binary file, ${sizeOf(shown.size)}`}
        {badges(file.entry).map((badge) => (
          <span key={badge} className="label">
            {" "}
            {badge}
          </span>
        ))}{" "}
        <Link
          to={auditHref({
            repo: params.repo,
            path: file.path,
            lines: params.line,
            rev: answer.commitId,
          })}
        >
          Audit
        </Link>
      </p>
      {shown.kind === "symlink" && (
        <p>
          Symlink to{" "}
          <span className="mono">
            <Visible text={shown.target} />
          </span>
        </p>
      )}
      {shown.kind === "submodule" && (
        <p>
          Submodule at <span className="mono">{file.entry?.fileId ?? ""}</span>
        </p>
      )}
      {shown.kind === "binary" && <p className="secondary">Nothing is drawn.</p>}
      {shown.kind === "text" && shown.cut && (
        <p className="notice">Showing the first 256 KiB of {sizeOf(shown.size)}.</p>
      )}
      {shown.kind === "text" && (
        <div className="files-code">
          <table aria-label="File">
            <tbody>
              {shown.lines.map((text, index) => {
                const number = index + 1;
                const line = String(number);
                const hidden = hasHidden(text);
                return (
                  <tr
                    key={line}
                    aria-selected={line === params.line ? true : undefined}
                    className={hidden ? "has-hidden" : undefined}
                    ref={line === params.line ? selected : undefined}
                  >
                    <td
                      className="lineno"
                      title={
                        hidden ? "This line has characters that are not drawn as text" : undefined
                      }
                    >
                      <Link to={filesHref({ ...params, line })} replace>
                        {line}
                      </Link>
                    </td>
                    <td className="code">
                      <Visible text={text} />
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      )}
      {dev && (
        <p className="command">
          <code>
            <Visible text={command} />
          </code>{" "}
          <Copy text={command} />
        </p>
      )}
    </div>
  );
}

export function Files({
  connection,
  onSessionInvalid,
  window: win,
  params,
}: {
  connection: Connection;
  live: Live;
  frame: FrameScheduler;
  onSessionInvalid: (error: ReefError) => void;
  window: OperationWindow;
  params: FilesParams;
}) {
  const snapshot = useSyncExternalStore(win.subscribe, win.getSnapshot);
  const cause = params.at ? "" : (snapshot.records?.[0]?.id ?? "");
  const { answer, error, again, more } = useFiles(connection, params, cause, onSessionInvalid);
  const dev = useDevMode();
  const indexer = useRef<Indexer | null>(null);
  const alive = useRef(true);
  const [indexing, setIndexing] = useState<{
    commitId: string;
    status: SymbolIndexStatus | null;
  } | null>(null);
  const [indexError, setIndexError] = useState<{ commitId: string; error: ReefError } | null>(null);
  const [gaveUp, setGaveUp] = useState("");
  const [attempt, setAttempt] = useState(0);
  const latest = useRef({ connection, params, onSessionInvalid });
  useEffect(() => {
    latest.current = { connection, params, onSessionInvalid };
  });
  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
      indexer.current?.stop();
    };
  }, []);
  const commitId = answer?.commitId ?? "";
  const search = answer?.search?.kind ?? "";
  useEffect(() => {
    if (!commitId) return;
    const index = (indexer.current ??= new Indexer());
    index.moved(commitId);
    if (search !== "not-indexed") return;
    const { connection, params } = latest.current;
    index
      .start(connection, params, commitId, (status) => {
        if (alive.current) setIndexing({ commitId, status });
      })
      .then(
        (end) => {
          if (!alive.current) return;
          setIndexing(null);
          if (end === "complete") again();
          else if (end === "gave-up") setGaveUp(commitId);
        },
        (thrown: unknown) => {
          if (!alive.current) return;
          setIndexing(null);
          const error = reefError(thrown);
          if (isSessionInvalid(error)) latest.current.onSessionInvalid(error);
          else setIndexError({ commitId, error });
        },
      );
  }, [commitId, search, attempt, again]);
  function searchAgain() {
    setGaveUp("");
    setIndexError(null);
    setAttempt((count) => count + 1);
    again();
  }
  const command = answer
    ? isDirPath(params.path)
      ? `reef file list ${shellQuote(answer.dir)} -r ${shellQuote(answer.rev)} --repo ${shellQuote(params.repo)}${params.at ? ` --at-op ${shellQuote(params.at)}` : ""}`
      : `reef file read ${shellQuote(params.path)} -r ${shellQuote(answer.commitId)} --repo ${shellQuote(params.repo)}${params.at ? ` --at-op ${shellQuote(params.at)}` : ""}`
    : "";
  const searchCommand =
    params.symbol && answer
      ? `reef symbols search ${shellQuote(params.symbol)} -r ${shellQuote(answer.commitId)} --repo ${shellQuote(params.repo)}${params.at ? ` --at-op ${shellQuote(params.at)}` : ""}`
      : "";
  const searching = answer !== null && params.symbol !== "";
  return (
    <section className="files">
      {params.at && (
        <AtBanner
          repo={params.repo}
          operation={undefined}
          at={params.at}
          live={filesHref({ ...params, at: "" })}
        />
      )}
      {error && (
        <>
          {params.at && error.reason === "REVISION_NOT_FOUND" && (
            <p className="secondary">
              <span className="mono">
                <Visible text={params.rev || "trunk()"} />
              </span>{" "}
              names no commit at this point.
            </p>
          )}
          <ErrorView error={error} />
        </>
      )}
      <Form params={params} />
      {!answer && !error && <p className="secondary">Reading the tree.</p>}
      {answer && (
        <>
          <p className="files-revision secondary">
            Revision{" "}
            <span className="mono">
              <Visible text={answer.rev} />
            </span>{" "}
            at <span className="mono">{shortId(answer.commitId)}</span>
          </p>
          <div className="files-crumbs-row">
            <nav className="files-crumbs" aria-label="Path">
              <Link to={filesHref({ ...params, path: "", line: "" })}>/</Link>
              {crumbs(params.path).map((crumb) => (
                <span key={crumb.path}>
                  {" "}
                  <Link to={filesHref({ ...params, path: crumb.path, line: "" })}>
                    <Visible text={crumb.name} />
                  </Link>
                  /
                </span>
              ))}
            </nav>
            {!params.at && (
              <Link
                to={mapHref({
                  repo: params.repo,
                  path: answer.dir === "" ? "" : `${answer.dir}/`,
                })}
              >
                Show on the map
              </Link>
            )}
          </div>
          <div className="files-panes">
            <div className="files-side">
              {searching && answer.search && (
                <section className="files-search" aria-label="Symbols">
                  <h3>
                    Symbols starting with{" "}
                    <span className="mono">
                      <Visible text={params.symbol} />
                    </span>{" "}
                    <Link to={filesHref({ ...params, symbol: "" })}>Clear</Link>
                  </h3>
                  {answer.search.kind === "found" && (
                    <>
                      {answer.search.symbols.length === 0 && (
                        <p className="secondary">No definition starts with it.</p>
                      )}
                      <ul className="files-symbols">
                        {answer.search.symbols.map((occurrence, i) => {
                          const line = (occurrence.range?.startLine ?? 0) + 1;
                          return (
                            <li
                              key={`${occurrence.path}\n${occurrence.name}\n${String(line)}\n${String(i)}`}
                            >
                              <Link
                                className="mono"
                                to={filesHref({
                                  ...params,
                                  path: occurrence.path,
                                  line: String(line),
                                })}
                              >
                                <Visible text={occurrence.name} />
                              </Link>{" "}
                              <span className="secondary">
                                {KIND_WORDS[occurrence.kind] ?? "symbol"} ·{" "}
                                <Visible text={occurrence.path} />:{String(line)}
                              </span>
                            </li>
                          );
                        })}
                      </ul>
                      {answer.search.truncated && (
                        <p className="secondary">More match: narrow the search.</p>
                      )}
                    </>
                  )}
                  {answer.search.kind === "disabled" && (
                    <p>
                      Symbol search is off in this daemon's configuration (`[symbols] enabled =
                      false`).
                    </p>
                  )}
                  {answer.search.kind === "not-indexed" &&
                    (indexError?.commitId === commitId ? (
                      <>
                        <ErrorView error={indexError.error} />
                        <button type="button" onClick={searchAgain}>
                          Search again
                        </button>
                      </>
                    ) : gaveUp === commitId ? (
                      <p>
                        Still indexing after 2 minutes. The daemon keeps indexing in the background.{" "}
                        <button type="button" onClick={searchAgain}>
                          Search again
                        </button>
                      </p>
                    ) : (
                      <p className="secondary" role="status">
                        Indexing symbols for this tree
                        {indexing?.commitId === commitId && indexing.status
                          ? `: ${String(indexing.status.filesIndexed)} of ${String(indexing.status.files)} files`
                          : ""}
                      </p>
                    ))}
                  {dev && searchCommand && (
                    <p className="command">
                      <code>
                        <Visible text={searchCommand} />
                      </code>{" "}
                      <Copy text={searchCommand} />
                    </p>
                  )}
                </section>
              )}
              <Listing params={params} answer={answer} onMore={() => more(answer)} />
            </div>
            <FilePane params={params} answer={answer} />
          </div>
          {dev && command && (
            <p className="command">
              <code>
                <Visible text={command} />
              </code>{" "}
              <Copy text={command} />
            </p>
          )}
        </>
      )}
    </section>
  );
}
