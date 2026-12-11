// One conflict, read live (R3.35): base and every side with where each came
// from and who wrote it, each conflicted hunk by term, who resolves it with
// its tier, attempts, go-ahead and help requests, and its history. A person
// takes it over, gives the go-ahead, queues it or gives it back from here.
// Everything an agent, a label or a policy wrote is rendered as text, never
// HTML (S-335).
import {
  Fragment,
  useEffect,
  useReducer,
  useState,
  useSyncExternalStore,
  type ReactNode,
} from "react";
import type { Connection } from "../api/connection";
import { reefError } from "../api/errors";
import { device, DEVICE_READS } from "../device";
import {
  ConflictAssignmentReason,
  ConflictAssignmentState,
  type ConflictAssignmentEvent,
} from "../gen/reef/api/v1/assignments_pb";
import { HelpState } from "../gen/reef/api/v1/comment_event_pb";
import type { Comment } from "../gen/reef/api/v1/comments_pb";
import {
  ConflictAttribution,
  ConflictFileKind,
  ConflictKind,
  ConflictTermRole,
  type Conflict,
  type ConflictAssignment,
  type ConflictFile,
  type ConflictHunk,
  type ConflictSideProvenance,
  type ConflictTerm,
} from "../gen/reef/api/v1/conflicts_pb";
import { TransitionActor } from "../gen/reef/api/v1/lifecycle_pb";
import type { FrameScheduler } from "../live/frame";
import type { Live } from "../live/share";
import { lifecycleState } from "../state/states";
import { StateBadge } from "../state/StateBadge";
import { Copy } from "../ui/Copy";
import { ErrorView } from "../ui/ErrorView";
import { Fold } from "../ui/Fold";
import { activityHref } from "./activity-route";
import { fleetHref } from "./fleet-route";
import { reverseHex } from "../ui/ids";
import { Link } from "../ui/router";
import { shellQuote } from "../graph/revset";
import { Time } from "../ui/TimeLabel";
import { plural } from "../ui/words";
import { Answer } from "./AnswerBox";
import {
  actionReducer,
  failureWords,
  resolveCommand,
  runAction,
  type ActionName,
  type ActionState,
  type ActionFacts,
} from "./conflict-actions";
import {
  assignmentStage,
  actionsFor,
  changeHexOf,
  lines,
  newestEvents,
  termName,
} from "./conflict-logic";
import { ConflictModel, EVENTS_SHOWN, type ConflictRead } from "./conflict-model";
import { moveCommand } from "./missing-dependency";
import {
  ATTRIBUTION_WORDS,
  buttonWords,
  closedWords,
  FILE_KIND_WORDS,
  REASON_WORDS,
  signalWords,
  STATE_WORDS,
  statusWords,
  tierWords,
  valueWords,
  type StatusPart,
} from "./conflict-words";
import { ACTOR_WORDS } from "./pipeline-words";
import { changeLabel } from "./proposal-words";
import { proposalHref } from "./proposal-route";

/** Parts joined as a row's facts are; an absent part takes no separator. */
function joined(parts: (ReactNode | undefined)[]): ReactNode {
  const shown = parts.filter((part) => part !== undefined);
  return shown.map((part, index) => (
    <Fragment key={index}>
      {index > 0 ? " · " : null}
      {part}
    </Fragment>
  ));
}

function Status({ parts, className }: { parts: StatusPart[]; className?: string }) {
  return (
    <p className={className}>
      <span>
        {parts.map((part, index) =>
          typeof part === "string" ? (
            <Fragment key={index}>{part}</Fragment>
          ) : (
            <Time key={index} at={part.at} />
          ),
        )}
      </span>
    </p>
  );
}

