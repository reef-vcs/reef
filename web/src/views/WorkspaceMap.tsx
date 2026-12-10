// `/repos/<repo>/map` (R3.36): where every active workspace's change is
// under a focus directory, live. Positions come from the read at head, heat
// from presence `EDITING` entries, the last hour's landings from the same
// read, and the warning from ADR 0079's overlap: a pair of active
// workspaces whose changes change the same file. No state color and no
// animation anywhere; every word from the API or presence is drawn as text.
import { useEffect, useMemo, useState, useSyncExternalStore, type CSSProperties } from "react";
import type { Connection } from "../api/connection";
import { joinAgents } from "../fleet/agents";
import { PresenceKind } from "../gen/reef/api/v1/presence_pb";
import type { MapArea, MappedWorkspace } from "../gen/reef/api/v1/workspaces_pb";
import type { FrameScheduler } from "../live/frame";
import type { PresenceStore } from "../live/presence";
import type { Live } from "../live/share";
import { shellQuote } from "../graph/revset";
import { AvatarStack, Identity } from "../ui/Avatar";
import { useNow } from "../ui/clock";
import { Copy } from "../ui/Copy";
import { useDevMode } from "../ui/dev-mode";
import { ErrorView } from "../ui/ErrorView";
import { AlertIcon } from "../ui/icons";
import { reverseHex, shortId } from "../ui/ids";
import { repoName } from "../ui/RepoHeader";
import { Link } from "../ui/router";
import { useElementAnchor } from "../ui/scroll-anchor";
import { Time, timeText } from "../ui/TimeLabel";
import { Visible, visibleText } from "../ui/visible";
import { crumbs, dirOf } from "./files-logic";
import { filesHref } from "./files-route";
import { fleetHref } from "./fleet-route";
import { landedHref } from "./landed-route";
import {
  SHOWN_AREAS,
  SHOWN_PAIRS,
  heat,
  isUnder,
  landedWords,
  pairs,
  rows,
  type Heat,
  type NowWord,
  type Pair,
  type Row,
} from "./map-logic";
import { MapModel } from "./map-model";
import { mapHref, type MapParams } from "./map-route";

/** The directory `file` is in, with its trailing `/`, empty at the root. */
function dirPathOf(file: string): string {
  const dir = dirOf(file);
  return dir === "" ? "" : `${dir}/`;
}

function unique(names: string[]): string[] {
  return [...new Set(names)];
}

/** The shape beside a row's word: a dot, a dashed dot or a square, never a color. */
function NowShape({ word }: { word: Row["now"] }) {
  if (word === "") return null;
  return (
    <svg className="health-shape" viewBox="0 0 10 10" aria-hidden="true" focusable="false">
      {word === "landed" ? (
        <rect
          x="1.5"
          y="1.5"
          width="7"
          height="7"
          rx="1"
          fill="none"
          stroke="currentColor"
          strokeWidth={1.5}
        />
      ) : (
        <circle
          cx="5"
          cy="5"
          r="3.5"
          fill={word === "editing" ? "currentColor" : "none"}
          stroke="currentColor"
          strokeWidth={1.5}
          strokeDasharray={word === "about to edit" ? "2 1.6" : undefined}
        />
      )}
    </svg>
  );
}

/** Every word that applies to `row`, with its agents, for the cell's `title`. */
function nowTitle(row: Row, painted: Heat[], stamped: (at: number) => string): string {
  const under = (path: string) => isUnder(path, row.path);
  const applies = (word: NowWord) => row.now === word || row.also.includes(word);
  const words: string[] = [];
  if (applies("about to edit")) {
    const agents = unique(
      painted.filter((spot) => spot.declared && under(spot.path)).flatMap((spot) => spot.agents),
    );
    words.push(`about to edit${agents.length > 0 ? `: ${agents.join(", ")}` : ""}`);
  }
  if (applies("editing")) {
    const spots = painted.filter((spot) => !spot.declared && under(spot.path));
    const agents = unique(spots.flatMap((spot) => spot.agents));
    const latest = Math.max(0, ...spots.map((spot) => spot.updatedAt));
    words.push(
      `editing${agents.length > 0 ? `: ${agents.join(", ")}` : ""}${latest > 0 ? `, updated ${stamped(latest)}` : ""}`,
    );
  }
  if (applies("landed")) words.push("landed in the last hour");
  return words.join("; ");
}

