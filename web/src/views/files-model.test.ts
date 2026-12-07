// R3.38 test 10: the Files page's reads, cache and indexing round.
import { create } from "@bufbuild/protobuf";
import { Code } from "@connectrpc/connect";
import { describe, expect, it } from "vitest";
import { EntryType } from "../gen/reef/api/v1/files_pb";
import {
  SymbolIndexState,
  SymbolIndexStatusSchema,
  SymbolOccurrenceSchema,
  SymbolRole,
} from "../gen/reef/api/v1/symbols_pb";
import { daemonError } from "../test/fakes";
import { FakeRepoDaemon, REPO } from "../test/smartlog-daemon";
import { MAX_SHOWN } from "./files-logic";
import {
  FileCache,
  INDEX_GIVE_UP_MS,
  Indexer,
  indexOnce,
  moreEntries,
  readFiles,
  type FilesAnswer,
} from "./files-model";
import { filesHref, filesParams } from "./files-route";

function daemon(): FakeRepoDaemon {
  const fake = new FakeRepoDaemon();
  fake.tree = {
    "lib.py": { content: "def parse(x):\n    return x\n" },
    "big.bin": { content: "abc", type: EntryType.SYMLINK },
    "src/": {},
    "src/a.py": { content: "x\n" },
  };
  return fake;
}

const params = (search = "") => filesParams(REPO, search);

