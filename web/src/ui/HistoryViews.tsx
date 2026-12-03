// The switch between the repository's two history views (R3.47): the raw
// operation log and the landed history, both under the Activity tab. It
// keeps `at`, so a person scrubbed to a point sees the other view there too.
import { activityHref } from "../views/activity-route";
import { landedHref } from "../views/landed-route";
import { Link } from "./router";

export function HistoryViews({
  repo,
  current,
  at,
  dest,
}: {
  repo: string;
  current: "activity" | "landed";
  at: string;
  dest?: string;
}) {
  return (
    <nav className="history-views" aria-label="History views">
      <Link to={activityHref({ repo, at })} current={current === "activity" ? "page" : undefined}>
        Operations
      </Link>
      <Link
        to={landedHref({ repo, at, dest: dest ?? "" })}
        current={current === "landed" ? "page" : undefined}
      >
        Landed
      </Link>
    </nav>
  );
}
