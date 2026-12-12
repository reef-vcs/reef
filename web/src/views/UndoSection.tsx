// The activity pane's Undo (R3.47): one passkey touch over the repository and
// the selected operation, then one UndoOperation naming no workspace. An
// operation the daemon never undoes says why instead of offering a button;
// one that later work changed again lists that work, to undo first; one a
// destination's history holds says so once the daemon refuses it, and the
// button goes.
import { useEffect, useState } from "react";
import { client, type Connection } from "../api/connection";
import { isSessionInvalid, reefError, type ReefError } from "../api/errors";
import { device, DEVICE_READS } from "../device";
import {
  OperationService,
  type ListOperationsResponse,
  type Operation,
  type UndoOperationResponse,
} from "../gen/reef/api/v1/operations_pb";
import { failure, hasPasskeySupport, type Failure } from "../sign/passkey";
import { Copy } from "../ui/Copy";
import { useDevMode } from "../ui/dev-mode";
import { ErrorView } from "../ui/ErrorView";
import { FailureView } from "../ui/FailureView";
import { href, Link } from "../ui/router";
import { Time } from "../ui/TimeLabel";
import { operationSentence } from "../ui/words";
import { activityHref } from "./activity-route";
import { NoPasskeysHere } from "./Handoff";
import { useSigner } from "./SignOff";
import {
  landedRefusal,
  laterRequest,
  OPERATION_SUPERSEDED,
  runUndo,
  undoRefusal,
  type UndoStep,
} from "./undo-logic";

type State =
  | { kind: "idle" }
  | { kind: "busy"; step: UndoStep }
  | { kind: "done"; response: UndoOperationResponse }
  | { kind: "failed"; failure: Failure };

const STEP_WORDS: Record<UndoStep, string> = {
  touching: "Touch your passkey to undo it.",
  sending: "Undoing it.",
};

/** The later operations a refused undo names, read once. */
function Later({
  connection,
  repo,
  at,
  operation,
  onSessionInvalid,
}: {
  connection: Connection;
  repo: string;
  at: string;
  operation: Operation;
  onSessionInvalid: () => void;
}) {
  const [later, setLater] = useState<ListOperationsResponse | ReefError | null>(null);
  useEffect(() => {
    const request = laterRequest(operation.repoId, operation);
    if (!request) return;
    let current = true;
    client(connection, OperationService)
      .listOperations(request)
      .then(
        (response) => {
          if (current) setLater(response);
        },
        (thrown: unknown) => {
          const error = reefError(thrown);
          if (isSessionInvalid(error)) onSessionInvalid();
          else if (current) setLater(error);
        },
      );
    return () => {
      current = false;
    };
  }, [connection, operation, onSessionInvalid]);
  if (!laterRequest(operation.repoId, operation)) {
    return <p className="secondary">None found; read the operation log from here.</p>;
  }
  if (later === null) return <p className="secondary">Reading the later operations.</p>;
  if (!("operations" in later)) {
    return (
      <p className="secondary">Reef could not list them.{later.hint ? ` ${later.hint}` : ""}</p>
    );
  }
  if (later.operations.length === 0) {
    return <p className="secondary">None found; read the operation log from here.</p>;
  }
  return (
    <ul className="activity">
      {later.operations.map((o) => (
        <li key={o.id}>
          <Link to={activityHref({ repo, op: o.id, at })} replace>
            <Time at={o.endedAt ?? 0} /> · {operationSentence(o)}
          </Link>
        </li>
      ))}
      {later.nextPageToken && <li className="secondary">and more</li>}
    </ul>
  );
}

