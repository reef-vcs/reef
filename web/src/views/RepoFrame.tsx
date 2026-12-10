// The repository pages' frame: one operation window per repository, the
// shared header over it, and the page (the conflicts list and a conflict's
// page since R3.35, the landed history since R3.47, the file browser since
// R3.38, the map since R3.36). Keyed by the repository alone, so the window survives moving
// between the pages and moving `at`.
import { useEffect, useState } from "react";
import type { Connection } from "../api/connection";
import type { FrameScheduler } from "../live/frame";
import type { Live } from "../live/share";
import { OperationWindow } from "../log/window";
import { RepoHeader } from "../ui/RepoHeader";
import type { RepoPage } from "../ui/RepoNav";
import { Activity } from "./Activity";
import { activityParams } from "./activity-route";
import { Audit } from "./Audit";
import { auditParams } from "./audit-route";
import { ConflictPage } from "./Conflict";
import { ConflictList } from "./Conflicts";
import { Files } from "./Files";
import { filesParams } from "./files-route";
import { Fleet } from "./Fleet";
import { fleetParams } from "./fleet-route";
import { Inbox } from "./Inbox";
import { Landed } from "./Landed";
import { mapParams } from "./map-route";
import { landedParams } from "./landed-route";
import { Pipeline } from "./Pipeline";
import { Proposal } from "./Proposal";
import { Smartlog } from "./Smartlog";
import { smartlogParams } from "./smartlog-route";
import { WorkspaceMap } from "./WorkspaceMap";

export function RepoFrame({
  repo,
  page,
  change,
  search,
  connection,
  live,
  frame,
  onSessionInvalid,
}: {
  repo: string;
  page: RepoPage;
  /** On the proposal page, the proposal it opens. */
  change: string;
  search: string;
  connection: Connection;
  live: Live;
  frame: FrameScheduler;
  onSessionInvalid: () => void;
}) {
  const [win] = useState(
    () => new OperationWindow(connection, live.operations, frame, onSessionInvalid, repo),
  );
  useEffect(() => win.start(), [win]);
  const at = new URLSearchParams(search).get("at") ?? "";
  const shared = { connection, live, frame, onSessionInvalid };
  let body;
  if (page === "smartlog") {
    const params = smartlogParams(repo, search);
    // A new operation is a new view; a new revset, limit or selection is
    // not, so a bad revset keeps the last good graph.
    body = <Smartlog key={params.at} {...shared} params={params} />;
  } else if (page === "workspaces") {
    const params = fleetParams(repo, search);
    // A new operation is a new page; a new selection is not.
    body = <Fleet key={params.at} {...shared} params={params} />;
  } else if (page === "proposal") {
    // Proposals are read live: `ListProposals` has no `at_operation`.
    body = <Proposal key={change} {...shared} repo={repo} change={change} />;
  } else if (page === "landing") {
    // The pipeline is read live too: `ListLandings` has no `at_operation`.
    body = <Pipeline {...shared} repo={repo} at={at} />;
  } else if (page === "conflict") {
    // A conflict is read live: `GetConflictAssignment` has no `at_operation`.
    body = <ConflictPage key={change} {...shared} repo={repo} change={change} at={at} />;
  } else if (page === "conflicts") {
    body = <ConflictList {...shared} repo={repo} at={at} />;
  } else if (page === "landed") {
    const params = landedParams(repo, search);
    // A new point or destination is a new read; a new selection is not.
    body = <Landed key={`${params.at}\n${params.dest}`} {...shared} params={params} />;
  } else if (page === "map") {
    const params = mapParams(repo, search);
    // A new focus is a new read; a new selection is not.
    body = <WorkspaceMap key={params.path} {...shared} params={params} />;
  } else if (page === "files") {
    // No key: the file cache is kept across scrub steps.
    body = <Files {...shared} window={win} params={filesParams(repo, search)} />;
  } else if (page === "audit") {
    body = <Audit {...shared} window={win} params={auditParams(repo, search)} />;
  } else if (page === "inbox") {
    const item = new URLSearchParams(search).get("item") ?? "";
    body = <Inbox key={item} {...shared} repo={repo} at={at} item={item} />;
  } else {
    // The feed follows `at` itself, from the window it shares with the scrubber.
    body = <Activity {...shared} window={win} params={activityParams(repo, search)} />;
  }
  return (
    <>
      <RepoHeader
        repo={repo}
        current={page}
        at={at}
        window={win}
        connection={connection}
        live={live}
        onSessionInvalid={onSessionInvalid}
      />
      {body}
    </>
  );
}