describe("readFiles", () => {
  it("lists a file's directory once and reads the file once, and not again by file id", async () => {
    const fake = daemon();
    const cache = new FileCache();
    const first = await readFiles(fake.connection(), params("path=lib.py"), cache);
    expect(fake.fileCalls).toHaveLength(1);
    expect(fake.readCalls).toHaveLength(1);
    expect(first.file).toMatchObject({ path: "lib.py", shown: { kind: "text" } });

    const second = await readFiles(fake.connection(), params("path=lib.py"), cache);
    expect(fake.fileCalls).toHaveLength(2);
    expect(fake.readCalls).toHaveLength(1);
    expect(second.file).toEqual(first.file);
  });

  it("sends the point, no snapshot, the listing's commit and 256 KiB", async () => {
    const fake = daemon();
    await readFiles(fake.connection(), params("path=lib.py&at=op1"), new FileCache());
    expect(fake.fileCalls[0]).toMatchObject({
      revision: "trunk()",
      path: "",
      atOperation: "op1",
      skipSnapshot: true,
    });
    expect(fake.readCalls[0]).toMatchObject({
      revision: fake.treeCommit,
      path: "lib.py",
      atOperation: "op1",
      skipSnapshot: true,
      limit: BigInt(MAX_SHOWN),
    });
  });

  it("reads no file for a directory", async () => {
    const fake = daemon();
    const answer = await readFiles(fake.connection(), params("path=src/"), new FileCache());
    expect(answer.file).toBeNull();
    expect(fake.readCalls).toHaveLength(0);
    expect(answer.entries.map((entry) => entry.path)).toEqual(["src/a.py"]);
  });

  it("redirects a file named as a directory and a directory named as a file", async () => {
    const fake = daemon();
    const asFile = await readFiles(fake.connection(), params("path=src"), new FileCache());
    expect(asFile.redirect).toBe(filesHref({ repo: REPO, path: "src/" }));
    const asDir = await readFiles(fake.connection(), params("path=lib.py/"), new FileCache());
    expect(asDir.redirect).toBe(filesHref({ repo: REPO, path: "lib.py" }));
  });

  it("names a submodule and never reads it, and reads a conflict every time", async () => {
    const fake = daemon();
    fake.tree["vendor"] = { type: EntryType.SUBMODULE };
    fake.tree["conflicted.py"] = { type: EntryType.CONFLICT, content: "<<<<<<< ours\n" };
    const cache = new FileCache();
    const submodule = await readFiles(fake.connection(), params("path=vendor"), cache);
    const shown = submodule.file && "shown" in submodule.file ? submodule.file.shown : null;
    expect(shown).toEqual({ kind: "submodule" });
    expect(fake.readCalls).toHaveLength(0);
    await readFiles(fake.connection(), params("path=conflicted.py"), cache);
    await readFiles(fake.connection(), params("path=conflicted.py"), cache);
    expect(fake.readCalls.map((call) => call.path)).toEqual(["conflicted.py", "conflicted.py"]);
  });

  it("keeps a symlink and a regular file of the same bytes apart, in either order", async () => {
    const fake = daemon();
    // A link's target and a file's bytes can be one blob, so one `file_id`.
    fake.tree["same-link"] = {
      type: EntryType.SYMLINK,
      content: "target\n",
      fileId: "a".repeat(40),
    };
    fake.tree["same-file"] = { type: EntryType.FILE, content: "target\n", fileId: "a".repeat(40) };
    const shown = (answer: FilesAnswer) =>
      answer.file && "shown" in answer.file ? answer.file.shown.kind : null;

    const linkFirst = new FileCache();
    expect(shown(await readFiles(fake.connection(), params("path=same-link"), linkFirst))).toBe(
      "symlink",
    );
    expect(shown(await readFiles(fake.connection(), params("path=same-file"), linkFirst))).toBe(
      "text",
    );

    const fileFirst = new FileCache();
    expect(shown(await readFiles(fake.connection(), params("path=same-file"), fileFirst))).toBe(
      "text",
    );
    expect(shown(await readFiles(fake.connection(), params("path=same-link"), fileFirst))).toBe(
      "symlink",
    );
    expect(fake.readCalls.map((call) => call.path)).toEqual([
      "same-link",
      "same-file",
      "same-file",
      "same-link",
    ]);
  });

  it("says a file is missing when the listing has it on no page", async () => {
    const fake = daemon();
    const answer = await readFiles(fake.connection(), params("path=nope.py"), new FileCache());
    expect(answer.file).toEqual({ path: "nope.py", missing: true });
    expect(fake.readCalls).toHaveLength(0);
  });

  it("searches once per commit and query, and keeps no unindexed answer", async () => {
    const fake = daemon();
    fake.searchAnswer = [
      create(SymbolOccurrenceSchema, {
        path: "lib.py",
        name: "parse",
        role: SymbolRole.DEFINITION,
        range: { startLine: 0, startColumn: 4, endLine: 0, endColumn: 9 },
      }),
    ];
    const cache = new FileCache();
    const found = await readFiles(fake.connection(), params("symbol=par"), cache);
    expect(found.search).toEqual({ kind: "found", symbols: fake.searchAnswer, truncated: false });
    await readFiles(fake.connection(), params("symbol=par"), cache);
    expect(fake.searchCalls).toHaveLength(1);

    fake.treeCommit = "d".repeat(32);
    await readFiles(fake.connection(), params("symbol=par"), cache);
    expect(fake.searchCalls).toHaveLength(2);

    fake.failSearch = daemonError(
      Code.FailedPrecondition,
      {
        reason: "SYMBOLS_NOT_INDEXED",
        metadata: { commit_id: fake.treeCommit, missing: "3" },
      },
      "not indexed",
    );
    const answer = await readFiles(fake.connection(), params("symbol=parse"), cache);
    expect(answer.search).toEqual({ kind: "not-indexed", missing: "3" });
    await readFiles(fake.connection(), params("symbol=parse"), cache);
    expect(fake.searchCalls).toHaveLength(4);

    fake.failSearch = daemonError(
      Code.FailedPrecondition,
      { reason: "SYMBOLS_DISABLED" },
      "disabled",
    );
    const disabled = await readFiles(fake.connection(), params("symbol=pars"), cache);
    expect(disabled.search).toEqual({ kind: "disabled" });
  });

  it("appends a directory's next page up to the cap", async () => {
    const fake = daemon();
    fake.filePage = 1;
    const cache = new FileCache();
    const first = await readFiles(fake.connection(), params(""), cache);
    expect(first.entries).toHaveLength(1);
    expect(first.nextPageToken).not.toBe("");
    const more = await moreEntries(fake.connection(), params(""), first);
    expect(more.entries).toHaveLength(2);
    expect(fake.fileCalls.at(-1)?.pageToken).toBe(first.nextPageToken);
  });
});

