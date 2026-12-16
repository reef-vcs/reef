// The proposal page (R3.31) over an in-memory daemon
// and a fake authenticator: the reads in the page's order, a definition
// expanded to its lines, Accept (one touch, then a landing request for the
// reviewed commit), Decline (a reason, at the commit shown), a note and an
// instruction confirmed, an amended proposal holding its actions, and the
// tab's list held in place.
import { create } from "@bufbuild/protobuf";
import { timestampFromMs } from "@bufbuild/protobuf/wkt";
import { Code } from "@connectrpc/connect";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  AutomaticState,
  AutomaticStatusSchema,
  ChangeSchema,
  ProposalDependencySchema,
} from "../gen/reef/api/v1/changes_pb";
import { CommentKind, HelpState, InstructionState } from "../gen/reef/api/v1/comment_event_pb";
import { CommentSchema, WebhookState } from "../gen/reef/api/v1/comments_pb";
import {
  EvidenceResult,
  EvidenceSchema,
  TestOutcome,
  type Evidence,
} from "../gen/reef/api/v1/evidence_pb";
import { reverseHex } from "../ui/ids";
import { setDevMode } from "../ui/dev-mode";
import {
  GetDiffResponseSchema,
  SymbolChangeKind,
  SymbolCoverage,
  TestChangesSchema,
  TestLineKind,
  TestPathSource,
  TestPolicySchema,
  TestPolicyState,
  TestScan,
} from "../gen/reef/api/v1/diff_pb";
import { FileChangeKind } from "../gen/reef/api/v1/files_pb";
import { LifecycleState, TransitionActor } from "../gen/reef/api/v1/lifecycle_pb";
import {
  PolicyCachedTreeSchema,
  PolicyDecision,
  PolicyDiagnosticSchema,
  PolicyEarlierVersionSchema,
  PolicyRuleKind,
  PolicyRuleResultSchema,
  PolicyRuleStatus,
  PolicySelectionSchema,
  PolicyUnboundEvidenceSchema,
} from "../gen/reef/api/v1/policy_pb";
import { PresenceKind } from "../gen/reef/api/v1/presence_pb";
import { OperationStore } from "../live/operations";
import { PresenceStore } from "../live/presence";
import type { Live } from "../live/share";
import {
  daemonError,
  immediateFrames,
  operation,
  operationsFrame,
  presenceFrame,
  settle,
} from "../test/fakes";
import { DEVICE_READS } from "../device";
import { passkey } from "../test/identity-daemon";
import { paired } from "../test/paired";
import {
  CHANGE,
  COMMIT,
  PARENT,
  PARENT_TREE,
  proposal,
  ProposalDaemon,
  REPO,
  TREE,
} from "../test/proposal-daemon";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "../test/testing-library";
import { installAuthenticator, removeAuthenticator } from "../test/webauthn";
import { Proposal } from "./Proposal";
import { MOVED_AFTER_SIGNING } from "./proposal-actions";
import { BEHAVIORAL_DIFF_MEDIA } from "./proposal-behavior";
import { POLL_MS } from "./proposal-model";

afterEach(() => {
  cleanup();
  removeAuthenticator();
  setDevMode(false);
});

async function flush() {
  await act(async () => {
    await settle(40);
  });
}

function live() {
  const operations = new OperationStore(immediateFrames);
  operations.applyFrame(operationsFrame({ live: true, cursor: "c0" }));
  const presence = new PresenceStore(immediateFrames);
  presence.applyFrame(presenceFrame([], true));
  let cursor = 1;
  let reported = 1;
  return {
    live: { operations, presence } as unknown as Live,
    /** The daemon replaces the proposal's AUTOMATIC entry (R3.33). */
    judged: () => {
      presence.applyFrame(
        presenceFrame([
          {
            id: "auto1",
            kind: PresenceKind.AUTOMATIC,
            repoId: REPO,
            changeId: CHANGE,
            updatedAt: timestampFromMs(1_795_000_000_000 + reported++),
          },
        ]),
      );
    },
    push: () => {
      operations.applyFrame(
        operationsFrame({
          operations: [operation(`op${String(cursor)}`, REPO, 1_795_000_000_000 + cursor)],
          live: true,
          cursor: `c${String(cursor++)}`,
        }),
      );
    },
  };
}

function daemonWithDiff(): ProposalDaemon {
  const daemon = new ProposalDaemon();
  daemon.passkeys = [passkey(daemon.arsood, "MacBook Touch ID", 1)];
  const entry = daemon.entries[0];
  if (entry) {
    entry.automatic = create(AutomaticStatusSchema, {
      state: AutomaticState.NEEDS,
      missing: [{ kind: "signoff" }],
      missingTotal: 1,
      reason: "policy",
    });
  }
  daemon.evaluation.decision = PolicyDecision.BLOCK;
  daemon.evaluation.rules = [
    create(PolicyRuleResultSchema, {
      name: "verified",
      kind: PolicyRuleKind.SIGNOFF,
      status: PolicyRuleStatus.UNSATISFIED,
      signoff: { identities: ["arsood"], count: 1, have: 0, presence: "user_verified" },
    }),
  ];
  daemon.diff = create(GetDiffResponseSchema, {
    totalFiles: 2,
    symbolSummary: { changed: 2, filesCovered: 1, filesUnsupported: 1 },
    files: [
      {
        change: { path: "README.md" },
        linesAdded: 1,
        symbols: { coverage: SymbolCoverage.UNSUPPORTED },
      },
      {
        change: { path: "src/lease.rs" },
        linesAdded: 4,
        linesRemoved: 1,
        symbols: {
          coverage: SymbolCoverage.COVERED,
          changes: [
            {
              kind: SymbolChangeKind.CHANGED,
              symbol: "rust . . Lease#",
              name: "Lease",
              nestedOnly: true,
            },
            {
              kind: SymbolChangeKind.CHANGED,
              symbol: "rust . . Lease#renew().",
              name: "renew",
              enclosingSymbol: "rust . . Lease#",
              linesAdded: 4,
              linesRemoved: 1,
            },
          ],
        },
      },
    ],
  });
  daemon.expand = (request) =>
    create(GetDiffResponseSchema, {
      files: [
        {
          change: { path: request.paths[0] ?? "" },
          hunks: [
            {
              oldStart: 7,
              oldLines: 1,
              newStart: 7,
              newLines: 2,
              lines: "-old\n+renewed\n+again\n",
            },
          ],
          symbols: {
            coverage: SymbolCoverage.COVERED,
            changes: [
              {
                symbol: "rust . . Lease#renew().",
                callSiteCount: 1,
                callSites: [{ path: "src/main.rs", range: { startLine: 3 } }],
              },
            ],
          },
        },
      ],
    });
  return daemon;
}