/** What Reef recorded about who wrote `provenance`'s change. */
function ProvenanceFacts({
  provenance,
  instructions,
}: {
  provenance: ConflictSideProvenance | undefined;
  instructions: ReadonlyMap<string, string>;
}) {
  const record = provenance?.latestRecord;
  if (!record) return <p className="secondary">Written outside a Reef workspace.</p>;
  const context = record.context;
  const sha = context?.instructionSha256 ?? "";
  return (
    <dl className="facts">
      <dt>Agent</dt>
      <dd>
        {record.agent || "an agent"}
        {record.identity?.key?.identity && <> as {record.identity.key.identity}</>}
      </dd>
      <dt>Model</dt>
      <dd>{context?.model || "-"}</dd>
      <dt>Harness</dt>
      <dd>{context?.harness || "-"}</dd>
      <dt>Task</dt>
      <dd>{context?.task || "-"}</dd>
      {sha && (
        <>
          <dt>Instruction</dt>
          <dd>
            <span className="mono">{sha.slice(0, 12)}</span>
            {instructions.get(sha) ? (
              <blockquote>{instructions.get(sha)}</blockquote>
            ) : (
              <span className="secondary"> Text not in Reef</span>
            )}
          </dd>
        </>
      )}
      <dt>Sessions</dt>
      <dd>
        {plural(provenance.sessionsTotal, "session")},{" "}
        {plural(Number(provenance.records), "record")}
        {provenance.invalidRecords > 0n && (
          <span className="secondary"> ({String(provenance.invalidRecords)} do not verify)</span>
        )}
      </dd>
    </dl>
  );
}

/** One term's card: its source, its attribution, and who wrote it. */
function TermCard({
  conflict,
  term,
  instructions,
}: {
  conflict: Conflict;
  term: ConflictTerm;
  instructions: ReadonlyMap<string, string>;
}) {
  const source = term.source;
  return (
    <article className="card conflict-term">
      <h3>
        {termName(conflict, term.index)}
        {term.origin && <span className="secondary"> ({term.origin})</span>}
      </h3>
      {source && (
        <p>
          {source.description.split("\n")[0] || "(no description)"}
          <br />
          <span className="secondary">
            {joined([
              <span className="mono">{changeLabel(source.changeId)}</span>,
              <span className="mono">{source.commitId.slice(0, 12)}</span>,
              source.author?.name || undefined,
              <Time at={source.committedAt} />,
            ])}
          </span>
        </p>
      )}
      {source && (
        <p>
          {ATTRIBUTION_WORDS[source.attribution]}
          {(source.attribution === ConflictAttribution.LABEL ||
            source.attribution === ConflictAttribution.NONE) && (
            <>
              <br />
              <span className="secondary">jj&apos;s label: {term.label}</span>
            </>
          )}
        </p>
      )}
      {term.role === ConflictTermRole.BASE ? (
        <p className="secondary">Bases carry no provenance.</p>
      ) : (
        <ProvenanceFacts provenance={term.provenance} instructions={instructions} />
      )}
    </article>
  );
}

/** The lines of one hunk term, numbered from its first line. */
function HunkTerm({ conflict, term }: { conflict: Conflict; term: ConflictHunk["terms"][number] }) {
  const start = term.startLine;
  const where =
    term.lineCount === 0
      ? " · no lines"
      : term.lineCount === 1
        ? ` · line ${String(start)}`
        : ` · lines ${String(start)} to ${String(start + term.lineCount - 1)}`;
  return (
    <>
      <span className="hunk-head">
        {termName(conflict, term.index)}
        {where}
      </span>
      {lines(term.text).map((line, index) => (
        <span className="line" key={index}>
          <span className="line-number">{String(start + index)}</span>
          {line}
        </span>
      ))}
    </>
  );
}

