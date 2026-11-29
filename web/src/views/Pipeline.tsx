// The landing page (R3.34): what is in flight, what is queued in the order it
// lands, and what finished in the last day, batches as units. Read live from
// the daemon and the shared streams; every string an agent or a policy wrote
// is rendered as text, never HTML (S-314).
import { Fragment, useEffect, useState, useSyncExternalStore, type ReactNode } from "react";
import type { Connection } from "../api/connection";
import { AutomaticState } from "../gen/reef/api/v1/changes_pb";
import {
  TrialResult,
  type BatchMember,
  type BatchTrial,
  type Landing,
  type LandingBatch,
} from "../gen/reef/api/v1/landing_pb";
import { JobState } from "../gen/reef/api/v1/executor_pb";
import { PresenceKind, type Presence } from "../gen/reef/api/v1/presence_pb";
import type { FrameScheduler } from "../live/frame";
import type { Ending } from "../live/presence";
import type { Live } from "../live/share";
import { StateBadge } from "../state/StateBadge";
import type { Labelled } from "../state/states";
import { useNow } from "../ui/clock";
import { Copy } from "../ui/Copy";
import { ErrorView } from "../ui/ErrorView";
import { Fold } from "../ui/Fold";
import { useNarrow } from "../ui/narrow";
import { Link } from "../ui/router";
import { Time } from "../ui/TimeLabel";
import { plural } from "../ui/words";
import { activityHref } from "./activity-route";
import { inboxHref } from "./inbox-route";
import {
  NO_EXECUTOR_AFTER_MS,
  QUEUE_SHOWN,
  batchStage,
  memberStage,
  ms,
  openTrial,
  pipeline,
  type Pipeline as Shape,
} from "./pipeline-logic";
import { TRIAL_RESULT_WORDS, agentWords, jobWords, priorityWords } from "./pipeline-words";
import { PipelineModel } from "./pipeline-model";
import { changeLabel } from "./proposal-words";
import { proposalHref } from "./proposal-route";

/** A job's live entry, or the newest ending this tab saw. */
type JobLookup = (jobId: string) => { entry: Presence | undefined; ending: Ending | undefined };

/** Its parts joined as the app joins a row's facts. */
function joined(parts: ReactNode[]): ReactNode {
  return parts.map((part, index) => (
    <Fragment key={index}>
      {index > 0 ? " · " : null}
      {part}
    </Fragment>
  ));
}

/** A change's first description line, or its label when the read did not describe it. */
function subjectOf(subjects: ReadonlyMap<string, string>, changeId: string): string {
  const subject = subjects.get(changeId);
  if (subject === undefined) return changeLabel(changeId);
  return subject || "(no description)";
}

function labelOf(changeId: string): ReactNode {
  return <span className="mono">{changeLabel(changeId)}</span>;
}

/** A trial's words in `Tested:`, with the kinds it needed after a failure. */
function trialWords(trial: BatchTrial, members: number): string {
  const words = `${String(trial.prefix)} of ${String(members)} ${TRIAL_RESULT_WORDS[trial.result]}`;
  if (trial.result !== TrialResult.FAILED && trial.result !== TrialResult.UNAVAILABLE) {
    return `prefix ${words}`;
  }
  const kinds = [...new Set(trial.needs.map((need) => need.kind))].join(", ");
  return kinds ? `prefix ${words} (${kinds})` : `prefix ${words}`;
}

/** One queued change or batch member: the inbox's row, with a stage. */
function Row({
  repo,
  changeId,
  stage,
  subject,
  parts,
}: {
  repo: string;
  changeId: string;
  stage: Labelled;
  subject: string;
  parts: ReactNode[];
}) {
  return (
    <li className="inbox-row pipeline-row">
      <span className="pipeline-stage">
        <StateBadge state={stage.state} label={stage.label} />
      </span>
      <div className="inbox-row-text">
        <Link to={proposalHref({ repo, change: changeId })} className="name-link">
          {subject}
        </Link>
        <span className="secondary">{joined(parts)}</span>
      </div>
    </li>
  );
}

function JobLine({ lookup, jobId }: { lookup: JobLookup; jobId: string }) {
  const { entry, ending } = lookup(jobId);
  return <span>{jobWords(entry, ending, jobId)}</span>;
}

