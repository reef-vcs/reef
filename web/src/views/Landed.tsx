// `/repos/<repo>/landed` (R3.47): the landed history. The destination's
// commits newest first, read at the scrubbed operation or live, each Reef
// landing with who wrote it, its model, the evidence it pinned and who asked
// for it; changes landed together grouped, and commits from outside Reef
// folded into one row. A selected change opens R3.37's card. Every string an
// agent, a jj client or a git author wrote is rendered as text (S-351).
import { Fragment, useEffect, useState, useSyncExternalStore, type ReactNode } from "react";
import type { Connection } from "../api/connection";
import type { Change } from "../gen/reef/api/v1/changes_pb";
import type { ChangeExplanation } from "../gen/reef/api/v1/history_pb";
import type { FrameScheduler } from "../live/frame";
import type { Live } from "../live/share";
import { StateBadge } from "../state/StateBadge";
import { AtBanner } from "../ui/AtBanner";
import { Copy } from "../ui/Copy";
import { useDevMode } from "../ui/dev-mode";
import { ErrorView } from "../ui/ErrorView";
import { HistoryViews } from "../ui/HistoryViews";
import { repoName } from "../ui/RepoHeader";
import { Link, navigate } from "../ui/router";
import { dateTime } from "../ui/time";
import { Time } from "../ui/TimeLabel";
import { plural } from "../ui/words";
import { activityHref } from "./activity-route";
import { Explanation } from "./Explanation";
import { CAP, OUTSIDE_LISTED, PAGE, askedBy, landedRows, type LandedRow } from "./landed-logic";
import { LandedModel, type LandedRead } from "./landed-model";
import { landedHref, type LandedParams } from "./landed-route";
import { changeLabel } from "./proposal-words";
import { RevertSection } from "./RevertSection";
import { smartlogHref } from "./smartlog-route";

/** Its parts joined as the app joins a row's facts. */
function joined(parts: ReactNode[]): ReactNode {
  return parts.map((part, index) => (
    <Fragment key={index}>
      {index > 0 ? " · " : null}
      {part}
    </Fragment>
  ));
}

const subjectOf = (change: Change): string =>
  change.description.split("\n", 1)[0] || "(no description)";

const day = (change: Change | undefined): string =>
  dateTime(change?.committer?.at).text.slice(0, 10);

/** One change Reef landed: its subject, then its facts on one secondary line. */
function LandedItem({
  params,
  change,
  explanation,
  selected,
}: {
  params: LandedParams;
  change: Change;
  explanation: ChangeExplanation;
  selected: boolean;
}) {
  const landing = explanation.landing;
  const record = explanation.provenance?.latestRecord;
  const model = record?.context?.model;
  const facts: ReactNode[] = [
    <span key="id" className="mono">
      {changeLabel(change.changeId)}
    </span>,
    record?.agent || "written outside a Reef workspace",
    ...(model ? [model] : []),
    explanation.evidenceTotal > 0
      ? `${plural(explanation.evidenceTotal, "evidence object")} pinned`
      : "no evidence pinned",
  ];
  if (landing) {
    facts.push(`asked by ${askedBy(landing)}`);
    facts.push(
      landing.operationId && !landing.operationCollected ? (
        <Link key="time" to={activityHref({ repo: params.repo, op: landing.operationId })}>
          <Time at={landing.finishedAt ?? landing.createdAt ?? 0} />
        </Link>
      ) : (
        <Time key="time" at={landing.finishedAt ?? landing.createdAt ?? 0} />
      ),
    );
  }
  return (
    <li className="inbox-row" aria-current={selected ? "true" : undefined}>
      <StateBadge state="landed" label="landed" />
      <div className="inbox-row-text">
        <Link to={landedHref({ ...params, change: change.changeId })} replace className="name-link">
          {subjectOf(change)}
        </Link>
        <span className="secondary">{joined(facts)}</span>
      </div>
    </li>
  );
}