describe("indexOnce", () => {
  it("indexes the tree at the point, with a 2 s wait", async () => {
    const fake = daemon();
    fake.indexStatuses = [create(SymbolIndexStatusSchema, { state: SymbolIndexState.INDEXING })];
    const status = await indexOnce(fake.connection(), params("at=op1"), "abc");
    expect(status.state).toBe(SymbolIndexState.INDEXING);
    expect(fake.indexCalls[0]).toMatchObject({
      revision: "abc",
      atOperation: "op1",
      skipSnapshot: true,
      wait: { seconds: 2n },
    });
  });
});

describe("Indexer", () => {
  const indexing = create(SymbolIndexStatusSchema, {
    state: SymbolIndexState.INDEXING,
    files: 7n,
    filesIndexed: 3n,
  });
  const complete = create(SymbolIndexStatusSchema, { state: SymbolIndexState.COMPLETE });

  it("polls until the tree is complete and reports each status", async () => {
    let clock = 0;
    const fake = daemon();
    fake.indexStatuses = [indexing, indexing, complete];
    const seen: SymbolIndexState[] = [];
    const indexer = new Indexer(() => clock);
    const end = await indexer.start(fake.connection(), params("at=op1"), "abc", (status) => {
      clock += 1;
      seen.push(status.state);
    });
    expect(end).toBe("complete");
    expect(fake.indexCalls).toHaveLength(3);
    expect(seen).toEqual([
      SymbolIndexState.INDEXING,
      SymbolIndexState.INDEXING,
      SymbolIndexState.COMPLETE,
    ]);
  });

  it("joins the round running for the same commit", async () => {
    const fake = daemon();
    fake.indexStatuses = [indexing, complete];
    const indexer = new Indexer();
    const first = indexer.start(fake.connection(), params(""), "abc", () => undefined);
    const second = indexer.start(fake.connection(), params(""), "abc", () => undefined);
    expect(await second).toBe("complete");
    expect(await first).toBe("complete");
    expect(fake.indexCalls).toHaveLength(2);
  });

  it("stops at the next return once the point moved", async () => {
    const fake = daemon();
    fake.indexStatuses = [indexing];
    const indexer = new Indexer();
    const end = await indexer.start(fake.connection(), params(""), "abc", () => {
      indexer.moved("def");
    });
    expect(end).toBe("moved");
    expect(fake.indexCalls).toHaveLength(1);
  });

  it("gives up after two minutes of polling", async () => {
    let clock = 0;
    const fake = daemon();
    fake.indexStatuses = [indexing];
    const indexer = new Indexer(() => clock);
    const end = await indexer.start(fake.connection(), params(""), "abc", () => {
      clock += INDEX_GIVE_UP_MS / 2;
    });
    expect(end).toBe("gave-up");
    expect(fake.indexCalls).toHaveLength(2);
  });

  it("makes no further call after stop", async () => {
    const fake = daemon();
    fake.indexStatuses = [indexing];
    const indexer = new Indexer();
    const end = await indexer.start(fake.connection(), params(""), "abc", () => {
      indexer.stop();
    });
    expect(end).toBe("moved");
    expect(fake.indexCalls).toHaveLength(1);
  });
});

describe("filesParams and filesHref", () => {
  it("round-trips every parameter and drops empty ones", () => {
    const query = "rev=main&path=a%2Fb.py&line=2&symbol=parse&at=op1";
    expect(filesParams(REPO, query)).toEqual({
      repo: REPO,
      rev: "main",
      path: "a/b.py",
      line: "2",
      symbol: "parse",
      at: "op1",
    });
    expect(filesHref(filesParams(REPO, query))).toBe(`/repos/${REPO}/files?${query}`);
    expect(filesHref({ repo: REPO, path: "a/b.py", line: "", symbol: "", rev: "", at: "" })).toBe(
      `/repos/${REPO}/files?path=a%2Fb.py`,
    );
  });
});