/** One batch as a card: its badge, its trial, its tested prefixes and its members. */
function BatchCard({
  repo,
  batch,
  shape,
  subjects,
  lookup,
  open,
}: {
  repo: string;
  batch: LandingBatch;
  shape: Shape;
  subjects: ReadonlyMap<string, string>;
  lookup: JobLookup;
  open: boolean;
}) {
  const now = useNow();
  const stage = batchStage(batch);
  const trial = openTrial(batch);
  const members = batch.members.length;
  const tested = batch.trials.filter((entry) => entry.result !== TrialResult.UNSPECIFIED);
  const hint =
    open &&
    trial !== undefined &&
    trial.jobIds.length > 0 &&
    ms(trial.createdAt) <= now - NO_EXECUTOR_AFTER_MS &&
    trial.jobIds.every((jobId) => lookup(jobId).entry?.job?.state === JobState.QUEUED);
  return (
    <div className="card pipeline-batch">
      <p>
        <StateBadge state={stage.state} label={stage.label} />{" "}
        <span className="mono" title={batch.id}>
          {batch.id.slice(0, 12)}
        </span>
        {` onto ${batch.destination}`}
        {open ? (
          <>
            {" · formed "}
            <Time at={batch.createdAt} />
            {batch.checks === "proposal" && " · checks on each change's own tree"}
          </>
        ) : (
          <>
            {` · ${String(batch.landedCount)} of ${String(members)} landed`}
            {" · finished "}
            <Time at={batch.finishedAt} />
          </>
        )}
      </p>
      {trial && (
        <p>
          {`Testing prefix ${String(trial.prefix)} of ${String(members)}`}
          {trial.jobIds.length > 0 && (
            <>
              {" · "}
              {joined(
                trial.jobIds.map((jobId) => <JobLine key={jobId} lookup={lookup} jobId={jobId} />),
              )}
            </>
          )}
          {!trial.commitId && " · the evidence is already on this tree"}
        </p>
      )}
      {tested.length > 0 && (
        <p>{`Tested: ${tested.map((entry) => trialWords(entry, members)).join(" · ")}`}</p>
      )}
      {batch.message && <p className="secondary">{batch.message}</p>}
      {!open && batch.operationId && !batch.operationCollected && (
        <p>
          <Link to={activityHref({ repo, op: batch.operationId })}>
            {`Operation ${batch.operationId.slice(0, 12)}`}
          </Link>
        </p>
      )}
      {hint && (
        <p className="secondary">
          No executor has claimed its checks yet. Run <code>reef executor run</code>{" "}
          <Copy text="reef executor run" />
        </p>
      )}
      <ol className="inbox-list">
        {batch.members.map((member) => {
          const landing = shape.landings.get(member.landingId);
          return (
            <MemberRow
              key={`${String(member.position)}:${member.landingId}`}
              repo={repo}
              batch={batch}
              member={member}
              landing={landing}
              subject={subjectOf(subjects, member.changeId)}
              destinations={shape.destinations}
            />
          );
        })}
      </ol>
    </div>
  );
}

function MemberRow({
  repo,
  batch,
  member,
  landing,
  subject,
  destinations,
}: {
  repo: string;
  batch: LandingBatch;
  member: BatchMember;
  landing: Landing | undefined;
  subject: string;
  destinations: boolean;
}) {
  const parts: ReactNode[] = [
    labelOf(member.changeId),
    `${String(member.position)} of ${String(batch.members.length)}`,
  ];
  if (landing) parts.push(priorityWords(landing), agentWords(landing));
  if (destinations) parts.push(` onto ${batch.destination}`);
  return (
    <Row
      repo={repo}
      changeId={member.changeId}
      stage={memberStage(batch, member)}
      subject={subject}
      parts={parts.filter((part) => part !== "")}
    />
  );
}

/** A queued landing outside every open batch. */
function QueueRow({
  repo,
  landing,
  shape,
  subjects,
}: {
  repo: string;
  landing: Landing;
  shape: Shape;
  subjects: ReadonlyMap<string, string>;
}) {
  const change = landing.changes[0];
  if (!change) return null;
  const parts: ReactNode[] = [
    labelOf(change.changeId),
    priorityWords(landing),
    agentWords(landing),
  ];
  parts.push(
    <>
      queued <Time at={landing.createdAt} />
    </>,
  );
  if (shape.destinations) parts.push(` onto ${landing.destination}`);
  const stack = shape.stacks.get(landing.stack || landing.id) ?? 1;
  if (stack > 1) parts.push(`stack of ${String(stack)}`);
  return (
    <Row
      repo={repo}
      changeId={change.changeId}
      stage={{
        state: "queued",
        label: landing.batchId ? "requeued" : "queued",
      }}
      subject={subjectOf(subjects, change.changeId)}
      parts={parts.filter((part) => part !== "")}
    />
  );
}