/** A workspace's areas under `path`, at most `SHOWN_AREAS`, and how many were left out. */
function areasUnder(workspace: MappedWorkspace, path: string): { areas: MapArea[]; more: number } {
  const under = workspace.areas.filter((area) => isUnder(area.path, path));
  return { areas: under.slice(0, SHOWN_AREAS), more: Math.max(0, under.length - SHOWN_AREAS) };
}

/** "1a2b3c4d (ann@host)": a workspace's short id, linking to the Workspaces page. */
function WorkspaceLink({
  repo,
  id,
  owner,
  showOwner = true,
}: {
  repo: string;
  id: string;
  owner: string;
  /** Whether to name the owner beside the id; the detail draws it first. */
  showOwner?: boolean;
}) {
  return (
    <>
      <Link className="mono" to={fleetHref({ repo, workspace: id })}>
        {shortId(id)}
      </Link>
      {showOwner && (
        <>
          {" "}
          (<Visible text={owner} />)
        </>
      )}
    </>
  );
}

/** One overlap of a workspace, as its `reef status` lists it. */
function OverlapLine({
  repo,
  overlap,
}: {
  repo: string;
  overlap: MappedWorkspace["overlaps"][number];
}) {
  const first = overlap.paths[0];
  return (
    <li>
      Also changing{" "}
      {first !== undefined ? (
        <span className="mono">
          <Visible text={first} />
        </span>
      ) : (
        "a file"
      )}
      {overlap.pathCount > overlap.paths.length
        ? ` (+${String(overlap.pathCount - overlap.paths.length)} more)`
        : ""}
      {": "}
      {overlap.workspaceId !== "" ? (
        <>
          workspace <WorkspaceLink repo={repo} id={overlap.workspaceId} owner={overlap.owner} />
        </>
      ) : (
        <>
          change <span className="mono">{reverseHex(overlap.changeId)}</span> (
          <Visible text={overlap.owner} />)
        </>
      )}
    </li>
  );
}