/** One file: its hunks by term, or its terms' values and how to read them whole. */
function FileDetails({
  repo,
  conflict,
  file,
  open,
}: {
  repo: string;
  conflict: Conflict;
  file: ConflictFile;
  open: boolean;
}) {
  const hasHunks =
    (file.kind === ConflictFileKind.CONTENT || file.kind === ConflictFileKind.ADD_ADD) &&
    file.hunks.length > 0;
  return (
    <details className="conflict-file" open={open}>
      <summary>
        <span className="mono">{file.path}</span> {FILE_KIND_WORDS[file.kind]}
        {file.inherited && <span className="secondary"> · inherited</span>}
      </summary>
      {file.signals.length > 0 && (
        <ul className="conflict-signals">
          {file.signals.map((signal, index) => (
            <li key={index}>{signalWords(signal, file)}</li>
          ))}
        </ul>
      )}
      {hasHunks ? (
        file.hunks.map((hunk, index) =>
          hunk.resolved ? (
            <details className="conflict-same" key={index}>
              <summary>{`${String(lines(hunk.text).length)} lines every side agrees on`}</summary>
              {lines(hunk.text).map((line, number) => (
                <span className="line" key={number}>
                  {line}
                </span>
              ))}
            </details>
          ) : (
            <div className="hunk conflict-hunk" key={index}>
              {hunk.terms.map((term) => (
                <HunkTerm key={term.index} conflict={conflict} term={term} />
              ))}
            </div>
          ),
        )
      ) : (
        <>
          <table className="conflict-values">
            <tbody>
              {file.terms.map((value) => (
                <tr key={value.index}>
                  <td>{termName(conflict, value.index)}</td>
                  <td>{valueWords(value)}</td>
                </tr>
              ))}
            </tbody>
          </table>
          <p>Read a side whole:</p>
          {conflict.terms
            .filter((term) => term.role === ConflictTermRole.SIDE && term.source)
            .map((term) => {
              // The path is an agent's: quoted, so a pasted command runs nothing else (S-246).
              const command = `reef file read --repo ${shellQuote(repo)} -r ${term.source?.commitId ?? ""} -- ${shellQuote(file.path)}`;
              return (
                <p key={term.index}>
                  <code>{command}</code> <Copy text={command} />
                </p>
              );
            })}
        </>
      )}
    </details>
  );
}

