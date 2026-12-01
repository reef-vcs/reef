// The Conflicts tab (R3.35): the repository's open conflicts in the daemon's
// order, the resolver queue first, each linking its page. Read live.
import { useEffect, useState, useSyncExternalStore } from "react";
import type { Connection } from "../api/connection";
import { ConflictAssignmentState } from "../gen/reef/api/v1/assignments_pb";
import type { ConflictAssignment } from "../gen/reef/api/v1/conflicts_pb";
import type { FrameScheduler } from "../live/frame";
import type { Live } from "../live/share";
import { StateBadge } from "../state/StateBadge";
import { ErrorView } from "../ui/ErrorView";
import { hexFromEither } from "../ui/ids";
import { Link } from "../ui/router";
import { plural } from "../ui/words";
import { assignmentStage } from "./conflict-logic";
import { conflictHref } from "./conflict-route";
import { TIER_NAMES } from "./conflict-words";
import { ConflictsModel } from "./conflicts-model";
import { changeLabel } from "./proposal-words";

function Row({
  repo,
  assignment,
  subject,
}: {
  repo: string;
  assignment: ConflictAssignment;
  subject: string | undefined;
}) {
  const owner = assignment.owner;
  const who = owner?.agent || owner?.identityName;
  const facts = [
    assignment.state === ConflictAssignmentState.QUEUED
      ? `#${String(assignment.queuePosition)}`
      : undefined,
    who || undefined,
    `tier ${TIER_NAMES[assignment.tier?.tier ?? 0]}`,
    `${String(assignment.attempts)} of ${String(assignment.attemptLimit)} attempts`,
    `${plural(assignment.filesTotal, "file")} (${String(assignment.introduced)} introduced)`,
  ].filter((part) => part !== undefined);
  return (
    <li className="inbox-row">
      <StateBadge {...assignmentStage(assignment, true)} />
      <div className="inbox-row-text">
        <Link to={conflictHref({ repo, change: assignment.changeId })} className="name-link">
          {subject || changeLabel(assignment.changeId)}
        </Link>
        <span className="secondary">
          <span className="mono">{changeLabel(assignment.changeId)}</span>
          {facts.map((part) => ` · ${part}`).join("")}
        </span>
      </div>
    </li>
  );
}

export function ConflictList({
  repo,
  at = "",
  connection,
  live,
  frame,
  onSessionInvalid,
}: {
  repo: string;
  /** From the URL: the tab reads live, and says so. */
  at?: string;
  connection: Connection;
  live: Live;
  frame: FrameScheduler;
  onSessionInvalid: () => void;
}) {
  const [model] = useState(
    () =>
      new ConflictsModel(connection, live.operations, live.presence, frame, onSessionInvalid, repo),
  );
  useEffect(() => model.start(), [model]);
  const snapshot = useSyncExternalStore(model.subscribe, model.getSnapshot);
  if (snapshot.fatal) return <ErrorView error={snapshot.fatal} />;
  const rows = snapshot.assignments;
  return (
    <div className="conflicts">
      {at && <p className="notice">Conflicts are read live, not at an operation.</p>}
      {snapshot.error && <ErrorView error={snapshot.error} />}
      <h2>Conflicts{rows && rows.length > 0 && <span className="count">{rows.length}</span>}</h2>
      {rows === null ? (
        <p className="secondary">Reading the conflicts.</p>
      ) : rows.length === 0 ? (
        <p className="empty">No conflict is open.</p>
      ) : (
        <>
          <p className="secondary">
            The resolver queue comes first, in the order resolvers take it.
          </p>
          <ol className="card inbox-list">
            {rows.map((assignment) => (
              <Row
                key={assignment.id}
                repo={repo}
                assignment={assignment}
                subject={snapshot.subjects.get(hexFromEither(assignment.changeId) ?? "")}
              />
            ))}
          </ol>
        </>
      )}
    </div>
  );
}
