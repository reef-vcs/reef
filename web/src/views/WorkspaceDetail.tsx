// The selected workspace (R2.20): its `GetWorkspace` from the disk scheduler
// (first in its queue, again whenever an operation touches it), or its row
// until that answers; at an operation, `GetWorkspace` at it, without disk.
// All text is plain text: nothing from the API is rendered as HTML.
import { timestampFromMs } from "@bufbuild/protobuf/wkt";
import {
  ChangeStep,
  LifecycleState,
  type MissingDependency as Missing,
  type UndoneOperation as Undone,
} from "../gen/reef/api/v1/lifecycle_pb";
import { OperationKind, SnapshotKind } from "../gen/reef/api/v1/operations_pb";
import type { Presence } from "../gen/reef/api/v1/presence_pb";
import {
  Backend,
  StoreMountMode,
  WatchState,
  WatcherKind,
  WorkspaceState,
  type BaseMove,
  type GetWorkspaceResponse,
  type Lease,
  type Overlap,
} from "../gen/reef/api/v1/workspaces_pb";
import type { DiskResult } from "../fleet/disk";
import type { Ending } from "../live/presence";
import { changeState } from "../state/states";
import { StateBadge } from "../state/StateBadge";
import { Avatar, Identity } from "../ui/Avatar";
import { Copy } from "../ui/Copy";
import { useDevMode } from "../ui/dev-mode";
import { ErrorView } from "../ui/ErrorView";
import { reverseHex, shortId } from "../ui/ids";
import { operationLabel } from "../ui/operation";
import { Link } from "../ui/router";
import { size } from "../ui/size";
import { clock } from "../ui/time";
import { Time as TimeLabel } from "../ui/TimeLabel";
import { Visible } from "../ui/visible";
import { HEALTH_WORDS, operationSentence } from "../ui/words";
import type { WorkspaceRow } from "./fleet-model";
import { activityHref } from "./activity-route";
import { dirOf } from "./files-logic";
import { fleetHref } from "./fleet-route";
import { mapHref } from "./map-route";
import {
  ATTENTION_MEANINGS,
  ATTENTION_WORDS,
  doing,
  ENDING_WORDS,
  type LeaseView,
} from "./fleet-rows";
import { conflictHref } from "./conflict-route";
import { moveCommand } from "./missing-dependency";
import { proposalHref } from "./proposal-route";
import { smartlogHref } from "./smartlog-route";

/** What the workspace's change needs next (#262, ADR 0080), in people's words. */
const STEP_WORDS: Record<ChangeStep, string> = {
  [ChangeStep.UNSPECIFIED]: "unknown",
  [ChangeStep.WORK]: "work; nothing has changed yet",
  [ChangeStep.RESOLVE]: "resolve its conflicts",
  [ChangeStep.DESCRIBE]: "describe the change",
  [ChangeStep.PROPOSE]: "propose the change",
  [ChangeStep.LAND]: "land the proposal",
  [ChangeStep.WAIT]: "wait: the landing service lands it",
  [ChangeStep.REVISE]: "revise it: the proposal was declined",
  [ChangeStep.PUBLISH]: "publish it for review, or release the workspace",
  [ChangeStep.DONE]: "none: the change has landed, was superseded, or is on trunk",
  [ChangeStep.AWAIT_HELP]: "wait: its agent asked a person for help (reef comment answer)",
  [ChangeStep.ASK]: "ask a person: its conflict waits for their go-ahead",
  [ChangeStep.DEPENDENCY]: "move it off a change below that was declined or withdrawn",
};

/** The change below that left review (R3.11, #350), and the command that moves off it. */
function MissingDependency({ repo, missing }: { repo: string; missing: Missing }) {
  const word = missing.state === LifecycleState.WITHDRAWN ? "withdrawn" : "declined";
  const command = moveCommand(missing);
  return (
    <p>
      The change below it,{" "}
      <Link to={proposalHref({ repo, change: missing.changeId })}>
        <span className="mono">{shortId(reverseHex(missing.changeId))}</span>
      </Link>
      , was {word}
      {missing.transition?.reason ? `: ${missing.transition.reason}` : ""}. Move off it with{" "}
      <code>{command}</code> <Copy text={command} />
    </p>
  );
}

