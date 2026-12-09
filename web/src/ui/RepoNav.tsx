// The repository pages' tabs (R2.20; in the app bar since the design pass):
// Smartlog, Workspaces, Map (R3.36), Activity, Landing (R3.34), Conflicts
// (R3.35), Audit (R3.37), Files (R3.38) and Inbox (R3.33, in place of
// R3.31's Proposals), the current one marked; a proposal's page is under the
// Inbox, a conflict's under Conflicts, and a landed history is under Activity
// (R3.47). A read at an operation keeps its `at` across Smartlog, Workspaces,
// Activity, the landed history and Files; the map, the Landing, Conflicts and
// Audit tabs read live, and the inbox is live and first on a phone (R3.40),
// where the row scrolls, with Landing second. The map, Conflicts, Audit and
// Files are on a computer only.
import { activityHref } from "../views/activity-route";
import { auditHref } from "../views/audit-route";
import { conflictsHref } from "../views/conflict-route";
import { filesHref } from "../views/files-route";
import { mapHref } from "../views/map-route";
import { fleetHref } from "../views/fleet-route";
import { pipelineHref } from "../views/pipeline-route";
import { smartlogHref } from "../views/smartlog-route";
import { inboxHref } from "../views/inbox-route";
import {
  ConflictIcon,
  FolderIcon,
  MapIcon,
  GraphIcon,
  HistoryIcon,
  InboxIcon,
  LandingIcon,
  LayersIcon,
  PulseIcon,
} from "./icons";
import { useNarrow } from "./narrow";
import { Link } from "./router";

export type RepoPage =
  | "smartlog"
  | "workspaces"
  | "map"
  | "activity"
  | "landed"
  | "landing"
  | "conflicts"
  | "conflict"
  | "audit"
  | "files"
  | "inbox"
  | "proposal";

export function RepoNav({
  repo,
  current,
  at,
  needs = 0,
}: {
  repo: string;
  current: RepoPage;
  /** Empty when live. */
  at?: string;
  /** Items that need the person now, on the Inbox tab. */
  needs?: number;
}) {
  const narrow = useNarrow();
  const landing = (
    <Link
      key="landing"
      to={pipelineHref({ repo })}
      current={current === "landing" ? "page" : undefined}
    >
      <LandingIcon />
      Landing
    </Link>
  );
  const inbox = (
    <Link
      key="inbox"
      to={inboxHref({ repo })}
      current={current === "inbox" || current === "proposal" ? "page" : undefined}
    >
      <InboxIcon />
      Inbox
      {needs > 0 && (
        <>
          {" "}
          <span className="nav-count">{needs}</span>
        </>
      )}
    </Link>
  );
  return (
    <nav className="repo-nav" aria-label="Repository">
      {narrow && inbox}
      {narrow && landing}
      <Link
        to={smartlogHref({ repo, at: at ?? "" })}
        current={current === "smartlog" ? "page" : undefined}
      >
        <GraphIcon />
        Smartlog
      </Link>
      <Link
        to={fleetHref({ repo, at: at ?? "" })}
        current={current === "workspaces" ? "page" : undefined}
      >
        <LayersIcon />
        Workspaces
      </Link>
      {!narrow && (
        <Link to={mapHref({ repo })} current={current === "map" ? "page" : undefined}>
          <MapIcon />
          Map
        </Link>
      )}
      <Link
        to={activityHref({ repo, at: at ?? "" })}
        current={current === "activity" || current === "landed" ? "page" : undefined}
      >
        <PulseIcon />
        Activity
      </Link>
      {!narrow && (
        <Link
          to={filesHref({ repo, at: at ?? "" })}
          current={current === "files" ? "page" : undefined}
        >
          <FolderIcon />
          Files
        </Link>
      )}
      {!narrow && landing}
      {!narrow && (
        <Link
          to={conflictsHref({ repo })}
          current={current === "conflicts" || current === "conflict" ? "page" : undefined}
        >
          <ConflictIcon />
          Conflicts
        </Link>
      )}
      {!narrow && (
        <Link to={auditHref({ repo })} current={current === "audit" ? "page" : undefined}>
          <HistoryIcon />
          Audit
        </Link>
      )}
      {!narrow && inbox}
    </nav>
  );
}