export function Pipeline({
  repo,
  at,
  connection,
  live,
  frame,
  onSessionInvalid,
}: {
  repo: string;
  /** From the URL: the page reads live, and says so. */
  at?: string;
  connection: Connection;
  live: Live;
  frame: FrameScheduler;
  onSessionInvalid: () => void;
}) {
  const [model] = useState(
    () =>
      new PipelineModel(connection, live.operations, live.presence, frame, onSessionInvalid, repo),
  );
  useEffect(() => model.start(), [model]);
  const snapshot = useSyncExternalStore(model.subscribe, model.getSnapshot);
  useSyncExternalStore(
    (listener) => live.presence.subscribe(listener),
    () => live.presence.version,
  );
  const narrow = useNarrow();
  if (snapshot.fatal) return <ErrorView error={snapshot.fatal} />;
  const read = snapshot.read;
  const shape = read ? pipeline(read.queued, read.batches) : null;
  const subjects = read?.subjects ?? new Map<string, string>();
  const repoId = snapshot.repository?.id ?? repo;
  const lookup: JobLookup = (jobId) => {
    for (const entry of live.presence.entries.values()) {
      if (
        entry.kind === PresenceKind.JOB &&
        entry.repoId === repoId &&
        entry.job?.jobId === jobId
      ) {
        return { entry, ending: undefined };
      }
    }
    let ending: Ending | undefined;
    for (const candidate of live.presence.endings.values()) {
      if (candidate.presence.repoId !== repoId) continue;
      if (candidate.presence.job?.jobId !== jobId) continue;
      if (!ending || candidate.at > ending.at) ending = candidate;
    }
    return { entry: undefined, ending };
  };
  const automatic = [...live.presence.entries.values()].filter(
    (entry) =>
      entry.repoId === repoId &&
      entry.kind === PresenceKind.AUTOMATIC &&
      (entry.automatic?.state === AutomaticState.WAITING ||
        entry.automatic?.state === AutomaticState.NO_EXECUTOR),
  ).length;
  return (
    <div className="pipeline">
      {at && <p className="notice">The landing pipeline is read live, not at an operation.</p>}
      {snapshot.error && <ErrorView error={snapshot.error} />}
      {!shape ? (
        <p className="secondary">Reading the landing queue.</p>
      ) : (
        <>
          <Fold title="In flight" count={undefined} folded={false}>
            {shape.open.length === 0 ? (
              <p className="secondary">No batch is landing.</p>
            ) : (
              shape.open.map((batch) => (
                <BatchCard
                  key={batch.id}
                  repo={repo}
                  batch={batch}
                  shape={shape}
                  subjects={subjects}
                  lookup={lookup}
                  open
                />
              ))
            )}
          </Fold>
          <Fold title="Queued" count={shape.queue.length} folded={false}>
            {automatic > 0 && (
              <p className="secondary">
                {`${plural(automatic, "proposal")} ${automatic === 1 ? "waits for its" : "wait for their"} own checks before they can queue. `}
                <Link to={inboxHref({ repo })}>Inbox</Link>
              </p>
            )}
            {shape.queue.length === 0 ? (
              <p className="secondary">Nothing is queued.</p>
            ) : (
              <>
                <p className="secondary">
                  The next batch takes these from the top, up to its policy's batch_max.
                </p>
                <ol className="inbox-list">
                  {shape.queue.slice(0, QUEUE_SHOWN).map((landing) => (
                    <QueueRow
                      key={landing.id}
                      repo={repo}
                      landing={landing}
                      shape={shape}
                      subjects={subjects}
                    />
                  ))}
                </ol>
                {shape.queue.length > QUEUE_SHOWN && (
                  <p className="secondary">{`And ${String(shape.queue.length - QUEUE_SHOWN)} more queued.`}</p>
                )}
              </>
            )}
          </Fold>
          <Fold title="Recent" count={undefined} folded={narrow}>
            {shape.recent.length === 0 ? (
              <p className="secondary">No batch finished in the last day.</p>
            ) : (
              shape.recent.map((batch) => (
                <BatchCard
                  key={batch.id}
                  repo={repo}
                  batch={batch}
                  shape={shape}
                  subjects={subjects}
                  lookup={lookup}
                  open={false}
                />
              ))
            )}
          </Fold>
        </>
      )}
    </div>
  );
}