/** The undone operation the change was built on (R3.26). */
function UndoneNote({ repo, undone }: { repo: string; undone: Undone }) {
  const who = undone.agent || undone.remoteTokenName || (undone.web ? "the web UI" : "a person");
  return (
    <p>
      The operation{" "}
      <Link to={activityHref({ repo, op: undone.operationId })}>
        <span className="mono">{undone.operationId.slice(0, 12)}</span>
      </Link>{" "}
      below it was undone by {who}, so it was rebased onto{" "}
      <Link to={proposalHref({ repo, change: undone.belowChangeId })}>
        <span className="mono">{shortId(reverseHex(undone.belowChangeId))}</span>
      </Link>{" "}
      without what the operation did
      {undone.conflicted ? ", and it no longer applies" : ""}. Propose it again to clear this.
    </p>
  );
}

const COMMIT_HEX = /^[0-9a-f]{40,64}$/;
const WORKSPACE_ID = /^[0-9a-f]{16}$/;

/** The ids go to a clipboard, so only plain ones go into the command (S-407). */
function diffFromCommand(moved: BaseMove, workspaceId: string): string {
  const from = COMMIT_HEX.test(moved.fromCommitId) ? moved.fromCommitId.slice(0, 12) : "<commit>";
  const workspace = WORKSPACE_ID.test(workspaceId) ? workspaceId : "<workspace>";
  return `reef diff --from ${from} --summary --workspace ${workspace}`;
}

/** Who moved a workspace's change onto a new parent (#424, #530). */
function Mover({ repo, at, moved }: { repo: string; at: string; moved: BaseMove }) {
  return (
    <>
      {moved.byWorkspaceId === "" ? (
        "A write outside a workspace"
      ) : (
        <>
          Workspace{" "}
          <Link to={fleetHref({ repo, at, workspace: moved.byWorkspaceId })} replace>
            <span className="mono">{moved.byWorkspaceId}</span>
          </Link>
        </>
      )}
      {moved.byOwner !== "" && (
        <>
          {" ("}
          <Visible text={moved.byOwner} />
          {")"}
        </>
      )}
    </>
  );
}

/** Another write moved this workspace's change onto a new parent (#424, #530). */
function BaseMoveNote({
  repo,
  at,
  workspaceId,
  moved,
}: {
  repo: string;
  at: string;
  workspaceId: string;
  moved: BaseMove;
}) {
  const times = moved.moves === 1 ? "once" : `${String(moved.moves)} times`;
  const command = diffFromCommand(moved, workspaceId);
  const operation = moved.operationId.slice(0, 12);
  const below = reverseHex(moved.belowChangeId).slice(0, 12);
  const kind =
    moved.kind === OperationKind.UNSPECIFIED
      ? undefined
      : operationLabel({ kind: moved.kind, snapshotKind: SnapshotKind.UNSPECIFIED });
  return (
    <p>
      <Mover repo={repo} at={at} moved={moved} /> moved this change {times}
      {moved.firstAt ? (
        <>
          {" since "}
          <Time at={moved.firstAt} />
        </>
      ) : null}
      {kind === undefined ? (
        <>
          {" (last op "}
          <Link to={activityHref({ repo, op: moved.operationId, at })}>
            <span className="mono">{operation}</span>
          </Link>
          {")"}
        </>
      ) : (
        <>
          {" (last: "}
          {kind} of change{" "}
          <Link to={smartlogHref({ repo, change: moved.belowChangeId, at })}>
            <span className="mono">{below}</span>
          </Link>
          {", op "}
          <Link to={activityHref({ repo, op: moved.operationId, at })}>
            <span className="mono">{operation}</span>
          </Link>
          {")"}
        </>
      )}
      ; see what changed under you: <code>{command}</code> <Copy text={command} />
    </p>
  );
}