/** A run of commits Reef did not land, folded. */
function OutsideRun({ params, changes }: { params: LandedParams; changes: Change[] }) {
  const listed = changes.slice(0, OUTSIDE_LISTED);
  return (
    <li className="inbox-row landed-outside">
      <div className="inbox-row-text">
        <details>
          <summary>{plural(changes.length, "commit")} landed outside Reef</summary>
          <ul className="activity">
            {listed.map((change) => (
              <li key={change.commitId}>
                <Link to={landedHref({ ...params, change: change.changeId })} replace>
                  {subjectOf(change)}
                </Link>{" "}
                · {change.author?.name || "-"}
                {change.committer?.at && (
                  <>
                    {" "}
                    · <Time at={change.committer.at} />
                  </>
                )}
              </li>
            ))}
            {changes.length > OUTSIDE_LISTED && (
              <li className="secondary">and {changes.length - OUTSIDE_LISTED} more</li>
            )}
          </ul>
        </details>
        <span className="secondary">
          from {day(changes.at(-1))} to {day(changes[0])}
        </span>
      </div>
    </li>
  );
}

function Row({ row, params }: { row: LandedRow; params: LandedParams }) {
  if (row.kind === "together") {
    return (
      <li className="landed-together">
        <span className="secondary">
          {row.count} changes landed together
          {row.landing.finishedAt && (
            <>
              , <Time at={row.landing.finishedAt} />
            </>
          )}
        </span>
      </li>
    );
  }
  if (row.kind === "outside") return <OutsideRun params={params} changes={row.changes} />;
  return (
    <LandedItem
      params={params}
      change={row.change}
      explanation={row.explanation}
      selected={row.change.changeId === params.change}
    />
  );
}

/** The selected change's card, where to go from it, and its revert. */
function Pane({
  params,
  read,
  repo,
  connection,
  model,
  onSessionInvalid,
}: {
  params: LandedParams;
  read: LandedRead;
  repo: string;
  connection: Connection;
  model: LandedModel;
  onSessionInvalid: () => void;
}) {
  const dev = useDevMode();
  const change = read.entries.find((entry) => entry.changeId === params.change);
  if (!change) return <p className="secondary">This change is not in the loaded history.</p>;
  const explanation = read.explanations.get(change.commitId);
  const landing = explanation?.landing;
  const op = landing && !landing.operationCollected ? landing.operationId : "";
  const command = landing ? `reef landing show ${landing.id} --repo ${repo}` : "";
  return (
    <div className="detail">
      {explanation ? (
        <Explanation repo={params.repo} explanation={explanation} />
      ) : (
        <p className="secondary">Reading what Reef recorded about it.</p>
      )}
      <p>
        <Link to={smartlogHref({ repo: params.repo, change: change.changeId, at: params.at })}>
          Open in the smartlog
        </Link>
        {op && (
          <>
            {" · "}
            <Link to={activityHref({ repo: params.repo, op, at: op })}>
              Show the repository at this landing
            </Link>
          </>
        )}
      </p>
      <RevertSection
        key={change.commitId}
        params={params}
        read={read}
        repo={repo}
        connection={connection}
        onMoved={() => {
          model.refreshNow();
        }}
        onSessionInvalid={onSessionInvalid}
      />
      {dev && command && (
        <p className="command">
          <code>{command}</code> <Copy text={command} />
        </p>
      )}
    </div>
  );
}