async function open(daemon: ProposalDaemon) {
  const stream = live();
  render(
    <Proposal
      repo={REPO}
      change={CHANGE}
      connection={daemon.connection()}
      live={stream.live}
      frame={immediateFrames}
      onSessionInvalid={vi.fn()}
    />,
  );
  await flush();
  return stream;
}

/** A behavioral diff with the brief's example counts and two listed tests. */
function behavioralDiff(
  fields: { current?: boolean; treeId?: string; baseTreeId?: string } = {},
): Evidence {
  return create(EvidenceSchema, {
    evidenceId: "d".repeat(64),
    treeId: TREE,
    kind: "behavioral-diff",
    result: EvidenceResult.FAIL,
    current: true,
    artifacts: [
      { name: "behavioral-diff.json", sha256: "a".repeat(64), mediaType: BEHAVIORAL_DIFF_MEDIA },
    ],
    behavior: {
      baseTreeId: fields.baseTreeId ?? PARENT_TREE,
      tests: 414,
      baseTests: 412,
      newlyFailing: 1,
      newlyPassing: 1,
      added: 3,
      removed: 1,
      unchanged: 409,
      changes: [
        {
          test: "reef-lib::jj_writes::tree_files_lists_what_the_filter_keeps",
          before: TestOutcome.PASS,
          after: TestOutcome.FAIL,
        },
        {
          test: "reef-lib::jj_writes::old_listing",
          before: TestOutcome.PASS,
          after: TestOutcome.ABSENT,
        },
      ],
      changesTotal: 6,
    },
    ...fields,
  });
}

const button = (name: string | RegExp) => screen.getByRole<HTMLButtonElement>("button", { name });