export function UndoSection({
  repo,
  at,
  operation,
  connection,
  onSessionInvalid,
}: {
  repo: string;
  at: string;
  operation: Operation;
  connection: Connection;
  onSessionInvalid: () => void;
}) {
  const dev = useDevMode();
  const signer = useSigner(connection, onSessionInvalid);
  const [state, setState] = useState<State>({ kind: "idle" });
  const refusal = undoRefusal(operation);
  const landed =
    state.kind === "failed" && state.failure.kind === "daemon"
      ? landedRefusal(state.failure.error)
      : null;
  const command = `reef undo ${operation.id.slice(0, 16)} --repo ${repo}`;
  const commandLine = (
    <p className="command">
      <code>{command}</code> <Copy text={command} />
    </p>
  );
  // The person has no passkey here, or the start found none: the same
  // words either way (#478).
  const noPasskey = (
    <>
      <p>
        Undoing from the web UI takes a touch of one of your passkeys.{" "}
        <Link to={href("/passkeys")}>Add a passkey</Link>, or run it in a terminal:
      </p>
      {commandLine}
    </>
  );
  const startNeedsPasskey =
    state.kind === "failed" &&
    state.failure.kind === "daemon" &&
    state.failure.error.reason === "PASSKEY_REQUIRED";

  let body;
  if (refusal) {
    body = <p className="secondary">Not undone from here: {refusal}</p>;
  } else if (device()) {
    body = <p className="secondary">{DEVICE_READS}</p>;
  } else if (!hasPasskeySupport()) {
    body = <NoPasskeysHere />;
  } else if (signer.kind === "loading") {
    body = null;
  } else if (signer.kind === "failed") {
    body = <ErrorView error={signer.error} />;
  } else if (signer.passkeys === 0 || startNeedsPasskey) {
    body = noPasskey;
  } else {
    const busy = state.kind === "busy";
    const start = async () => {
      if (busy) return;
      try {
        const response = await runUndo(connection, { operation }, (step) => {
          setState({ kind: "busy", step });
        });
        setState({ kind: "done", response });
      } catch (thrown) {
        const failed = failure(thrown);
        if (failed.kind === "daemon" && isSessionInvalid(failed.error)) onSessionInvalid();
        else setState({ kind: "failed", failure: failed });
      }
    };
    const button = (
      <button type="button" className="primary" disabled={busy} onClick={() => void start()}>
        Undo with a passkey
      </button>
    );
    if (state.kind === "done") {
      const undone = state.response.operation;
      const dependents = state.response.dependents.length;
      body = undone ? (
        <p role="status">
          Undone. <Link to={activityHref({ repo, op: undone.id })}>Open the undo</Link>.
          {at && " It is in the live feed."}
          {dependents > 0 &&
            ` Rebased ${String(dependents)} ${dependents === 1 ? "change" : "changes"} built on it; their owners were told.`}
        </p>
      ) : (
        <p role="status">Nothing to undo: it is already reverted.</p>
      );
    } else if (landed) {
      body = <p className="error">Not undone: {landed}</p>;
    } else {
      const failed = state.kind === "failed" ? state.failure : null;
      const superseded = failed?.kind === "daemon" && failed.error.reason === OPERATION_SUPERSEDED;
      body = (
        <>
          {state.kind === "idle" && (
            <p className="secondary">
              Undo reverts what this operation did, now: what it created goes, what it hid comes
              back, and the bookmarks and working copies it moved go back. Later operations stay.
              Workspaces it moves are snapshotted first, and edits made since are kept.
            </p>
          )}
          {state.kind === "busy" && <p role="status">{STEP_WORDS[state.step]}</p>}
          {superseded && (
            <>
              <p className="error">
                Later operations changed what it did. Undo them first, newest first:
              </p>
              <Later
                connection={connection}
                repo={repo}
                at={at}
                operation={operation}
                onSessionInvalid={onSessionInvalid}
              />
            </>
          )}
          {failed && !superseded && <FailureView failure={failed} />}
          <p>{button}</p>
          {dev && commandLine}
        </>
      );
    }
  }
  return (
    <section className="undo" aria-label="Undo">
      {body}
    </section>
  );
}