/** Who resolves it: its status, its facts, its actions, its help and its commands. */
function WhoResolves({
  repo,
  read,
  assignment,
  conflict,
  hex,
  connection,
  model,
  at,
}: {
  repo: string;
  read: ConflictRead;
  assignment: ConflictAssignment | null;
  conflict: Conflict | null;
  hex: string;
  connection: Connection;
  model: ConflictModel;
  at: string;
}) {
  const [state, dispatch] = useReducer(actionReducer, { kind: "idle" } as ActionState);
  const [attempts, setAttempts] = useState(1);
  const paired = device() !== null;
  const closedNow = assignment?.state === ConflictAssignmentState.CLOSED;
  useEffect(() => {
    if (closedNow) dispatch({ type: "reset" });
  }, [closedNow]);
  if (!assignment) return null;
  const row = assignment;
  const closed = assignment.state === ConflictAssignmentState.CLOSED;
  const taken = assignment.state === ConflictAssignmentState.TAKEN;
  const owner = assignment.owner;
  const outOfAttempts = assignment.reason === ConflictAssignmentReason.ATTEMPTS;
  const buttons = at || paired || !conflict ? [] : actionsFor(assignment);
  const commands = closed
    ? null
    : taken
      ? `reef conflict release --repo ${shellQuote(repo)} ${assignment.id}`
      : `reef conflict take --repo ${shellQuote(repo)} ${assignment.id}`;
  const busy = state.kind === "working";

  function run(write: () => Promise<string>) {
    dispatch({ type: "start", action: "answer" });
    write().then(
      (words) => {
        dispatch({ type: "done", words });
      },
      (thrown: unknown) => {
        dispatch({ type: "failed", error: reefError(thrown) });
      },
    );
  }

  function send(action: ActionName) {
    dispatch({ type: "start", action });
    const request: ActionFacts = {
      repo,
      assignment: row,
      conflictId: conflict?.id ?? "",
    };
    if (action === "allow" && outOfAttempts) request.attempts = attempts;
    runAction(connection, action, request).then(
      (words) => {
        dispatch({ type: "done", words });
      },
      (thrown: unknown) => {
        const error = reefError(thrown);
        dispatch({ type: "failed", error });
        if (error.reason === "CONFLICT_CHANGED") model.refreshNow();
      },
    );
  }

  return (
    <section aria-label="Who resolves it" className="card">
      <h2>Who resolves it</h2>
      <Status parts={statusWords(assignment)} />
      <dl className="facts">
        <dt>Owner</dt>
        <dd>
          {owner ? (
            <>
              {owner.agent || owner.identityName || "-"}
              {owner.workspaceId && (
                <>
                  {" · "}
                  <Link to={fleetHref({ repo, workspace: owner.workspaceId })}>
                    {owner.workspaceId.slice(0, 12)}
                  </Link>
                </>
              )}
            </>
          ) : (
            "-"
          )}
        </dd>
        <dt>Tier</dt>
        <dd>{tierWords(row)}</dd>
        <dt>Attempts</dt>
        <dd>
          {`${String(row.attempts)} of ${String(row.attemptLimit)}`}
          {row.goAheadAt && (
            <>
              {", go-ahead "}
              <Time at={row.goAheadAt} />
            </>
          )}
        </dd>
        {row.state === ConflictAssignmentState.QUEUED && (
          <>
            <dt>Queue</dt>
            <dd>
              {`#${String(row.queuePosition)} since `}
              <Time at={row.queuedAt} />
            </dd>
          </>
        )}
        {row.priority !== 0 && (
          <>
            <dt>Priority</dt>
            <dd>{String(row.priority)}</dd>
          </>
        )}
      </dl>
      {assignment.tier?.error && (
        <p className="error">
          {`The policy could not decide this conflict's tier, so it is ask: ${assignment.tier.error}`}
        </p>
      )}
      {paired && <p className="secondary">{DEVICE_READS}</p>}
      {!at && !paired && buttons.length > 0 && (
        <p className="conflict-actions">
          {buttons.map((action) => {
            const words = buttonWords(action, outOfAttempts);
            return (
              <Fragment key={action}>
                {words.attempts && (
                  <select
                    aria-label="Attempts to allow"
                    value={attempts}
                    onChange={(event) => {
                      setAttempts(Number(event.target.value));
                    }}
                  >
                    {Array.from({ length: 20 }, (_, index) => index + 1).map((n) => (
                      <option key={n} value={n}>
                        {String(n)}
                      </option>
                    ))}
                  </select>
                )}{" "}
                <button
                  type="button"
                  disabled={busy}
                  title={words.title}
                  onClick={() => {
                    send(action);
                  }}
                >
                  {state.kind === "working" && state.action === action
                    ? "Sending it."
                    : words.label}
                </button>
              </Fragment>
            );
          })}
        </p>
      )}
      {state.kind === "done" && (
        <p>
          {state.words}
          {state.action === "take" && (
            <>
              {" "}
              <code>{resolveCommand(row, repo)}</code> <Copy text={resolveCommand(row, repo)} />
            </>
          )}
        </p>
      )}
      {state.kind === "failed" && <p className="error">{failureWords(state.error)}</p>}
      {commands && (
        <p className="secondary">
          <code>{commands}</code> <Copy text={commands} />
        </p>
      )}
      {read.help.map((help: Comment) => (
        <div key={help.id} className="conflict-help">
          <p className="secondary">
            {help.author?.agent || help.author?.identity || "an agent"} asked{" "}
            <Time at={help.createdAt} />
          </p>
          <p className="pre-wrap">{help.help?.question || help.text}</p>
          {help.help?.tried && <p className="secondary pre-wrap">Tried: {help.help.tried}</p>}
          {help.help?.state === HelpState.OPEN && !at && !paired && (
            <Answer
              repo={repo}
              change={hex}
              commit={conflict?.change?.commitId ?? ""}
              help={help}
              connection={connection}
              run={run}
              busy={busy}
            />
          )}
        </div>
      ))}
    </section>
  );
}