function OverlapRow({ repo, at, overlap }: { repo: string; at: string; overlap: Overlap }) {
  return (
    <div>
      {overlap.paths.length === 0 && "a file"}
      {overlap.paths.map((path, i) => {
        const dir = dirOf(path);
        return (
          <span key={path}>
            {i > 0 && ", "}
            <Link to={mapHref({ repo, path: dir === "" ? "" : `${dir}/`, sel: path })}>
              <span className="mono">
                <Visible text={path} />
              </span>
            </Link>
          </span>
        );
      })}
      {overlap.pathCount > overlap.paths.length
        ? ` (+${String(overlap.pathCount - overlap.paths.length)} more)`
        : ""}
      {": "}
      {overlap.workspaceId !== "" ? (
        <>
          workspace{" "}
          <Link
            className="mono"
            to={fleetHref({ repo, at, workspace: overlap.workspaceId })}
            replace
          >
            {shortId(overlap.workspaceId)}
          </Link>
          {overlap.owner !== "" && (
            <>
              {" ("}
              <Visible text={overlap.owner} />
              {")"}
            </>
          )}
        </>
      ) : (
        <>
          change <span className="mono">{shortId(reverseHex(overlap.changeId))}</span> (
          <Visible text={overlap.owner} />)
        </>
      )}
    </div>
  );
}

const PATHS_SHOWN = 20;
const ENDINGS_SHOWN = 10;
const SNAPSHOTS_SHOWN = 10;

const STATES: Partial<Record<WorkspaceState, string>> = {
  [WorkspaceState.ACTIVE]: "active",
  [WorkspaceState.RELEASING]: "releasing",
  [WorkspaceState.RELEASED]: "released",
  [WorkspaceState.RECLAIMED]: "reclaimed",
};

const BACKENDS: Partial<Record<Backend, string>> = {
  [Backend.COPY]: "copy",
  [Backend.APFS]: "APFS clone",
  [Backend.REFLINK]: "reflink",
  [Backend.OVERLAYFS]: "overlayfs",
  [Backend.FUSE_OVERLAYFS]: "fuse-overlayfs",
};

const WATCHERS: Partial<Record<WatcherKind, string>> = {
  [WatcherKind.NOTIFY]: "notify",
  [WatcherKind.WATCHMAN]: "Watchman",
};

const WATCH_STATES: Partial<Record<WatchState, string>> = {
  [WatchState.ATTACHED]: "attached",
  [WatchState.WAITING]: "waiting",
  [WatchState.ATTACHING]: "attaching",
};

const MODES: Partial<Record<StoreMountMode, string>> = {
  [StoreMountMode.SYMLINK]: "symlink",
  [StoreMountMode.BIND]: "bind mount",
};

function seconds(duration: { seconds: bigint; nanos: number } | undefined): string {
  return duration ? `${String(Number(duration.seconds) + duration.nanos / 1e9)} s` : "-";
}

function Time({ at }: { at: Parameters<typeof clock>[0] }) {
  return <TimeLabel at={at} dev="date" />;
}

function LeaseFacts({ lease, view }: { lease: Lease; view: LeaseView | undefined }) {
  const dev = useDevMode();
  return (
    <dl className="facts">
      {dev && (
        <>
          <dt>Lease</dt>
          <dd className="mono">{lease.id}</dd>
        </>
      )}
      <dt>Holder</dt>
      <dd>{dev ? lease.owner : <Identity identity={lease.owner} size="sm" />}</dd>
      <dt>Issued</dt>
      <dd>
        <Time at={lease.issuedAt} />
      </dd>
      <dt>Expires</dt>
      <dd>
        <Time at={lease.expiresAt} />
      </dd>
      <dt>Grace</dt>
      <dd>{seconds(lease.grace)}</dd>
      <dt>Heartbeat</dt>
      <dd>every {seconds(lease.heartbeatEvery)}</dd>
      <dt>Last heartbeat</dt>
      <dd>
        <Time at={lease.lastHeartbeatAt} />
      </dd>
      {view && view.health.word !== "-" && (
        <>
          <dt>Health</dt>
          <dd>
            {dev ? view.health.word : HEALTH_WORDS[view.health.word]}
            {view.health.title && <span className="secondary"> ({view.health.title})</span>}
          </dd>
        </>
      )}
    </dl>
  );
}