export function WorkspaceMap({
  connection,
  live,
  frame,
  onSessionInvalid,
  params,
}: {
  connection: Connection;
  live: Live;
  frame: FrameScheduler;
  onSessionInvalid: () => void;
  params: MapParams;
}) {
  const [model] = useState(
    () =>
      new MapModel(
        connection,
        live.operations,
        live.presence,
        frame,
        onSessionInvalid,
        params.repo,
        params.path.replace(/\/$/, ""),
      ),
  );
  useEffect(() => model.start(), [model]);
  const snapshot = useSyncExternalStore(model.subscribe, model.getSnapshot);
  const presenceVersion = useSyncExternalStore(
    (listener) => live.presence.subscribe(listener),
    () => live.presence.version,
  );
  const now = useNow();
  const dev = useDevMode();
  /** When the shown map was read, for "as of ... ago". */
  const [held, setHeld] = useState(snapshot.map);
  const [readAt, setReadAt] = useState(now);
  if (snapshot.map !== held) {
    setHeld(snapshot.map);
    setReadAt(now);
  }

  const repoId = snapshot.repository?.id ?? params.repo;
  const focus = params.path;
  const view = useMemo(() => {
    const join = joinAgents(live.presence.entries.values(), repoId);
    const painted = heat(live.presence.entries.values(), repoId, join.byEntry).filter((spot) =>
      isUnder(spot.path, focus),
    );
    const map = snapshot.map;
    const shared = pairs(map?.workspaces ?? []);
    const tree = rows(
      focus,
      map?.workspaces ?? [],
      map?.landed ?? [],
      snapshot.listing,
      painted,
      shared,
    );
    return { painted, shared, tree, version: presenceVersion };
  }, [live.presence, presenceVersion, repoId, focus, snapshot.map, snapshot.listing]);

  const map = snapshot.map;
  const workspaces = map?.workspaces ?? [];
  const byId = new Map(workspaces.map((workspace) => [workspace.workspaceId, workspace] as const));
  const selected = params.sel !== "" ? params.sel : focus;
  const row = view.tree.rows.find((candidate) => candidate.path === selected) ?? view.tree.rows[0];
  const name = repoName(snapshot.repository?.root, params.repo);
  const stamped = (at: number) => timeText(at, now, dev);
  const editingNow = unique(view.painted.flatMap((spot) => spot.agents));
  const keep = (dir: string) => (params.sel !== "" && isUnder(params.sel, dir) ? params.sel : "");

  const register = useElementAnchor(
    view.tree.rows.map((candidate) => candidate.path),
    snapshot.version + view.version,
    params.sel,
  );

  if (snapshot.fatal) {
    return (
      <div className="map">
        <ErrorView error={snapshot.fatal} />
      </div>
    );
  }

  const status: string[] = [
    workspaces.length === 1
      ? "1 workspace changes files here"
      : `${String(map?.workspaceCount ?? 0)} workspaces change files here`,
  ];
  if (!live.presence.synced) status.push("Waiting for presence.");
  else if (editingNow.length > 0) {
    status.push(
      editingNow.length === 1
        ? "1 agent editing now"
        : `${String(editingNow.length)} agents editing now`,
    );
  }
  const landedCount = map?.landedCommitCount ?? 0;
  if (landedCount > 0) {
    status.push(`${landedWords(landedCount, map?.landedCut ?? false)} in the last hour`);
  }

  return (
    <div className="map">
      <h1 className="visually-hidden">{name} · Map</h1>
      <p className="map-status">
        {status.join("; ")}
        {status[status.length - 1]?.endsWith(".") ? "" : "."}{" "}
        {map !== undefined && (
          <span className="secondary">
            As of operation <span className="mono">{shortId(map.atOperation)}</span>,{" "}
            <Time at={readAt} />
          </span>
        )}
      </p>

      {snapshot.error && <ErrorView error={snapshot.error} />}

      {view.shared.length > 0 && (
        <section className="map-pairs" aria-label="Same files">
          <h2>
            <AlertIcon />
            Same files
          </h2>
          <ul>
            {view.shared.slice(0, SHOWN_PAIRS).map((pair: Pair) => (
              <PairLine
                key={`${pair.a.workspaceId}\n${pair.b.workspaceId}`}
                pair={pair}
                repo={params.repo}
                focus={focus}
                dev={dev}
              />
            ))}
          </ul>
          {view.shared.length > SHOWN_PAIRS && (
            <p className="secondary">{String(view.shared.length - SHOWN_PAIRS)} more pairs</p>
          )}
        </section>
      )}

      <nav className="map-crumbs" aria-label="Focus">
        <Link to={mapHref({ repo: params.repo, path: "", sel: keep("") })}>
          <Visible text={name} />
        </Link>
        {crumbs(focus).map((crumb) => (
          <span key={crumb.path}>
            {" / "}
            <Link to={mapHref({ repo: params.repo, path: crumb.path, sel: keep(crumb.path) })}>
              <Visible text={crumb.name} />
            </Link>
          </span>
        ))}
      </nav>

      <div className="files-panes map-panes">
        <div className="map-tree-pane">
          <table className="map-tree" aria-label="Map">
            <thead>
              <tr>
                <th scope="col">Path</th>
                <th scope="col">Workspaces</th>
                <th scope="col">Files</th>
                <th scope="col">Now</th>
              </tr>
            </thead>
            <tbody>
              {view.tree.rows.map((candidate) => {
                const owners = candidate.workspaces.map((id) => byId.get(id)?.owner ?? id);
                const titles = candidate.workspaces.map((id) => {
                  const owner = byId.get(id)?.owner ?? id;
                  return `${owner}, workspace ${shortId(id)}`;
                });
                const title = nowTitle(candidate, view.painted, stamped);
                const rootFocus = candidate.path === focus && focus === "";
                return (
                  <tr
                    key={candidate.path}
                    ref={(element) => {
                      register(candidate.path, element);
                    }}
                    aria-selected={candidate.path === selected}
                    className={`map-row${candidate.dir ? " map-dir" : ""}`}
                  >
                    <td
                      className="map-name"
                      style={{ "--depth": candidate.depth } as CSSProperties}
                    >
                      <Link
                        to={mapHref({
                          repo: params.repo,
                          path: params.path,
                          sel: candidate.path,
                        })}
                        replace
                        title={visibleText(rootFocus ? name : candidate.path)}
                      >
                        <Visible
                          text={
                            rootFocus
                              ? name
                              : `${candidate.name}${candidate.dir && candidate.name !== "" ? "/" : ""}`
                          }
                        />
                      </Link>
                      {candidate.marked && (
                        <>
                          <AlertIcon />
                          <span className="visually-hidden">same files</span>
                        </>
                      )}
                    </td>
                    <td>
                      <AvatarStack names={owners} titles={titles} />
                    </td>
                    <td className="map-count">
                      {/* A landed directory's count is in `rolled` alone, so show the larger. */}
                      {candidate.rolled > 0
                        ? `(${String(Math.max(candidate.files, candidate.rolled))} files)`
                        : candidate.files > 0
                          ? String(candidate.files)
                          : ""}
                    </td>
                    <td className="map-now" title={title === "" ? undefined : visibleText(title)}>
                      <NowShape word={candidate.now} />
                      {candidate.now}
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
          {view.tree.more > 0 && (
            <p className="secondary">
              {String(view.tree.more)} more rows: show a directory to see them
            </p>
          )}
          {workspaces.length === 0 && view.painted.length === 0 && (
            <p className="secondary">No active workspace changes files here.</p>
          )}
        </div>

        <aside className="detail-pane" aria-label="Selection" aria-live="polite">
          {row && (
            <RowDetail
              row={row}
              focus={focus}
              repo={params.repo}
              repoId={repoId}
              presence={live.presence}
              workspaces={workspaces}
              landed={map?.landed ?? []}
              painted={view.painted}
              landedCount={landedCount}
              landedCut={map?.landedCut ?? false}
              dev={dev}
              stamped={stamped}
            />
          )}
        </aside>
      </div>
    </div>
  );
}

/** One pair's line in "Same files". */
function PairLine({
  pair,
  repo,
  focus,
  dev,
}: {
  pair: Pair;
  repo: string;
  focus: string;
  dev: boolean;
}) {
  const first = pair.paths[0];
  const more = pair.pathCount - pair.paths.length;
  const target = first === undefined ? focus : isUnder(first, focus) ? focus : dirPathOf(first);
  return (
    <li>
      <WorkspaceLink repo={repo} id={pair.a.workspaceId} owner={pair.a.owner} /> and{" "}
      <WorkspaceLink repo={repo} id={pair.b.workspaceId} owner={pair.b.owner} /> both change{" "}
      {first !== undefined ? (
        <Link className="mono" to={mapHref({ repo, path: target, sel: first })}>
          <Visible text={first} />
        </Link>
      ) : (
        "a file"
      )}
      {more > 0 ? ` (+${String(more)} more)` : ""}.
      {dev && (
        <>
          {" "}
          {[pair.a, pair.b].map((workspace) => {
            const command = `reef diff -r ${shellQuote(reverseHex(workspace.changeId))}`;
            return (
              <span className="map-command" key={workspace.workspaceId}>
                <code>{command}</code>
                <Copy text={command} />
              </span>
            );
          })}
        </>
      )}
    </li>
  );
}

/** The detail of one row: who is here, what landed, and what to do next. */
function RowDetail({
  row,
  focus,
  repo,
  repoId,
  presence,
  workspaces,
  landed,
  painted,
  landedCount,
  landedCut,
  dev,
  stamped,
}: {
  row: Row;
  focus: string;
  repo: string;
  repoId: string;
  presence: PresenceStore;
  workspaces: MappedWorkspace[];
  landed: MapArea[];
  painted: Heat[];
  landedCount: number;
  landedCut: boolean;
  dev: boolean;
  stamped: (at: number) => string;
}) {
  const here = workspaces.filter((workspace) =>
    workspace.areas.some((area) => isUnder(area.path, row.path)),
  );
  const under = landed.filter((area) => isUnder(area.path, row.path));
  const landedHere = under.slice(0, SHOWN_AREAS);
  const landedMore = Math.max(0, under.length - SHOWN_AREAS);
  const noChange = painted.filter(
    (spot) =>
      isUnder(spot.path, row.path) &&
      !workspaces.some(
        (workspace) =>
          workspace.workspaceId === spot.workspaceId &&
          workspace.areas.some((area) => isUnder(area.path, row.path)),
      ),
  );
  const command =
    row.path === ""
      ? `reef ws map --repo ${shellQuote(repo)}`
      : `reef ws map ${shellQuote(row.path)} --repo ${shellQuote(repo)}`;
  return (
    <div className="map-detail">
      <h2>
        <span className="mono">
          <Visible text={row.path === "" ? "/" : row.path} />
        </span>
      </h2>
      <p>
        {row.dir && row.path !== focus && (
          <>
            <Link to={mapHref({ repo, path: row.path, sel: "" })}>
              Show only this directory
            </Link>{" "}
          </>
        )}
        <Link to={filesHref({ repo, path: row.path })}>Browse files</Link>
      </p>

      {here.length > 0 && (
        <>
          <h3>Workspaces here</h3>
          <ul className="map-here">
            {here.map((workspace) => {
              const { areas, more } = areasUnder(workspace, row.path);
              const mine = painted.filter(
                (spot) =>
                  spot.workspaceId === workspace.workspaceId && isUnder(spot.path, row.path),
              );
              const activity = [...presence.entries.values()].filter(
                (entry) =>
                  entry.repoId === repoId &&
                  entry.kind === PresenceKind.ACTIVITY &&
                  entry.workspaceId === workspace.workspaceId &&
                  entry.activity !== "",
              );
              return (
                <li key={workspace.workspaceId}>
                  <p>
                    <Identity identity={workspace.owner} />{" "}
                    <WorkspaceLink
                      repo={repo}
                      id={workspace.workspaceId}
                      owner={workspace.owner}
                      showOwner={false}
                    />{" "}
                    <Time at={workspace.writtenAt} />
                  </p>
                  {workspace.purpose !== "" && (
                    <p className="secondary">
                      <Visible text={workspace.purpose} />
                    </p>
                  )}
                  {areas.length > 0 && (
                    <ul className="map-areas">
                      {areas.map((area) => (
                        <li key={area.path}>
                          {area.path.endsWith("/") ? (
                            <span className="mono">
                              <Visible text={area.path} /> ({String(area.files)} files)
                            </span>
                          ) : (
                            <Link
                              className="mono"
                              to={filesHref({
                                repo,
                                path: area.path,
                                rev: reverseHex(workspace.changeId),
                              })}
                            >
                              <Visible text={area.path} />
                            </Link>
                          )}
                        </li>
                      ))}
                    </ul>
                  )}
                  {more > 0 && <p className="secondary">and {String(more)} more</p>}
                  {mine.length > 0 && (
                    <p className="secondary">
                      {mine[0]?.declared ? "about to edit" : "editing"}{" "}
                      <span className="mono">
                        <Visible text={unique(mine.map((spot) => spot.path)).join(", ")} />
                      </span>
                      {mine[0]?.updatedAt ? `, updated ${stamped(mine[0].updatedAt)}` : ""}
                    </p>
                  )}
                  {activity.map((entry) => (
                    <p className="secondary" key={entry.id}>
                      <Visible text={entry.activity} />
                    </p>
                  ))}
                  {workspace.overlaps.length > 0 && (
                    <ul className="map-overlaps">
                      {workspace.overlaps.map((overlap) => (
                        <OverlapLine
                          key={`${overlap.changeId}\n${overlap.workspaceId}`}
                          repo={repo}
                          overlap={overlap}
                        />
                      ))}
                    </ul>
                  )}
                  {workspace.overlapCount > workspace.overlaps.length && (
                    <p className="secondary">
                      and {String(workspace.overlapCount - workspace.overlaps.length)} more overlaps
                    </p>
                  )}
                </li>
              );
            })}
          </ul>
        </>
      )}

      {landedHere.length > 0 && (
        <>
          <h3>Landed in the last hour</h3>
          <ul className="map-landed">
            {landedHere.map((area) => (
              <li key={area.path}>
                {area.path.endsWith("/") ? (
                  <span className="mono">
                    <Visible text={area.path} /> ({String(area.files)} files)
                  </span>
                ) : (
                  <Link className="mono" to={filesHref({ repo, path: area.path })}>
                    <Visible text={area.path} />
                  </Link>
                )}
              </li>
            ))}
          </ul>
          {landedMore > 0 && <p className="secondary">and {String(landedMore)} more</p>}
          <p className="secondary">
            {landedWords(landedCount, landedCut)} in the last hour,{" "}
            <Link to={landedHref({ repo })}>which change landed what</Link>.
          </p>
        </>
      )}

      {noChange.length > 0 && (
        <>
          <h3>Editing now, with no change here</h3>
          <ul className="map-editing">
            {noChange.map((spot) => (
              <li key={`${spot.workspaceId}\n${spot.path}`}>
                <span className="mono">
                  <Visible text={spot.path} />
                </span>{" "}
                ({spot.declared ? "about to edit" : "editing"}) by{" "}
                <Visible text={spot.agents.join(", ")} />
              </li>
            ))}
          </ul>
        </>
      )}

      {dev && (
        <p className="map-command">
          <code>
            <Visible text={command} />
          </code>
          <Copy text={command} />
          {here.map((workspace) => {
            const diff = `reef diff -r ${shellQuote(reverseHex(workspace.changeId))}`;
            return (
              <span className="map-command" key={workspace.workspaceId}>
                <code>{diff}</code>
                <Copy text={diff} />
              </span>
            );
          })}
        </p>
      )}
    </div>
  );
}
