// The proposal view's Tests section (R3.23): what the change did to its
// tests, before the diff. The assertions its removed lines held and the
// skips and focuses it added are called out first, every path and line as
// text (S-358), then the test files by kind and why each is one. "Approve,
// not read": most proposals are judged here, and the lines are one click
// away.
import { useEffect, useState, type ReactNode } from "react";
import { client, type Connection } from "../api/connection";
import { isSessionInvalid, reefError, type ReefError } from "../api/errors";
import { useAgain } from "../api/streams";
import {
  DiffFormat,
  DiffService,
  TestScan,
  type TestChanges,
  type TestFileChange,
  type TestLine,
} from "../gen/reef/api/v1/diff_pb";
import { Copy } from "../ui/Copy";
import { useDevMode } from "../ui/dev-mode";
import { ErrorView } from "../ui/ErrorView";
import { plural } from "../ui/words";
import { lineCounts } from "./proposal-diff";
import { shownName } from "./proposal-behavior";
import {
  calloutWords,
  callsOut,
  hasOldPath,
  kindWords,
  linePath,
  lineWords,
  policyWords,
  scanWords,
  sourceWords,
  summaryWords,
} from "./proposal-tests";

/** One read of a commit's test changes, kept with what it was read for. */
function useTestChanges(
  connection: Connection,
  repo: string,
  commit: string,
  destination: string,
  onSessionInvalid: () => void,
) {
  const key = `${commit}\n${destination}`;
  const [read, setRead] = useState<{ key: string; tests: TestChanges | null } | null>(null);
  const [error, setError] = useState<{ key: string; error: ReefError } | null>(null);
  const again = useAgain(connection, error?.key === key ? error.error : null, false);
  useEffect(() => {
    let current = true;
    client(connection, DiffService)
      .getDiff({
        repo,
        toRevision: commit,
        format: DiffFormat.SUMMARY,
        pageSize: 1,
        tests: true,
        testPolicyRevision: destination,
        skipSnapshot: true,
      })
      .then(
        (response) => {
          if (!current) return;
          setError(null);
          setRead({ key, tests: response.tests ?? null });
        },
        (thrown: unknown) => {
          if (!current) return;
          const failed = reefError(thrown);
          if (isSessionInvalid(failed)) onSessionInvalid();
          else setError({ key, error: failed });
        },
      );
    return () => {
      current = false;
    };
  }, [connection, again, repo, commit, destination, key, onSessionInvalid]);
  const current = read?.key === key ? read : null;
  return {
    ready: current !== null,
    tests: current?.tests ?? null,
    error: error?.key === key ? error.error : null,
  };
}

/** One listed line: its file and line, what it is, and the text. */
function Line({ path, line }: { path: string; line: TestLine }) {
  return (
    <li>
      <bdi className="mono">
        {shownName(path)}:{line.line}
      </bdi>{" "}
      <span className="secondary">{lineWords(line.kind)}</span>{" "}
      <bdi className="mono">
        {shownName(line.text)}
        {line.cut ? "…" : ""}
      </bdi>
    </li>
  );
}

/** One file's rows of `lines`, and how many more the file has than it lists. */
function rows(file: TestFileChange, lines: TestLine[], total: number, side: string): ReactNode[] {
  const more = total - lines.length;
  const path = linePath(file, side === "removed");
  return [
    ...lines.map((line, index) => (
      <Line key={`${file.path}:${side}:${String(index)}`} path={path} line={line} />
    )),
    ...(more > 0
      ? [
          <li key={`${file.path}:${side}:more`} className="secondary">
            and {String(more)} more in this file
          </li>,
        ]
      : []),
  ];
}

/** The removed assertions and added skips, called out above the files. */
function Callout({ tests }: { tests: TestChanges }) {
  const listed = tests.files.filter(callsOut);
  if (listed.length === 0) return null;
  return (
    <div className="test-callout" role="note" aria-label="Removed assertions and skips">
      <p>
        <strong>{calloutWords(tests)}</strong>
      </p>
      <ul className="rules test-lines">
        {listed.flatMap((file) =>
          rows(file, file.removedAssertions, file.assertionsRemoved, "removed"),
        )}
        {listed.flatMap((file) => rows(file, file.skips, file.skipsAdded, "skip"))}
      </ul>
    </div>
  );
}

/** The test files, by kind, with why each is one and whether it was read. */
function Files({ tests }: { tests: TestChanges }) {
  return (
    <ul className="activity" aria-label="Test files">
      {tests.files.map((file) => {
        const scan = scanWords(file.scan);
        return (
          <li key={file.path}>
            {kindWords(file)}{" "}
            {hasOldPath(file) && (
              <>
                <bdi className="mono">{shownName(file.oldPath)}</bdi>{" "}
              </>
            )}
            <bdi className="mono">{shownName(file.path)}</bdi>{" "}
            <span className="secondary">{sourceWords(file)}</span>
            {file.scan === TestScan.SCANNED ? (
              <span className="secondary"> {lineCounts(file.linesAdded, file.linesRemoved)}</span>
            ) : scan ? (
              <span className="secondary"> {scan}</span>
            ) : null}
            {file.movedOut && (
              <span className="secondary">
                {" "}
                moved out of the test paths: its tests may no longer run
              </span>
            )}
          </li>
        );
      })}
    </ul>
  );
}

export function ProposalTests({
  connection,
  repo,
  commit,
  destination,
  onSessionInvalid,
}: {
  connection: Connection;
  repo: string;
  commit: string;
  destination: string;
  onSessionInvalid: () => void;
}) {
  const dev = useDevMode();
  const { ready, tests, error } = useTestChanges(
    connection,
    repo,
    commit,
    destination,
    onSessionInvalid,
  );
  const command = `reef diff -r ${commit} --tests`;
  return (
    <section className="proposal-section" aria-labelledby="proposal-tests">
      <h3 id="proposal-tests">Tests</h3>
      {error ? (
        <ErrorView error={error} />
      ) : !ready ? (
        <p className="secondary">Reading the test changes.</p>
      ) : !tests ? (
        <p className="secondary">The test changes could not be read.</p>
      ) : (
        <>
          <p>{summaryWords(tests)}</p>
          {tests.files.some(callsOut) && <Callout tests={tests} />}
          {tests.files.length > 0 && <Files tests={tests} />}
          {tests.filesTotal > tests.files.length && (
            <p className="secondary">
              and {plural(tests.filesTotal - tests.files.length, "more test file")}
            </p>
          )}
          {dev && (
            <p className="secondary">
              <span className="command">
                <code>{command}</code> <Copy text={command} />
              </span>
            </p>
          )}
          <p className="secondary">{policyWords(tests.policy, destination)}</p>
        </>
      )}
    </section>
  );
}