export function WorkspaceDetail({
  repo,
  at,
  row,
  result,
  frozenResponse,
  view,
  agents,
  entries,
  endings,
  byEntry,
  frozen,
  remote,
  onMeasure,
}: {
  repo: string;
  /** The operation the page is frozen at, or empty: links keep it. */
  at: string;
  row: WorkspaceRow;
  /** Live: the disk scheduler's answer. */
  result: DiskResult | undefined;
  /** At an operation: `GetWorkspace` at it. */
  frozenResponse: GetWorkspaceResponse | undefined;
  view: LeaseView | undefined;
  agents: string[];
  /** Its live presence entries. */
  entries: Presence[];
  /** Its entries that ended while the page was open. */
  endings: Ending[];
  byEntry: ReadonlyMap<string, string[]>;
  frozen: boolean;
  /** The page is not on loopback: paths are on the daemon's machine. */
  remote: boolean;
  onMeasure: () => void;
}) {
  // The record is the row's, from the last listing: `GetWorkspace` leaves
  // `changed_file_count` unset, and the scheduler's answer may be older. The
  // answer gives only disk, snapshots and the other workspaces on the change.
  const answer = frozen ? frozenResponse : result?.response;
  const response = answer?.workspace?.id === row.id ? answer : undefined;
  const workspace = row.ended?.workspace ?? row.workspace;
  const dev = useDevMode();
  const change = row.change;
  const attention = ATTENTION_WORDS[workspace.attention];
  // The daemon's kept figure (#272), from the listing or a "Measure again".
  const answered = response?.workspace?.disk;
  const listed = workspace.disk;
  const msOf = (t: { seconds: bigint; nanos: number } | undefined) =>
    t ? Number(t.seconds) * 1000 + t.nanos / 1e6 : -1;
  const figure =
    answered && (!listed || msOf(answered.measuredAt) >= msOf(listed.measuredAt))
      ? answered
      : listed;
  const command = `reef ws inspect ${workspace.id}`;
  const lease = view?.lease ?? workspace.lease;
  // ADR 0079 computes no overlap at an operation, and a cached answer is stale once the row ends.
  const overlaps = !frozen && !row.ended && response?.workspace ? response.workspace.overlaps : [];
  const overlapCount = response?.workspace?.overlapCount ?? 0;
  return (
    <div className="detail">
      <h3>
        <span className="mono">{shortId(workspace.id)}</span>{" "}
        <span>{row.ended?.word ?? STATES[workspace.state] ?? "unknown"}</span>
      </h3>
      {attention && (
        <p>
          <strong>{attention}</strong>: {ATTENTION_MEANINGS[workspace.attention]}
        </p>
      )}
      <dl className="facts">
        {dev && (
          <>
            <dt>Id</dt>
            <dd className="mono">{workspace.id}</dd>
          </>
        )}
        <dt>Owner</dt>
        <dd>{dev ? workspace.owner : <Identity identity={workspace.owner} size="sm" />}</dd>
        {workspace.purpose && (
          <>
            <dt>Purpose</dt>
            <dd className="pre-wrap">{workspace.purpose}</dd>
          </>
        )}
        <dt>Created</dt>
        <dd>
          <Time at={workspace.createdAt} />
        </dd>
        <dt>Path</dt>
        <dd>
          <span className="mono">{workspace.path}</span> <Copy text={workspace.path} />
          {remote && <div className="secondary">on the daemon's machine</div>}
        </dd>
        {dev && (
          <>
            <dt>Backend</dt>
            <dd>{BACKENDS[workspace.backend] ?? "-"}</dd>
            <dt>Watcher</dt>
            <dd>
              {WATCHERS[workspace.watcher] ?? "-"}
              {WATCH_STATES[workspace.watchState] &&
                `, ${WATCH_STATES[workspace.watchState] ?? ""}`}
            </dd>
          </>
        )}
        {dev && workspace.remoteTokenId && (
          <>
            <dt>Remote token</dt>
            <dd className="mono">{workspace.remoteTokenId}</dd>
          </>
        )}
        <dt>Agents</dt>
        <dd>
          {agents.length === 0 && <span className="secondary">none reporting</span>}
          {agents.map((name, i) => (
            <span key={name}>
              {i > 0 && ", "}
              <Link to={fleetHref({ repo, at, agent: name })} replace>
                {!dev && (
                  <>
                    <Avatar name={name} size="sm" />{" "}
                  </>
                )}
                {name}
              </Link>
            </span>
          ))}
        </dd>
      </dl>
      <h4>Change</h4>
      <dl className="facts">
        <dt>Change</dt>
        <dd>
          {change && <StateBadge {...changeState(change)} />}{" "}
          {dev ? (
            <>
              <span className="mono">{reverseHex(workspace.changeId)}</span>
              <div className="secondary mono">{workspace.changeId}</div>
            </>
          ) : (
            <span className="mono">{shortId(reverseHex(workspace.changeId))}</span>
          )}
        </dd>
        {dev && (
          <>
            <dt>Commit</dt>
            <dd className="mono">{workspace.commitId}</dd>
          </>
        )}
        {change && (
          <>
            <dt>Description</dt>
            <dd>{change.description.split("\n", 1)[0] || "(no description)"}</dd>
          </>
        )}
        {response && response.otherWorkspacesOnChange.length > 0 && (
          <>
            <dt>Also on it</dt>
            <dd>
              {response.otherWorkspacesOnChange.map((id) => (
                <div key={id}>
                  <Link to={fleetHref({ repo, at, workspace: id })} replace>
                    <span className="mono">{shortId(id)}</span>
                  </Link>
                </div>
              ))}
            </dd>
          </>
        )}
        {overlaps.length > 0 && (
          <>
            <dt>Same files</dt>
            <dd>
              {overlaps.map((overlap) => (
                <OverlapRow
                  key={`${overlap.changeId}\n${overlap.workspaceId}`}
                  repo={repo}
                  at={at}
                  overlap={overlap}
                />
              ))}
              {overlapCount > overlaps.length && (
                <div className="secondary">and {String(overlapCount - overlaps.length)} more</div>
              )}
            </dd>
          </>
        )}
      </dl>
      <p>
        <Link to={smartlogHref({ repo, at, change: workspace.changeId })}>
          Open in the smartlog
        </Link>
        {!frozen && (
          <>
            {" · "}
            <Link to={mapHref({ repo })}>Show on the map</Link>
          </>
        )}
      </p>
      {!row.ended && (
        <>
          <h4>Files and disk</h4>
          <dl className="facts">
            <dt>Files changed</dt>
            <dd>{workspace.changedFileCount ?? "-"}</dd>
            {!frozen && (
              <>
                <dt>Disk</dt>
                <dd>
                  {result?.notMeasurable
                    ? "not measurable: its directory is gone"
                    : figure
                      ? `${size(figure.unsharedBytes ?? figure.trackedBytes + figure.buildBytes)}${figure.unsharedBytes === undefined ? "" : " unshared"}: tracked ${size(figure.trackedBytes)}, build output ${size(figure.buildBytes)}${figure.incomplete ? " (incomplete)" : ""}`
                      : "not measured yet"}
                  {figure?.largest.length ? (
                    <div className="secondary">
                      {figure.largest.map((dir) => `${dir.path} ${size(dir.bytes)}`).join(", ")}
                    </div>
                  ) : null}
                  {figure?.measuredAt && (
                    <div className="secondary">measured {clock(figure.measuredAt).text}</div>
                  )}{" "}
                  <button type="button" onClick={onMeasure}>
                    Measure again
                  </button>
                </dd>
              </>
            )}
          </dl>
          {result?.error && <ErrorView error={result.error} />}
        </>
      )}
      {lease && (
        <>
          <h4>Lease</h4>
          {frozen ? (
            <p>
              Issued <Time at={lease.issuedAt} /> to {lease.owner}. Leases are replayed as issued.
            </p>
          ) : (
            <LeaseFacts lease={lease} view={view} />
          )}
        </>
      )}
      {response && (
        <>
          <h4>Snapshots</h4>
          <p>
            {String(response.snapshotCount)} in all, {String(workspace.localSnapshotCount)} local.
          </p>
          {response.workspace && response.workspace.step !== ChangeStep.UNSPECIFIED && (
            <p>
              Next step: {STEP_WORDS[response.workspace.step]}.
              {(response.workspace.step === ChangeStep.RESOLVE ||
                response.workspace.step === ChangeStep.ASK) && (
                <>
                  {" "}
                  <Link to={conflictHref({ repo, change: response.workspace.changeId })}>
                    Open the conflict
                  </Link>
                </>
              )}
            </p>
          )}
          {response.workspace?.missingDependency && (
            <MissingDependency repo={repo} missing={response.workspace.missingDependency} />
          )}
          {response.workspace?.undoneOperation && (
            <UndoneNote repo={repo} undone={response.workspace.undoneOperation} />
          )}
          {response.workspace?.baseMove && (
            <BaseMoveNote
              repo={repo}
              at={at}
              workspaceId={response.workspace.id}
              moved={response.workspace.baseMove}
            />
          )}
          {(response.workspace?.behindTrunk ?? 0) > 0 && (
            <p>
              Behind trunk by {String(response.workspace?.behindTrunk)}{" "}
              {response.workspace?.behindTrunk === 1 ? "commit" : "commits"}, as of Reef&apos;s last
              fetch; <code>reef rebase</code> brings it up to date.
            </p>
          )}
          <ul className="activity">
            {response.recentSnapshots.slice(0, SNAPSHOTS_SHOWN).map((s) => (
              <li key={s.operationId}>
                {dev ? (
                  <>
                    <Time at={s.takenAt} /> · <span className="mono">{shortId(s.commitId)}</span> ·
                    operation{" "}
                    <Link to={activityHref({ repo, op: s.operationId })} title={s.operationId}>
                      <span className="mono">{shortId(s.operationId)}</span>
                    </Link>
                  </>
                ) : (
                  <>
                    <Time at={s.takenAt} /> ·{" "}
                    <Link to={activityHref({ repo, op: s.operationId })}>See in Activity</Link>
                  </>
                )}
              </li>
            ))}
          </ul>
        </>
      )}
      {workspace.stores.length > 0 && (
        <>
          <h4>Stores</h4>
          <ul className="activity">
            {workspace.stores.map((store) => (
              <li key={store.name}>
                {store.name} at <span className="mono">{store.mount}</span>,{" "}
                {MODES[store.mode] ?? "-"}
                {store.verified ? ", verified" : ", not verified"}
              </li>
            ))}
          </ul>
        </>
      )}
      {!frozen && entries.length > 0 && (
        <>
          <h4>Presence now</h4>
          <ul className="activity">
            {entries.map((p) => (
              <li key={p.id}>
                {(byEntry.get(p.id) ?? [p.agent]).join(", ")} · {doing(p)}
                {p.paths.length > 0 && (
                  <div className="secondary">
                    {p.paths.slice(0, PATHS_SHOWN).join(", ")}
                    {p.paths.length > PATHS_SHOWN &&
                      ` and ${String(p.paths.length - PATHS_SHOWN)} more`}
                  </div>
                )}
                <span className="secondary">
                  {" "}
                  · <TimeLabel at={p.updatedAt} />
                </span>
              </li>
            ))}
          </ul>
        </>
      )}
      {!frozen && endings.length > 0 && (
        <>
          <h4>Ended since you opened</h4>
          <ul className="activity">
            {endings
              .slice(-ENDINGS_SHOWN)
              .reverse()
              .map((e) => (
                <li key={e.presence.id}>
                  {e.presence.agent} · {doing(e.presence)} · {ENDING_WORDS[e.reason]}{" "}
                  <TimeLabel at={timestampFromMs(e.at)} />
                </li>
              ))}
          </ul>
        </>
      )}
      {row.cause && !dev && (
        <p className="secondary">
          Last: {row.cause.agent || "someone"}{" "}
          <Link to={activityHref({ repo, op: row.cause.id })}>{operationSentence(row.cause)}</Link>{" "}
          <TimeLabel at={row.cause.endedAt} />
        </p>
      )}
      {row.cause && dev && (
        <p className="secondary">
          Last: {operationLabel(row.cause)} by {row.cause.agent || "-"} at{" "}
          {clock(row.cause.endedAt).text}, operation{" "}
          <Link to={activityHref({ repo, op: row.cause.id })} title={row.cause.id}>
            <span className="mono">{shortId(row.cause.id)}</span>
          </Link>
        </p>
      )}
      {dev && (
        <p className="command">
          <code>{command}</code> <Copy text={command} />
        </p>
      )}
    </div>
  );
}