/** What a MISSING_DEPENDENCY assignment waits on. */
function MissingDependencyCard({ conflict }: { conflict: Conflict | null }) {
  const missing = conflict?.dependency;
  if (!missing) return null;
  const state = lifecycleState(missing.state)?.label ?? "in an unknown state";
  const who =
    missing.transition?.agent ||
    ACTOR_WORDS[missing.transition?.actor ?? TransitionActor.UNSPECIFIED];
  const command = moveCommand(missing);
  return (
    <section aria-label="Waits on" className="card">
      <p>
        {`It waits on ${changeLabel(missing.changeId)}, which is ${state} since `}
        {who} <Time at={missing.transition?.recordedAt} />.
      </p>
      {missing.transition?.reason && <p>{missing.transition.reason}</p>}
      <p>
        <code>{command}</code> <Copy text={command} />
      </p>
    </section>
  );
}

/** What an UNDONE_OPERATION mark says (R3.26). */
function UndoneOperationCard({ repo, conflict }: { repo: string; conflict: Conflict | null }) {
  const undone = conflict?.undone;
  if (!undone) return null;
  const who = undone.agent || undone.remoteTokenName || ACTOR_WORDS[undone.actor] || "someone";
  const operation = (id: string) => (
    <Link to={activityHref({ repo, op: id })}>
      <span className="mono">{id.slice(0, 12)}</span>
    </Link>
  );
  return (
    <section aria-label="Undone" className="card">
      <p>
        {"It was built on "}
        {operation(undone.operationId)}
        {", which was undone by "}
        {who} <Time at={undone.undoneAt} />
        {undone.web ? " from the web UI" : ""}.
      </p>
      <p>
        {"It was rebased onto "}
        <Link to={proposalHref({ repo, change: undone.belowChangeId })}>
          <span className="mono">{changeLabel(undone.belowChangeId)}</span>
        </Link>
        {" without what the operation did"}
        {undone.conflicted ? ", and it no longer applies" : ""}. Its owner clears this by proposing
        it again.
      </p>
      <p className="secondary">
        The undo is {operation(undone.undoOperationId)} ({undone.undoId}).
      </p>
    </section>
  );
}

/** One event of the history. */
function EventLine({ event }: { event: ConflictAssignmentEvent }) {
  const from =
    event.fromState === ConflictAssignmentState.UNSPECIFIED ? "-" : STATE_WORDS[event.fromState];
  const owner = event.owner?.agent || event.owner?.identityName || event.owner?.workspaceId;
  const parts: ReactNode[] = [
    <Time key="at" at={event.at} />,
    `${from} → ${STATE_WORDS[event.toState]}`,
    REASON_WORDS[event.reason],
  ];
  if (owner) parts.push(owner);
  parts.push(`by ${ACTOR_WORDS[event.byActor]}`);
  if (event.byAgent) parts.push(event.byAgent);
  if (event.web) parts.push("(web)");
  return (
    <li>
      <span>{joined(parts)}</span>
      {event.note && <p>{event.note}</p>}
    </li>
  );
}