describe("the proposal page", () => {
  it("reads intent, then evidence, then the symbol diff, and expands a definition to its lines", async () => {
    installAuthenticator();
    const daemon = daemonWithDiff();
    await open(daemon);
    expect(screen.getByRole("heading", { level: 2 }).textContent).toContain(
      "Fix the lease renewal race",
    );
    expect(screen.getByText("Needs a sign-off.")).toBeTruthy();
    const headings = screen.getAllByRole("heading", { level: 3 }).map((h) => h.textContent);
    expect(headings).toEqual(["Intent", "Evidence", "Tests", "What changed", "Comments"]);
    expect(screen.getByText("Renew before the grace ends.")).toBeTruthy();
    expect(screen.getByText("The policy blocks it.")).toBeTruthy();
    expect(screen.getByText(/sign-offs 0 of 1, user verified/)).toBeTruthy();

    // The covered file first, its method nested under its class.
    const files = screen.getAllByRole("region").filter((r) => r.classList.contains("diff-file"));
    expect(files.map((f) => f.getAttribute("aria-label"))).toEqual(["src/lease.rs", "README.md"]);
    expect(within(files[1] ?? document.body).getByText(/By lines: no symbol index/)).toBeTruthy();
    // The Tests section reads getDiff too (R3.23), so pick the diff's read.
    expect(daemon.diffs.find((request) => request.symbols)).toMatchObject({
      symbols: true,
      maxCallSites: 0,
      toRevision: COMMIT,
    });

    await act(() => {
      within(files[0] ?? document.body)
        .getAllByRole("button", { name: "Show lines" })[0]
        ?.click();
    });
    await flush();
    expect(daemon.diffs.find((request) => request.expandSymbols.length > 0)).toMatchObject({
      paths: ["src/lease.rs"],
      expandSymbols: ["rust . . Lease#renew()."],
    });
    expect(screen.getByText("renewed")).toBeTruthy();
    expect(screen.getByText("src/main.rs:3")).toBeTruthy();
  });

  it("accepts with one touch on the reviewed tree, then asks to land that commit", async () => {
    installAuthenticator();
    const daemon = daemonWithDiff();
    await open(daemon);
    expect(button("Accept").disabled).toBe(false);
    await act(() => {
      button("Accept").click();
    });
    await waitFor(() => {
      expect(screen.queryByText("Signed off and queued to land.")).not.toBeNull();
    });
    expect(daemon.requested[0]?.revision).toBe(COMMIT);
    const statement = JSON.parse(new TextDecoder().decode(daemon.requested[0]?.statement)) as {
      subject: { digest: { gitTree: string } }[];
    };
    expect(statement.subject[0]?.digest.gitTree).toBe(TREE);
    expect(daemon.added).toHaveLength(1);
    expect(daemon.landed[0]).toMatchObject({
      revision: reverseHex(CHANGE),
      expectedCommitId: COMMIT,
      actor: TransitionActor.HUMAN,
    });
  });

  it("says so when the agent amends between the sign-off and the landing", async () => {
    installAuthenticator();
    const daemon = daemonWithDiff();
    daemon.failures.landChange = daemonError(Code.FailedPrecondition, {
      reason: "EXPECTED_COMMIT_MISMATCH",
    });
    await open(daemon);
    await act(() => {
      button("Accept").click();
    });
    await waitFor(() => {
      expect(screen.queryByText(MOVED_AFTER_SIGNING)).not.toBeNull();
    });
    expect(daemon.added).toHaveLength(1);
  });

  it.each([
    [
      "pin",
      "no_pins",
      /Signed off, but main pins no passkey, so the web UI cannot land on it\. .*reef identity passkey list.*from a terminal, then Accept again; or land it from a terminal: reef land /,
      true,
    ],
    [
      "pinned_touch",
      "",
      /Signed off, but main does not pin the passkey you touched.*reef identity passkey list.*reef land /,
      true,
    ],
    [
      "pinned_origin",
      "",
      /Signed off, but your touch ran at this address, and main's reef-policy\.toml pins that passkey at another.*reef identity passkey list.*reef land /,
      true,
    ],
    [
      "pin",
      "no_policy",
      /Signed off, but main has no reef-policy\.toml, so nothing lands on it, from here or from a terminal\. Commit a first one to main by hand \(reef policy init writes a starter\) with the \[passkeys\] line that reef identity passkey list prints, then Accept again\./,
      false,
    ],
    [
      "pin",
      "invalid_policy",
      /Signed off, but main's reef-policy\.toml does not load, so nothing lands on it, from here or from a terminal\. Commit a fix to main by hand \(reef policy check says what is wrong\) with the \[passkeys\] line that reef identity passkey list prints, then Accept again\./,
      false,
    ],
  ])(
    "says what to pin when the landing refuses for want of %s (%s)",
    async (missing, policy, words, landsFromATerminal) => {
      installAuthenticator();
      const daemon = daemonWithDiff();
      daemon.failures.landChange = daemonError(Code.FailedPrecondition, {
        reason: "VERIFIED_SIGNOFF_REQUIRED",
        metadata: { missing, policy, destination: "main", commit_id: COMMIT },
      });
      await open(daemon);
      await act(() => {
        button("Accept").click();
      });
      await waitFor(() => {
        expect(screen.queryByText(words)).not.toBeNull();
      });
      const terminal = screen.queryByText(new RegExp(`reef land ${COMMIT.slice(0, 12)}\\.`));
      expect(terminal !== null).toBe(landsFromATerminal);
      expect(screen.queryByText(/reef land /) !== null).toBe(landsFromATerminal);
      expect(daemon.added).toHaveLength(1);
    },
  );

  it("explains Accept without a passkey, and still declines and comments", async () => {
    installAuthenticator();
    const daemon = daemonWithDiff();
    daemon.passkeys = [];
    await open(daemon);
    expect(button("Accept").disabled).toBe(true);
    expect(screen.getByText(/arsood has no passkey for this address\./)).toBeTruthy();
    expect(screen.getByRole("link", { name: "Add one" }).getAttribute("href")).toBe("/passkeys");
    expect(button("Decline").disabled).toBe(false);
  });

  it("on a paired phone, offers Accept, Decline, Comment and the answer (R3.40)", async () => {
    paired();
    installAuthenticator();
    const daemon = daemonWithDiff();
    daemon.comments = [
      create(CommentSchema, {
        id: "cmt_00000000000000h1",
        changeId: CHANGE,
        kind: CommentKind.HELP_REQUEST,
        help: { state: HelpState.OPEN, question: "Keep the old parser?" },
      }),
    ];
    await open(daemon);
    expect(screen.getByText("Keep the old parser?")).toBeTruthy();
    for (const name of ["Accept", "Decline"]) expect(button(name).disabled, name).toBe(false);
    expect(screen.queryByText(DEVICE_READS)).toBeNull();
    expect(screen.getByRole("link", { name: "Comment" })).toBeTruthy();
    expect(screen.getAllByRole("textbox").length).toBeGreaterThan(0);
  });

  it("hands focus back to Decline when the form is kept", async () => {
    installAuthenticator();
    Element.prototype.scrollIntoView = vi.fn();
    await open(daemonWithDiff());
    await act(() => {
      button("Decline").click();
    });
    await act(() => {
      button("Keep it").click();
    });
    expect(screen.queryByLabelText(/Why/)).toBeNull();
    expect(document.activeElement).toBe(button("Decline"));
  });

  it("declines with a reason, at the commit and state the page showed", async () => {
    installAuthenticator();
    // jsdom has no layout, and so no scrollIntoView.
    const scrolled = vi.fn();
    Element.prototype.scrollIntoView = scrolled;
    const daemon = daemonWithDiff();
    await open(daemon);
    await act(() => {
      button("Decline").click();
    });
    // On a phone the form is at the end of the page: opening it brings it there.
    const why = screen.getByLabelText(/Why/);
    expect(document.activeElement).toBe(why);
    expect(scrolled.mock.contexts).toEqual([why.closest("form")]);
    const submit = screen.getAllByRole<HTMLButtonElement>("button", { name: "Decline" })[1];
    expect(submit?.disabled).toBe(true);
    fireEvent.input(screen.getByLabelText(/Why/), { target: { value: "No test for the race." } });
    await act(() => {
      submit?.click();
    });
    await flush();
    expect(daemon.declined[0]).toMatchObject({
      revision: reverseHex(CHANGE),
      to: LifecycleState.DECLINED,
      reason: "No test for the race.",
      expectedCommitId: COMMIT,
      expectedState: LifecycleState.PROPOSED,
      stack: false,
    });
    expect(screen.getByRole("status").textContent).toBe("Declined.");
  });

  it("writes a note, and an instruction it confirms after showing the estimate", async () => {
    installAuthenticator();
    const daemon = daemonWithDiff();
    await open(daemon);
    const box = screen.getByRole("textbox", { name: "Comment" });
    fireEvent.input(box, { target: { value: "Looks right." } });
    await act(() => {
      button("Comment").click();
    });
    await flush();
    expect(daemon.written[0]).toMatchObject({ kind: CommentKind.NOTE, text: "Looks right." });
    expect(await screen.findByText("Looks right.")).toBeTruthy();

    fireEvent.input(screen.getByRole("textbox", { name: "Comment" }), {
      target: { value: "Add a test for the race." },
    });
    await act(() => {
      screen.getByRole("checkbox", { name: /Send as an instruction/ }).click();
    });
    await act(() => {
      button("Send the instruction").click();
    });
    await flush();
    expect(daemon.written[1]).toMatchObject({
      kind: CommentKind.INSTRUCTION,
      expectedCommitId: COMMIT,
    });
    const confirm = await screen.findByRole("group", { name: "Confirm the instruction" });
    expect(within(confirm).getByText("Its checks: 2 jobs, 40 s of wall time.")).toBeTruthy();
    await act(() => {
      within(confirm).getByRole("button", { name: "Confirm" }).click();
    });
    await flush();
    expect(daemon.moved[0]).toMatchObject({
      to: InstructionState.PENDING,
      expectedState: InstructionState.AWAITING_CONFIRMATION,
    });
  });

  it("answers a help request, naming the change and the commit shown", async () => {
    installAuthenticator();
    const daemon = daemonWithDiff();
    daemon.comments = [
      create(CommentSchema, {
        id: "cmt_00000000000000h1",
        changeId: CHANGE,
        kind: CommentKind.HELP_REQUEST,
        author: { agent: "claude@mac" },
        help: { state: HelpState.OPEN, question: "Keep the old parser?" },
      }),
    ];
    await open(daemon);
    expect(screen.getByText("Keep the old parser?")).toBeTruthy();
    fireEvent.input(screen.getByRole("textbox", { name: "Your answer" }), {
      target: { value: "Yes, keep it." },
    });
    await act(() => {
      button("Answer").click();
    });
    await flush();
    expect(daemon.written[0]).toMatchObject({
      kind: CommentKind.INSTRUCTION,
      replyTo: "cmt_00000000000000h1",
      text: "Yes, keep it.",
      revision: reverseHex(CHANGE),
      expectedCommitId: COMMIT,
    });
    expect(screen.getByRole("status").textContent).toBe(
      "Answer sent: the agent gets it as its next instruction.",
    );
  });

  it("says a late reply waits for its Confirm when someone answered first", async () => {
    installAuthenticator();
    const daemon = daemonWithDiff();
    const question = create(CommentSchema, {
      id: "cmt_00000000000000h1",
      changeId: CHANGE,
      kind: CommentKind.HELP_REQUEST,
      author: { agent: "claude@mac" },
      help: { state: HelpState.OPEN, question: "Keep the old parser?" },
    });
    daemon.comments = [question];
    await open(daemon);
    // Answered elsewhere after the page read it.
    if (question.help) question.help.state = HelpState.ANSWERED;
    fireEvent.input(screen.getByRole("textbox", { name: "Your answer" }), {
      target: { value: "Yes, keep it." },
    });
    await act(() => {
      button("Answer").click();
    });
    await flush();
    expect(screen.getByRole("status").textContent).toBe(
      "This question was already answered: your reply waits for your Confirm below.",
    );
  });

  it("holds Accept and Decline when the agent amends the proposal, until the person moves on", async () => {
    installAuthenticator();
    const daemon = daemonWithDiff();
    const { push } = await open(daemon);
    const amended = "a".repeat(40);
    daemon.entries = [proposal(CHANGE, amended, "Fix the lease renewal race")];
    await act(() => {
      push();
    });
    // A refresh is spaced after the last read (live/paced.ts).
    const notice = await screen.findByRole("status");
    expect(notice.textContent).toMatch(/^The agent changed this proposal since you opened it\./);
    expect(button("Accept").disabled).toBe(true);
    expect(button("Decline").disabled).toBe(true);
    await act(() => {
      button("Review the new version").click();
    });
    await flush();
    expect(button("Accept").disabled).toBe(false);
    expect(daemon.diffs.at(-1)?.toRevision).toBe(amended);
  });

  it("does not accept a change moved since it was proposed, and says so", async () => {
    installAuthenticator();
    const daemon = daemonWithDiff();
    const entry = daemon.entries[0];
    if (!entry?.lifecycle) throw new Error("no entry");
    entry.lifecycle.amended = true;
    await open(daemon);
    expect(button("Accept").disabled).toBe(true);
    expect(screen.getAllByText(/what is shown was never proposed/).length).toBeGreaterThan(0);
    expect(button("Decline").disabled).toBe(false);
  });

  it("reads again when its status entry moves: evidence records no operation", async () => {
    installAuthenticator();
    const daemon = daemonWithDiff();
    const stream = await open(daemon);
    expect(screen.getByText("The policy blocks it.")).toBeTruthy();
    daemon.evaluation.decision = PolicyDecision.ALLOW;
    daemon.evaluation.rules = [];
    await act(() => {
      stream.judged();
    });
    // Paced: the read follows the last one by 250 ms at least.
    await waitFor(() => {
      expect(screen.getByText("The policy allows it to land.")).toBeTruthy();
    });
  });

  it("polls while in review only where no policy judges it", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    try {
      installAuthenticator();
      const daemon = daemonWithDiff();
      const entry = daemon.entries[0];
      if (entry) {
        entry.automatic = create(AutomaticStatusSchema, { state: AutomaticState.OFF });
      }
      await open(daemon);
      expect(screen.getByText("The policy blocks it.")).toBeTruthy();
      daemon.evaluation.decision = PolicyDecision.ALLOW;
      daemon.evaluation.rules = [];
      await act(async () => {
        await vi.advanceTimersByTimeAsync(POLL_MS + 1_000);
      });
      await flush();
      expect(screen.getByText("The policy allows it to land.")).toBeTruthy();
    } finally {
      vi.useRealTimers();
    }
  });

  it("shows the changes below it and what holds it", async () => {
    installAuthenticator();
    const daemon = daemonWithDiff();
    const below = "b".repeat(32);
    const head = daemon.entries[0];
    if (!head) throw new Error("no entry");
    head.dependencies = [
      create(ProposalDependencySchema, {
        changeId: below,
        proposedBy: "claude@mac",
        lifecycle: { state: LifecycleState.DECLINED, recorded: true },
      }),
    ];
    daemon.entries.push(
      proposal(below, "b".repeat(40), "Add the lease clock", {
        lifecycle: {
          state: LifecycleState.DECLINED,
          recorded: true,
          last: { reason: "wrong clock" },
        },
      }),
    );
    await open(daemon);
    expect(screen.getByText(/^Held: .+, below it, was declined \(“wrong clock”\)\./)).toBeTruthy();
    expect(screen.getByRole("link", { name: "Add the lease clock" }).getAttribute("href")).toBe(
      `/repos/${REPO}/proposals/${below}`,
    );
    expect(button(/^Accept with the 1 change below$/)).toBeTruthy();
  });

  it("says a sign-off on another diff does not count", async () => {
    installAuthenticator();
    const daemon = daemonWithDiff();
    const commit = "1a2b3c4d".repeat(5);
    daemon.evaluation.unbound = [
      create(PolicyUnboundEvidenceSchema, {
        evidenceId: "e9",
        kind: "signoff",
        identity: "alice",
        commitId: commit,
        why: "diff",
      }),
    ];
    await open(daemon);
    expect(
      screen.getByText(
        "alice's signoff on this tree was given on 1a2b3c4d, whose diff differs from this version's. It does not count here.",
      ),
    ).toBeTruthy();
  });

  it("an earlier version says what counts here", async () => {
    installAuthenticator();
    const daemon = daemonWithDiff();
    const rebased = "1a2b3c4d".repeat(5);
    const amended = "9f8e7d6c".repeat(5);
    daemon.evaluation.decision = PolicyDecision.ALLOW;
    daemon.evaluation.rules = [
      create(PolicyRuleResultSchema, {
        name: "review",
        kind: PolicyRuleKind.SIGNOFF,
        status: PolicyRuleStatus.SATISFIED,
        signoff: { identities: ["arsood"], count: 1, have: 1, signedBy: ["arsood"] },
        transferred: [
          {
            kind: "signoff",
            evidenceId: "e1",
            treeId: "c1",
            rule: "reviewed",
            commitId: rebased,
            edit: "rebased",
          },
        ],
      }),
    ];
    daemon.evaluation.earlier = [
      create(PolicyEarlierVersionSchema, {
        commitId: rebased,
        treeId: "c1",
        edit: "rebased",
        rules: [{ rule: "reviewed", applies: true }],
      }),
      create(PolicyEarlierVersionSchema, {
        commitId: amended,
        treeId: "c0",
        edit: "amended",
        editedPaths: ["src/auth.rs"],
        editedTotal: 3,
        rules: [{ rule: "reviewed", why: "edited", path: "src/auth.rs" }],
      }),
      create(PolicyEarlierVersionSchema, {
        commitId: "5e5e5e5e".repeat(5),
        treeId: "c9",
        edit: "rebased",
        rules: [{ rule: "reviewed", why: "moved", path: "CODEOWNERS" }],
      }),
    ];
    await open(daemon);
    expect(
      screen.getByText(
        "Earlier version 1a2b3c4d: rebased since, with the same diff. Counts here: signoff.",
      ),
    ).toBeTruthy();
    expect(
      screen.getByText(
        "Earlier version 9f8e7d6c: amended since, at src/auth.rs and 2 more files. Its sign-offs and checks do not count here.",
      ),
    ).toBeTruthy();
    expect(
      screen.getByText(
        "Earlier version 5e5e5e5e: rebased since, with the same diff. Its sign-offs and checks do not count here: CODEOWNERS changed.",
      ),
    ).toBeTruthy();
    expect(
      screen.getByText(" · carried from an earlier version: signoff (rebased)", {
        normalizer: (text) => text,
      }),
    ).toBeTruthy();
  });

  it("shows the targets a reuse skips, the pairs it took, and a contradiction", async () => {
    installAuthenticator();
    const daemon = daemonWithDiff();
    const commit = "1a2b3c4d".repeat(5);
    daemon.evaluation.rules = [
      create(PolicyRuleResultSchema, {
        name: "unaffected-crates",
        kind: PolicyRuleKind.REQUIRE,
        status: PolicyRuleStatus.SATISFIED,
        transferred: [
          {
            kind: "test",
            target: "crates/b",
            evidenceId: "e1",
            treeId: "t1",
            rule: "unaffected-crates",
            commitId: commit,
            from: "unaffected",
            relation: "parent",
          },
          {
            kind: "test",
            target: "crates/c",
            evidenceId: "e2",
            treeId: "t1",
            rule: "unaffected-crates",
            commitId: commit,
            from: "unaffected",
            relation: "parent",
          },
        ],
      }),
    ];
    const destination = "9f8e7d6c".repeat(5);
    daemon.evaluation.cached = [
      create(PolicyCachedTreeSchema, {
        commitId: commit,
        treeId: "t1",
        relation: "parent",
        selections: [
          create(PolicySelectionSchema, {
            rule: "unaffected-crates",
            kind: "test",
            mode: "enforce",
            applies: true,
            targetsTotal: 3,
            affectedTotal: 1,
            affected: [{ target: "crates/a", why: "path", via: "crates/a/src/lib.rs" }],
            reused: 2,
          }),
        ],
      }),
      create(PolicyCachedTreeSchema, {
        commitId: destination,
        treeId: "t2",
        relation: "destination",
        selections: [
          create(PolicySelectionSchema, {
            rule: "unaffected-crates",
            kind: "test",
            mode: "enforce",
            applies: true,
            full: "outside",
            path: "scripts/x.sh",
            targetsTotal: 3,
            affectedTotal: 3,
          }),
        ],
      }),
    ];
    const missed =
      "crates/c calls parse, but [[transfer]] unaffected-crates does not say crates/c uses crates/b: add it to [transfer.uses] <b>";
    daemon.evaluation.diagnostics = [
      create(PolicyDiagnosticSchema, {
        rule: "unaffected-crates",
        field: "uses",
        message: missed,
      }),
      create(PolicyDiagnosticSchema, {
        rule: "transfer",
        field: "from",
        message: "the budget is spent",
      }),
    ];
    await open(daemon);
    const sentence =
      "test: 1 of 3 targets run on this tree; 2 reused from parent 1a2b3c4d, which this change cannot affect (unaffected-crates). Runs crates/a: touched crates/a/src/lib.rs.";
    const line = screen.getByText(sentence);
    expect(line.closest("p")?.textContent).toBe(sentence);
    // A selection whose sentence names no tree leads with it instead.
    const full = "test: every target runs on this tree: scripts/x.sh is in no target.";
    expect(screen.getByText(full).closest("p")?.textContent).toBe(`destination 9f8e7d6c · ${full}`);
    expect(
      screen.getByText(" · reused for unaffected targets: test (2)", {
        normalizer: (text) => text,
      }),
    ).toBeTruthy();
    expect(screen.queryByText(/carried from an earlier version/)).toBeNull();
    const summary = screen.getByText("Reused checks");
    const details = summary.closest("details");
    if (!details) throw new Error("no reused checks");
    expect(
      within(details)
        .getAllByRole("listitem")
        .map((item) => item.textContent),
    ).toEqual([
      "test crates/b · from parent 1a2b3c4d (unaffected-crates)",
      "test crates/c · from parent 1a2b3c4d (unaffected-crates)",
    ]);
    const notice = screen.getByText(missed);
    expect(notice.tagName).toBe("P");
    expect(notice.getAttribute("role")).toBe("status");
    expect(document.querySelector("b")).toBeNull();
    expect(screen.queryByText("the budget is spent")).toBeNull();
  });

  it("shows a behavioral diff's outcome changes under its evidence", async () => {
    installAuthenticator();
    setDevMode(true);
    const daemon = daemonWithDiff();
    daemon.evidence = [behavioralDiff()];
    await open(daemon);
    const rows = screen.getByRole("list", { name: "Evidence on this tree" });
    const row = within(rows).getAllByRole("listitem")[0] ?? document.body;
    expect(
      within(row).getByText(
        "Against the change's parent: 1 newly failing, 1 removed, 1 newly passing, 3 added, 409 unchanged.",
      ),
    ).toBeTruthy();
    const changes = within(row).getByRole("list", { name: "Test outcome changes" });
    expect(
      within(changes)
        .getAllByRole("listitem")
        .map((li) => li.textContent),
    ).toEqual([
      "reef-lib::jj_writes::tree_files_lists_what_the_filter_keeps now fails",
      "reef-lib::jj_writes::old_listing removed",
    ]);
    expect([...changes.querySelectorAll("bdi")].map((name) => name.textContent)).toEqual([
      "reef-lib::jj_writes::tree_files_lists_what_the_filter_keeps",
      "reef-lib::jj_writes::old_listing",
    ]);
    expect(within(row).getByText(/^and 4 more in its report/)).toBeTruthy();
    expect(within(row).getByText(`reef evidence artifact read ${"a".repeat(64)}`)).toBeTruthy();
  });

  it("keeps a test name's direction controls from reversing the words after it", async () => {
    installAuthenticator();
    const daemon = daemonWithDiff();
    const evidence = behavioralDiff();
    const first = evidence.behavior?.changes[0];
    if (first) first.test = "evil\u2069\u202Etset";
    daemon.evidence = [evidence];
    await open(daemon);
    const changes = screen.getByRole("list", { name: "Test outcome changes" });
    expect(within(changes).getAllByRole("listitem")[0]?.textContent).toBe(
      "evil\\u{2069}\\u{202E}tset now fails",
    );
  });

  it("counts a behavioral diff's changes in its report when it lists none", async () => {
    installAuthenticator();
    const daemon = daemonWithDiff();
    const evidence = behavioralDiff();
    if (evidence.behavior) evidence.behavior.changes = [];
    daemon.evidence = [evidence];
    await open(daemon);
    expect(screen.queryByRole("list", { name: "Test outcome changes" })).toBeNull();
    expect(screen.getByText("6 changed tests in its report")).toBeTruthy();
  });

  it("says policy does not count a behavioral diff against another tree than the parent's", async () => {
    installAuthenticator();
    const daemon = daemonWithDiff();
    daemon.evidence = [behavioralDiff({ baseTreeId: TREE })];
    await open(daemon);
    expect(
      screen.getByText(
        "Against tree 4b825dc6, not the change's parent, so policy does not count it: 1 newly failing, 1 removed, 1 newly passing, 3 added, 409 unchanged.",
      ),
    ).toBeTruthy();
  });

  it("reads the parent by commit id, not a bookmark named like it", async () => {
    installAuthenticator();
    const daemon = daemonWithDiff();
    const sibling = "5b5b".repeat(10);
    daemon.bookmarks.set(
      PARENT,
      create(ChangeSchema, {
        commitId: "7".repeat(40),
        treeId: sibling,
        parentCommitIds: ["0".repeat(40)],
      }),
    );
    daemon.evidence = [behavioralDiff({ baseTreeId: sibling })];
    await open(daemon);
    expect(
      screen.getByText(
        /^Against tree 5b5b5b5b, not the change's parent, so policy does not count it: 1 newly failing,/,
      ),
    ).toBeTruthy();
  });

  it("says policy counts no behavioral diff for a merge", async () => {
    installAuthenticator();
    const daemon = daemonWithDiff();
    const change = daemon.entries[0]?.change;
    if (change) change.parentCommitIds = ["1".repeat(40), "2".repeat(40)];
    daemon.evidence = [behavioralDiff()];
    await open(daemon);
    expect(
      screen.getByText(
        /^Against tree 5e1f5e1f; policy counts no behavioral diff for this change: 1 newly failing,/,
      ),
    ).toBeTruthy();
  });

  it("counts a behavioral diff against its tree when the parent cannot be read", async () => {
    installAuthenticator();
    const daemon = daemonWithDiff();
    daemon.parents = [];
    daemon.evidence = [behavioralDiff()];
    await open(daemon);
    expect(screen.getByRole("list", { name: "Evidence on this tree" })).toBeTruthy();
    expect(
      screen.getByText(
        "Against tree 5e1f5e1f: 1 newly failing, 1 removed, 1 newly passing, 3 added, 409 unchanged.",
      ),
    ).toBeTruthy();
  });

  it("keeps the parent's base when a later parent read goes unanswered", async () => {
    installAuthenticator();
    const daemon = daemonWithDiff();
    daemon.evidence = [behavioralDiff()];
    const { push } = await open(daemon);
    expect(screen.getByText(/^Against the change's parent: 1 newly failing,/)).toBeTruthy();
    daemon.failures.getChange = daemonError(Code.Unavailable, {});
    daemon.evidence = [behavioralDiff({ baseTreeId: TREE })];
    await act(() => {
      push();
    });
    expect(
      await screen.findByText(
        /^Against tree 4b825dc6, not the change's parent, so policy does not count it: 1 newly failing,/,
      ),
    ).toBeTruthy();
  });

  it("reads the parent again when the first parent read goes unanswered", async () => {
    installAuthenticator();
    const daemon = daemonWithDiff();
    daemon.evidence = [behavioralDiff()];
    daemon.failures.getChange = daemonError(Code.Unavailable, {});
    await open(daemon);
    expect(screen.getByText(/^Against tree 5e1f5e1f: 1 newly failing,/)).toBeTruthy();
    delete daemon.failures.getChange;
    // A retry follows the backoff after an unanswered read (live/paced.ts).
    expect(await screen.findByText(/^Against the change's parent: 1 newly failing,/)).toBeTruthy();
  });

  it("does not keep the parent's base for a new commit whose parent read goes unanswered", async () => {
    installAuthenticator();
    const daemon = daemonWithDiff();
    daemon.evidence = [behavioralDiff()];
    const { push } = await open(daemon);
    expect(screen.getByText(/^Against the change's parent: 1 newly failing,/)).toBeTruthy();
    const change = daemon.entries[0]?.change;
    if (change) {
      change.commitId = "c".repeat(40);
      change.parentCommitIds = ["b".repeat(40)];
    }
    daemon.failures.getChange = daemonError(Code.Unavailable, {});
    await act(() => {
      push();
    });
    expect(await screen.findByText(/^Against tree 5e1f5e1f: 1 newly failing,/)).toBeTruthy();
    expect(screen.queryByText(/^Against the change's parent/)).toBeNull();
  });

  it("shows outcome counts only on behavioral-diff evidence", async () => {
    installAuthenticator();
    const daemon = daemonWithDiff();
    daemon.evidence = [create(EvidenceSchema, { ...behavioralDiff(), kind: "ci" })];
    await open(daemon);
    const rows = screen.getByRole("list", { name: "Evidence on this tree" });
    expect(within(rows).getByText("ci")).toBeTruthy();
    expect(screen.queryByText(/409 unchanged/)).toBeNull();
    expect(screen.queryByRole("list", { name: "Test outcome changes" })).toBeNull();
  });

  it("sits between Evidence and What changed", async () => {
    installAuthenticator();
    await open(daemonWithDiff());
    const headings = screen.getAllByRole("heading", { level: 3 }).map((h) => h.textContent);
    expect(headings.slice(0, 4)).toEqual(["Intent", "Evidence", "Tests", "What changed"]);
  });

  it("calls out removed assertions and skips", async () => {
    installAuthenticator();
    const daemon = daemonWithDiff();
    daemon.tests = create(TestChangesSchema, {
      filesTotal: 3,
      modified: 1,
      deleted: 1,
      inline: 1,
      assertionsRemoved: 4,
      assertionsAdded: 1,
      skipsAdded: 1,
      files: [
        {
          path: "tests/lease.rs",
          kind: FileChangeKind.MODIFIED,
          source: TestPathSource.CONVENTION,
          pattern: "**/tests/**",
          language: "rust",
          scan: TestScan.SCANNED,
          linesAdded: 2,
          linesRemoved: 2,
          assertionsRemoved: 2,
          assertionsAdded: 1,
          removedAssertions: [
            { line: 1, text: "assert!(ok());", kind: TestLineKind.ASSERTION },
            { line: 2, text: "assert_eq!(n, 1);", kind: TestLineKind.ASSERTION },
          ],
        },
        {
          path: "web/a.test.ts",
          kind: FileChangeKind.DELETED,
          source: TestPathSource.CONVENTION,
          pattern: "**/*.{test,spec}.{js,jsx,mjs,cjs,ts,tsx,mts,cts}",
          language: "javascript",
          scan: TestScan.SCANNED,
          assertionsRemoved: 1,
          removedAssertions: [
            { line: 1, text: "expect(x).toBe(1);", kind: TestLineKind.ASSERTION },
          ],
        },
        {
          path: "src/lib.rs",
          source: TestPathSource.INLINE,
          scan: TestScan.SCANNED,
          assertionsRemoved: 1,
          skipsAdded: 1,
          skips: [{ line: 10, text: "#[ignore]", kind: TestLineKind.SKIP }],
        },
      ],
      policy: create(TestPolicySchema, {
        state: TestPolicyState.NO_POLICY,
        commitId: "a".repeat(40),
      }),
    });
    await open(daemon);
    const note = screen.getByRole("note", { name: "Removed assertions and skips" });
    expect(within(note).getByText("tests/lease.rs:1")).toBeTruthy();
    expect(within(note).getByText("assert!(ok());")).toBeTruthy();
    expect(within(note).getByText("#[ignore]")).toBeTruthy();
    expect(within(note).getByText("skip added")).toBeTruthy();
    expect(screen.getByRole("list", { name: "Test files" }).children).toHaveLength(3);
    const read = daemon.diffs.find((request) => request.tests);
    expect(read).toMatchObject({
      tests: true,
      testPolicyRevision: "main",
      toRevision: COMMIT,
    });
  });

  it("escapes hidden characters in the Tests section", async () => {
    installAuthenticator();
    const daemon = daemonWithDiff();
    daemon.tests = create(TestChangesSchema, {
      filesTotal: 2,
      modified: 2,
      assertionsRemoved: 1,
      files: [
        {
          path: "tests/a\u202Eb.rs",
          source: TestPathSource.CONVENTION,
          pattern: "**/tests/**",
          scan: TestScan.SCANNED,
          removedAssertions: [
            { line: 3, text: "assert!(x)\u2028done", kind: TestLineKind.ASSERTION },
          ],
        },
        {
          path: "src/a.rs",
          kind: FileChangeKind.RENAMED,
          oldPath: "tests/a\u202Eb.rs",
          source: TestPathSource.POLICY,
          pattern: "checks\u202E",
          scan: TestScan.SCANNED,
        },
      ],
      policy: create(TestPolicySchema, {}),
    });
    await open(daemon);
    const note = screen.getByRole("note", { name: "Removed assertions and skips" });
    expect(within(note).getByText("tests/a\\u{202E}b.rs:3")).toBeTruthy();
    expect(within(note).getByText("assert!(x)\\u{2028}done")).toBeTruthy();
    const files = screen.getByRole("list", { name: "Test files" });
    // The first file's path and the renamed file's old path.
    expect(within(files).getAllByText("tests/a\\u{202E}b.rs")).toHaveLength(2);
    expect(within(files).getByText("named by the policy's checks\\u{202E}")).toBeTruthy();
  });

  it("labels a rename's removed assertion with the old path", async () => {
    installAuthenticator();
    const daemon = daemonWithDiff();
    daemon.tests = create(TestChangesSchema, {
      filesTotal: 1,
      renamed: 1,
      assertionsRemoved: 1,
      files: [
        {
          path: "src/old.rs",
          kind: FileChangeKind.RENAMED,
          oldPath: "tests/old.rs",
          source: TestPathSource.CONVENTION,
          pattern: "**/tests/**",
          scan: TestScan.SCANNED,
          assertionsRemoved: 1,
          removedAssertions: [{ line: 5, text: "assert!(x);", kind: TestLineKind.ASSERTION }],
        },
      ],
      policy: create(TestPolicySchema, {}),
    });
    await open(daemon);
    const note = screen.getByRole("note", { name: "Removed assertions and skips" });
    expect(within(note).getByText("tests/old.rs:5")).toBeTruthy();
    const files = screen.getByRole("list", { name: "Test files" });
    expect(within(files).getByText("src/old.rs")).toBeTruthy();
    expect(within(files).getByText("tests/old.rs")).toBeTruthy();
  });

  it("says when a read returned no report", async () => {
    installAuthenticator();
    const daemon = daemonWithDiff();
    daemon.tests = undefined;
    await open(daemon);
    expect(screen.getByText("The test changes could not be read.")).toBeTruthy();
    expect(screen.queryByText("Reading the test changes.")).toBeNull();
  });

  it("calls out nothing when no listed file has a removed assertion or skip", async () => {
    installAuthenticator();
    const daemon = daemonWithDiff();
    // The totals count files past the 200-file listing cap.
    daemon.tests = create(TestChangesSchema, {
      filesTotal: 201,
      modified: 201,
      assertionsRemoved: 3,
      skipsAdded: 1,
    });
    await open(daemon);
    expect(screen.queryByRole("note", { name: "Removed assertions and skips" })).toBeNull();
    expect(screen.getByText(/3 assertions removed, 1 skip added, by pattern/)).toBeTruthy();
  });

  it("a failed test read stays in its section", async () => {
    installAuthenticator();
    const daemon = daemonWithDiff();
    daemon.testsFailure = new Error("the daemon did not answer");
    await open(daemon);
    const section = screen.getByRole("region", { name: "Tests" });
    expect(within(section).getByRole("alert")).toBeTruthy();
    expect(screen.getByRole("heading", { name: "Evidence" })).toBeTruthy();
    expect(screen.getByRole("heading", { name: "What changed" })).toBeTruthy();
  });

  it("says which earlier version a behavioral diff on an earlier tree is about", async () => {
    installAuthenticator();
    const daemon = daemonWithDiff();
    const earlier = "1a2b3c4d".repeat(5);
    daemon.evidence = [behavioralDiff({ current: false, treeId: "c1".repeat(20) })];
    daemon.evaluation.earlier = [
      create(PolicyEarlierVersionSchema, {
        commitId: earlier,
        treeId: "c1".repeat(20),
        edit: "amended",
      }),
    ];
    await open(daemon);
    expect(screen.getByText("No evidence on this tree yet.")).toBeTruthy();
    expect(
      screen.getByText(
        /^On earlier version 1a2b3c4d, against tree 5e1f5e1f: 1 newly failing, 1 removed,/,
      ),
    ).toBeTruthy();
    expect(screen.queryByText(/reef evidence artifact read/)).toBeNull();
  });

  it("shows the runner's words by webhook state, and none when unset", async () => {
    installAuthenticator();
    const daemon = daemonWithDiff();
    const instruction = (
      id: string,
      text: string,
      state: InstructionState,
      webhook?: WebhookState,
    ) =>
      create(CommentSchema, {
        id,
        changeId: CHANGE,
        kind: CommentKind.INSTRUCTION,
        text,
        author: { agent: "claude@mac" },
        instruction: {
          state,
          ...(webhook === undefined ? {} : { webhook: { state: webhook } }),
        },
      });
    daemon.comments = [
      instruction(
        "cmt_00000000000000w1",
        "comment for waiting runner",
        InstructionState.PENDING,
        WebhookState.WAITING,
      ),
      instruction(
        "cmt_00000000000000w2",
        "comment for told runner",
        InstructionState.DELIVERED,
        WebhookState.SENT,
      ),
      instruction(
        "cmt_00000000000000w3",
        "comment for unreached runner",
        InstructionState.PENDING,
        WebhookState.GAVE_UP,
      ),
      instruction(
        "cmt_00000000000000w4",
        "comment for skipped runner",
        InstructionState.DELIVERED,
        WebhookState.SKIPPED,
      ),
      instruction("cmt_00000000000000w5", "comment without a runner", InstructionState.PENDING),
    ];
    await open(daemon);
    const line = (text: string) => {
      const item = screen.getByText(text).closest("li.comment");
      return item?.querySelector(".comment-head .secondary")?.textContent ?? "";
    };
    expect(line("comment for waiting runner")).toContain(
      "waiting for the agent · runner not reached yet",
    );
    expect(line("comment for told runner")).toContain("delivered to the agent · told runner");
    expect(line("comment for unreached runner")).toContain(
      "waiting for the agent · runner not reached; waiting for the agent",
    );
    expect(line("comment for skipped runner")).not.toContain("runner");
    expect(line("comment without a runner")).not.toContain("runner");
  });

  it("shows a runner's quote in the estimate", async () => {
    installAuthenticator();
    const daemon = daemonWithDiff();
    daemon.reported = {
      inputTokens: 52000n,
      outputTokens: 4000n,
      amount: "0.31",
      currency: "USD",
      source: "webhook:runner",
    };
    await open(daemon);
    fireEvent.input(screen.getByRole("textbox", { name: "Comment" }), {
      target: { value: "Add a test for the race." },
    });
    await act(() => {
      screen.getByRole("checkbox", { name: /Send as an instruction/ }).click();
    });
    await act(() => {
      button("Send the instruction").click();
    });
    await flush();
    const confirm = await screen.findByRole("group", { name: "Confirm the instruction" });
    expect(
      within(confirm).getByText(
        "The runner quoted 52,000 input and 4,000 output tokens, 0.31 USD (webhook:runner).",
      ),
    ).toBeTruthy();
  });
});
