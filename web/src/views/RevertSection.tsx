// The landed pane's Revert (R3.47 PR 2): one passkey touch over the
// repository, the destination, the head the page read and the commits, then
// one RevertChange, which proposes the change it makes. Its checks run, but
// it never lands by itself: it lands only on a person's Accept on its own
// proposal page, a second touch, even when its tree passed before (S-354).
// Agent text is rendered as text (S-351).
import { useEffect, useRef, useState } from "react";
import type { Connection } from "../api/connection";
import { isSessionInvalid } from "../api/errors";
import { device, DEVICE_READS } from "../device";
import type { RevertChangeResponse } from "../gen/reef/api/v1/changes_pb";
import { shellQuote } from "../graph/revset";
import { failure, hasPasskeySupport, type Failure } from "../sign/passkey";
import { Copy } from "../ui/Copy";
import { ErrorView } from "../ui/ErrorView";
import { FailureView } from "../ui/FailureView";
import { href, Link } from "../ui/router";
import { NoPasskeysHere } from "./Handoff";
import type { LandedRead } from "./landed-model";
import { landedHref, type LandedParams } from "./landed-route";
import { proposalHref } from "./proposal-route";
import {
  conflictedPaths,
  EXPECTED_COMMIT_MISMATCH,
  REVERT_CONFLICTED,
  REVERT_EMPTY,
  revertOffers,
  runRevert,
  type RevertStep,
} from "./revert-logic";
import { useSigner } from "./SignOff";

type State =
  | { kind: "idle" }
  | { kind: "busy"; step: RevertStep }
  | { kind: "done"; response: RevertChangeResponse }
  | { kind: "failed"; failure: Failure }
  | { kind: "moved"; head: string; failure: Failure };

const STEP_WORDS: Record<RevertStep, string> = {
  touching: "Touch your passkey to revert it.",
  sending: "Making the revert.",
};

const subjectOf = (description: string): string =>
  description.split("\n", 1)[0] || "(no description)";