export function ConflictPage({
  repo,
  change,
  at = "",
  connection,
  live,
  frame,
  onSessionInvalid,
}: {
  repo: string;
  change: string;
  /** From the URL: the page reads live, and says so. */
  at?: string;
  connection: Connection;
  live: Live;
  frame: FrameScheduler;
  onSessionInvalid: () => void;
}) {
  const [model] = useState(
    () =>
      new ConflictModel(
        connection,
        live.operations,
        live.presence,
        frame,
        onSessionInvalid,
        repo,
        change,
      ),
  );
  useEffect(() => model.start(), [model]);
  const snapshot = useSyncExternalStore(model.subscribe, model.getSnapshot);
  const [all, setAll] = useState(false);
  if (snapshot.fatal) return <ErrorView error={snapshot.fatal} />;
  const read = snapshot.read;
  const hex = changeHexOf(read, change);
  const conflict = read?.conflict ?? null;
  const assignment = read?.assignment ?? null;
  const stage = assignmentStage(assignment, conflict !== null);
  const description = conflict?.change?.description.split("\n")[0] ?? "";
  const missing = assignment?.kind === ConflictKind.MISSING_DEPENDENCY;
  const undoneMark =
    assignment?.kind === ConflictKind.UNDONE_OPERATION ||
    conflict?.kind === ConflictKind.UNDONE_OPERATION;
  const events = read ? newestEvents(read.events, EVENTS_SHOWN, all) : [];
  return (
    <div className="conflict">
      {at && <p className="notice">A conflict is read live, not at an operation.</p>}
      {snapshot.error && <ErrorView error={snapshot.error} />}
      {!read ? (
        <p className="secondary">Reading the conflict.</p>
      ) : (
        <>
          {conflict && (
            <>
              <h2>
                {description || "(no description)"} <StateBadge {...stage} />{" "}
                <span className="mono">{changeLabel(hex)}</span>
              </h2>
              <p className="secondary">
                {joined([
                  `${String(conflict.arity)} sides`,
                  `${String(conflict.filesTotal)} files (${String(conflict.introduced)} introduced)`,
                  conflict.tooWide ? "too wide to show its sides" : undefined,
                ])}
              </p>
              {conflict.change?.lifecycle?.recorded && (
                <p>
                  <Link to={proposalHref({ repo, change: hex })}>Open the proposal</Link>
                </p>
              )}
            </>
          )}
          {!conflict && !assignment && (
            <p className="empty">{`${changeLabel(hex)} has no conflict.`}</p>
          )}
          {read.before && !conflict && (
            <p className="notice">This conflict no longer reads: its commit was collected.</p>
          )}
          {read.before && conflict && assignment && (
            <Status className="notice" parts={closedWords(assignment)} />
          )}
          <WhoResolves
            repo={repo}
            read={read}
            assignment={assignment}
            conflict={conflict}
            hex={hex}
            connection={connection}
            model={model}
            at={at}
          />
          {undoneMark ? (
            <UndoneOperationCard repo={repo} conflict={conflict} />
          ) : missing ? (
            <MissingDependencyCard conflict={conflict} />
          ) : (
            <>
              {conflict && (
                <>
                  <section aria-label="Sides">
                    <h2>Sides</h2>
                    <div className="conflict-terms">
                      {conflict.terms.map((term) => (
                        <TermCard
                          key={term.index}
                          conflict={conflict}
                          term={term}
                          instructions={read.instructions}
                        />
                      ))}
                      <article className="card conflict-term conflict-change">
                        <h3>The conflicted change</h3>
                        <ProvenanceFacts
                          provenance={conflict.changeProvenance}
                          instructions={read.instructions}
                        />
                      </article>
                    </div>
                  </section>
                  <section aria-label="Files">
                    <h2>Files</h2>
                    {conflict.files.map((file) => (
                      <FileDetails
                        key={file.path}
                        repo={repo}
                        conflict={conflict}
                        file={file}
                        open={conflict.files.length <= 3}
                      />
                    ))}
                    {read.moreFiles && (
                      <p>
                        {`${String(conflict.filesTotal - conflict.files.length)} more files. `}
                        <code>{`reef conflict show --repo ${shellQuote(repo)} -r ${reverseHex(hex)} --hunks`}</code>{" "}
                        <Copy
                          text={`reef conflict show --repo ${shellQuote(repo)} -r ${reverseHex(hex)} --hunks`}
                        />
                      </p>
                    )}
                  </section>
                </>
              )}
            </>
          )}
          {assignment && (
            <Fold title="History" count={read.events.length} folded>
              <ol className="conflict-history">
                {events.map((event) => (
                  <EventLine key={event.id} event={event} />
                ))}
              </ol>
              {!all && read.events.length > EVENTS_SHOWN && (
                <button
                  type="button"
                  onClick={() => {
                    setAll(true);
                  }}
                >
                  {`Show all ${String(read.events.length)}`}
                </button>
              )}
            </Fold>
          )}
        </>
      )}
    </div>
  );
}
