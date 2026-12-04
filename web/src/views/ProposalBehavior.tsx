// A behavioral diff's outcome changes under its evidence row (R3.22): the
// counts against its base tree, the tests the object lists, and how many
// more its report holds. Test names render as text, each isolated so a
// name's direction marks cannot reorder the words beside it.
import type { Evidence } from "../gen/reef/api/v1/evidence_pb";
import { Copy } from "../ui/Copy";
import { useDevMode } from "../ui/dev-mode";
import { plural } from "../ui/words";
import { behaviorSentence, changeWords, MAX_LISTED, reportDigest } from "./proposal-behavior";

export function ProposalBehavior({
  evidence,
  from,
}: {
  evidence: Evidence;
  from?: string | undefined;
}) {
  const dev = useDevMode();
  const behavior = evidence.behavior;
  if (!behavior) return null;
  const listed = behavior.changes.slice(0, MAX_LISTED);
  const more = behavior.changesTotal - listed.length;
  const digest = reportDigest(evidence);
  const command = digest && `reef evidence artifact read ${digest}`;
  return (
    <>
      <p className="secondary">{behaviorSentence(behavior, from)}</p>
      {listed.length > 0 && (
        <ul className="rules" aria-label="Test outcome changes">
          {listed.map((change) => (
            <li key={change.test}>
              <bdi className="mono">{change.test}</bdi>{" "}
              <span className="secondary">{changeWords(change)}</span>
            </li>
          ))}
        </ul>
      )}
      {more > 0 && (
        <p className="secondary">
          {listed.length > 0
            ? `and ${more.toLocaleString("en-US")} more`
            : plural(more, "changed test")}{" "}
          in its report
          {dev && command && (
            <span className="command">
              {" "}
              <code>{command}</code> <Copy text={command} />
            </span>
          )}
        </p>
      )}
    </>
  );
}