export function RevertSection({
  params,
  read,
  repo,
  connection,
  onMoved,
  onSessionInvalid,
}: {
  params: LandedParams;
  read: LandedRead;
  /** The repository's id, as the daemon spells it. */
  repo: string;
  connection: Connection;
  /** The destination moved: read it again. */
  onMoved: () => void;
  onSessionInvalid: () => void;
}) {
  const signer = useSigner(connection, onSessionInvalid);
  const [state, setState] = useState<State>({ kind: "idle" });
  const seenRead = useRef(read);
  useEffect(() => {
    if (seenRead.current === read) return;
    seenRead.current = read;
    setState((current) =>
      current.kind === "moved" ? { kind: "failed", failure: current.failure } : current,
    );
  }, [read]);
  const offered = revertOffers(read, params);
  const label = params.dest || read.label;
  // The person has no passkey here, or the start found none: the same words
  // either way (#478).
  const noPasskey = (first: string, destination: string) => {
    const command = `reef revert ${first} --to ${shellQuote(destination)} --propose --repo ${shellQuote(repo)}`;
    return (
      <>
        <p>
          Reverting from the web UI takes a touch of one of your passkeys.{" "}
          <Link to={href("/passkeys")}>Add a passkey</Link>, or run it in a terminal:
        </p>
        <p className="command">
          <code>{command}</code> <Copy text={command} />
        </p>
      </>
    );
  };
  const startNeedsPasskey =
    state.kind === "failed" &&
    state.failure.kind === "daemon" &&
    state.failure.error.reason === "PASSKEY_REQUIRED";

  let body;
  if (offered.kind === "none") {
    body = null;
  } else if (offered.kind === "at") {
    body = (
      <p className="secondary">
        Revert acts on {label} as it is now.{" "}
        <Link to={landedHref({ ...params, at: "" })}>Back to live</Link>
      </p>
    );
  } else if (offered.kind === "no-bookmark") {
    body = <p className="secondary">Reverting needs a local destination bookmark.</p>;
  } else if (device()) {
    body = <p className="secondary">{DEVICE_READS}</p>;
  } else if (!hasPasskeySupport()) {
    body = <NoPasskeysHere />;
  } else if (signer.kind === "loading") {
    body = null;
  } else if (signer.kind === "failed") {
    body = <ErrorView error={signer.error} />;
  } else if (signer.passkeys === 0 || startNeedsPasskey) {
    body = noPasskey(offered.offers[0]?.commits.join(" ") ?? "", offered.destination);
  } else if (state.kind === "done") {
    const change = state.response.change;
    body = change ? (
      <p role="status">
        Proposed{" "}
        <Link to={proposalHref({ repo: params.repo, change: change.changeId })}>
          {subjectOf(change.description)}
        </Link>{" "}
        for {label}. Its checks run now; it lands only when you Accept it on its page.
      </p>
    ) : (
      <p role="status">Proposed the revert for {label}.</p>
    );
  } else {
    const busy = state.kind === "busy";
    const moved = state.kind === "moved" && state.head === offered.head;
    const start = async (commits: string[]) => {
      if (busy) return;
      try {
        const response = await runRevert(
          connection,
          { repoId: repo, destination: offered.destination, head: offered.head, commits },
          (step) => {
            setState({ kind: "busy", step });
          },
        );
        setState({ kind: "done", response });
      } catch (thrown) {
        const failed = failure(thrown);
        if (failed.kind === "daemon" && isSessionInvalid(failed.error)) onSessionInvalid();
        else if (failed.kind === "daemon" && failed.error.reason === EXPECTED_COMMIT_MISMATCH) {
          setState({ kind: "moved", head: offered.head, failure: failed });
          onMoved();
        } else {
          setState({ kind: "failed", failure: failed });
        }
      }
    };
    const failed = state.kind === "failed" ? state.failure : null;
    const refused = failed?.kind === "daemon" ? failed.error : null;
    let outcome = failed ? <FailureView failure={failed} /> : null;
    if (refused?.reason === REVERT_CONFLICTED) {
      const { paths, more } = conflictedPaths(refused);
      outcome = (
        <>
          <p className="error">
            It no longer reverts cleanly on {label}: later changes edited the same lines in these
            files:
          </p>
          <ul className="activity">
            {paths.map((path) => (
              <li key={path} className="mono">
                {path}
              </li>
            ))}
            {more > 0 && <li className="secondary">and {more} more</li>}
          </ul>
          <p className="secondary">
            Ask an agent to revert it in a workspace, where it can resolve them, or run reef revert
            from a terminal after editing them.
          </p>
        </>
      );
    } else if (refused?.reason === REVERT_EMPTY) {
      outcome = <p className="error">Nothing to revert: {label} no longer has these edits.</p>;
    } else if (state.kind === "moved") {
      outcome = (
        <p className="error">
          {label} moved since this page read it.{" "}
          {moved ? "It is being read again." : "It reads again now; revert again."}
        </p>
      );
    } else if (refused?.reason === EXPECTED_COMMIT_MISMATCH) {
      outcome = (
        <p className="error">
          {label} moved since this page read it. It reads again now; revert again.
        </p>
      );
    }
    body = (
      <>
        <p className="secondary">
          A revert is a new change on {label} that takes these edits out. It is proposed and {label}
          &apos;s checks run, but it never lands by itself: it lands only when you Accept it on its
          page with a passkey {label} pins, even if its code passed before.
        </p>
        {busy && <p role="status">{STEP_WORDS[state.step]}</p>}
        {outcome}
        {!moved && (
          <p className="actions">
            {offered.offers.map((offer) => (
              <button
                key={offer.words}
                type="button"
                className="primary"
                disabled={busy}
                onClick={() => void start(offer.commits)}
              >
                {offer.words}
              </button>
            ))}
          </p>
        )}
      </>
    );
  }
  if (body === null) return null;
  return (
    <section className="revert" aria-label="Revert">
      {body}
    </section>
  );
}
