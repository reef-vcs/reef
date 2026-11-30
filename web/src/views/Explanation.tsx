// One change's card on the Audit page (R3.37): what Reef recorded about
// the commit that wrote these lines. Every value is plain text (ADR 0047).
import type { ChangeExplanation } from "../gen/reef/api/v1/history_pb";
import { SessionActor } from "../gen/reef/api/v1/identity_pb";
import { TransitionActor } from "../gen/reef/api/v1/lifecycle_pb";
import { PolicyDecision } from "../gen/reef/api/v1/policy_pb";
import { EvidenceResult } from "../gen/reef/api/v1/evidence_pb";
import { outcomeState } from "../state/states";
import { StateBadge } from "../state/StateBadge";
import { Identity } from "../ui/Avatar";
import { shortId } from "../ui/ids";
import { Link } from "../ui/router";
import { Time } from "../ui/TimeLabel";
import { activityHref } from "./activity-route";

const RESULT_WORDS: Record<number, string> = {
  [EvidenceResult.PASS]: "passed",
  [EvidenceResult.FAIL]: "failed",
  [EvidenceResult.ERROR]: "errored",
};

const DECISION_WORDS: Record<number, string> = {
  [PolicyDecision.ALLOW]: "allowed",
  [PolicyDecision.BLOCK]: "blocked",
};

/** The policy decision that let the landing through. */
function decision(explanation: ChangeExplanation): string | undefined {
  const evaluation = explanation.landing?.changes[0]?.evaluation;
  return evaluation ? DECISION_WORDS[evaluation.decision] : undefined;
}

export function Explanation({
  repo,
  explanation,
}: {
  repo: string;
  explanation: ChangeExplanation;
}) {
  const state = outcomeState(explanation.outcome);
  const provenance = explanation.provenance;
  const record = provenance?.latestRecord;
  const landing = explanation.landing;
  const key = record?.identity?.key;
  const actor = key ? (key.actor === SessionActor.HUMAN ? "human" : "agent") : undefined;
  return (
    <article className="audit-card">
      <header>
        <span className="mono">{shortId(explanation.changeId)}</span>{" "}
        <span>{explanation.subject || "(no subject)"}</span>{" "}
        <StateBadge state={state.state} label={state.label} />
      </header>
      <dl className="facts">
        {record ? (
          <>
            <dt>Agent</dt>
            <dd>
              {record.agent || actor || "an agent"}
              {key && (
                <>
                  {" "}
                  as <Identity identity={key.identity} /> ({record.identity?.status || "unbound"})
                </>
              )}
            </dd>
            <dt>Model</dt>
            <dd>{record.context?.model || "-"}</dd>
            <dt>Harness</dt>
            <dd>{record.context?.harness || "-"}</dd>
            <dt>Task</dt>
            <dd>{record.context?.task || "-"}</dd>
          </>
        ) : (
          <>
            <dt>Provenance</dt>
            <dd>written outside a Reef workspace</dd>
            <dt>Author</dt>
            <dd>
              {explanation.author
                ? `${explanation.author.name} <${explanation.author.email}>`
                : "-"}
            </dd>
          </>
        )}
        {explanation.instructions.map((instruction) => (
          <div key={instruction.sha256} className="audit-instruction">
            <dt>Instruction</dt>
            <dd>
              <span className="mono">{instruction.sha256.slice(0, 12)}</span>
              {instruction.comment ? (
                <>
                  {" "}
                  <blockquote>{instruction.comment.text}</blockquote>
                  <span className="secondary">
                    {instruction.comment.author?.actor === TransitionActor.HUMAN
                      ? "human"
                      : "agent"}
                  </span>
                </>
              ) : (
                <span className="secondary"> Text not in Reef</span>
              )}
            </dd>
          </div>
        ))}
        {landing && (
          <>
            <dt>Landing</dt>
            <dd>
              {landing.destination}
              {landing.finishedAt && (
                <>
                  {" "}
                  <Time at={landing.finishedAt} />
                </>
              )}
              {landing.agent && <> by {landing.agent}</>}
              {decision(explanation) && <> ({decision(explanation)})</>}
              {landing.operationId && !landing.operationCollected && (
                <>
                  {" "}
                  <Link to={activityHref({ repo, op: landing.operationId })}>operation</Link>
                </>
              )}
            </dd>
          </>
        )}
        <dt>Evidence</dt>
        <dd>
          {explanation.evidence.length === 0 ? (
            "none pinned"
          ) : (
            <ul className="audit-evidence">
              {explanation.evidence.map((evidence) => (
                <li key={evidence.evidenceId}>
                  {evidence.kind} {RESULT_WORDS[evidence.result] ?? ""}
                  {evidence.identity?.key && (
                    <>
                      {" "}
                      by <Identity identity={evidence.identity.key.identity} />
                    </>
                  )}
                </li>
              ))}
            </ul>
          )}
        </dd>
        <dt>Records</dt>
        <dd>
          {provenance
            ? `${String(provenance.records)} in ${String(provenance.sessionsTotal)} session${
                provenance.sessionsTotal === 1 ? "" : "s"
              }`
            : "-"}
          {provenance && provenance.invalidRecords > 0 && (
            <span className="secondary"> ({String(provenance.invalidRecords)} do not verify)</span>
          )}
        </dd>
      </dl>
    </article>
  );
}