export function Landed({
  params,
  connection,
  live,
  frame,
  onSessionInvalid,
}: {
  params: LandedParams;
  connection: Connection;
  live: Live;
  frame: FrameScheduler;
  onSessionInvalid: () => void;
}) {
  const [model] = useState(
    () =>
      new LandedModel(connection, live.operations, live.presence, frame, onSessionInvalid, params),
  );
  useEffect(() => model.start(), [model]);
  const snapshot = useSyncExternalStore(model.subscribe, model.getSnapshot);
  const repo = snapshot.repository?.id ?? params.repo;
  const name = repoName(snapshot.repository?.root, params.repo);
  const read = snapshot.read;
  const rows = read ? landedRows(read.entries, read.explanations, read.label) : [];
  const landings = rows.filter((row) => row.kind === "landed").length;
  const outside = rows.reduce((n, row) => n + (row.kind === "outside" ? row.changes.length : 0), 0);
  const label = read?.label ?? (params.dest || "trunk");
  const destinations = read?.destinations ?? [];
  const choices = [...new Set([...(params.dest ? [params.dest] : []), ...destinations])];
  return (
    <div className="landed">
      <h1 className="visually-hidden">{name} · Landed history</h1>
      <HistoryViews repo={params.repo} current="landed" at={params.at} dest={params.dest} />
      {params.at && (
        <AtBanner
          repo={repo}
          operation={snapshot.frozenAt}
          at={params.at}
          live={landedHref({ ...params, at: "" })}
        />
      )}
      {snapshot.fatal ? (
        <ErrorView error={snapshot.fatal} />
      ) : (
        <>
          {destinations.length > 1 && (
            <label className="landed-dest">
              Destination
              <select
                value={params.dest}
                onChange={(event) => {
                  navigate(
                    landedHref({
                      repo: params.repo,
                      dest: event.currentTarget.value,
                      at: params.at,
                    }),
                  );
                }}
              >
                <option value="">{params.dest ? "trunk" : label}</option>
                {choices
                  .filter((dest) => params.dest || dest !== label)
                  .map((dest) => (
                    <option key={dest} value={dest}>
                      {dest}
                    </option>
                  ))}
              </select>
            </label>
          )}
          {snapshot.error && <ErrorView error={snapshot.error} />}
          {read === null && <p className="secondary">Reading the landed history.</p>}
          {read && read.entries.length === 0 && (
            <p>
              {params.at ? `Nothing was on ${label} at this point.` : `Nothing is on ${label} yet.`}
            </p>
          )}
          {read && read.entries.length > 0 && (
            <>
              <p className="secondary summary">
                {[
                  `On ${label}`,
                  `${plural(landings, "landing")} by Reef`,
                  ...(outside > 0 ? [`${plural(outside, "commit")} from outside Reef`] : []),
                  "newest first",
                ].join(" · ")}
              </p>
              {landings === 0 && (
                <p className="notice">
                  Nothing has landed through Reef on {label} yet. The commits on it came from
                  outside Reef.
                </p>
              )}
              <div className="smartlog-body">
                <div>
                  <ol className="card inbox-list landed-list">
                    {rows.map((row) => (
                      <Row key={row.key} row={row} params={params} />
                    ))}
                  </ol>
                  <Older read={read} loading={snapshot.loadingOlder} model={model} />
                </div>
                <aside className="detail-pane" aria-label="Selection" aria-live="polite">
                  {params.change && (
                    <Pane
                      params={params}
                      read={read}
                      repo={repo}
                      connection={connection}
                      model={model}
                      onSessionInvalid={onSessionInvalid}
                    />
                  )}
                </aside>
              </div>
            </>
          )}
        </>
      )}
    </div>
  );
}

/** What is under the list: more to load, loading, the cap, or the start. */
function Older({
  read,
  loading,
  model,
}: {
  read: LandedRead;
  loading: boolean;
  model: LandedModel;
}) {
  if (loading) return <p className="secondary">Reading older commits.</p>;
  if (read.entries.length >= CAP) {
    return (
      <p className="secondary">
        Loaded the newest {CAP.toLocaleString("en-US")} commits on {read.label}, the most this page
        holds.
      </p>
    );
  }
  if (read.older.token) {
    return (
      <button
        type="button"
        onClick={() => {
          void model.loadOlder();
        }}
      >
        Show {PAGE} older
      </button>
    );
  }
  return <p className="secondary">The start of {read.label}&apos;s history.</p>;
}
