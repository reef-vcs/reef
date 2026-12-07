// R3.38 test 9: the Files page's paths, entry order, and what a file shows.
import { create } from "@bufbuild/protobuf";
import { describe, expect, it } from "vitest";
import { EntryType, FileEntrySchema } from "../gen/reef/api/v1/files_pb";
import {
  BINARY_PROBE,
  MAX_SHOWN,
  crumbs,
  decode,
  dirOf,
  isDirPath,
  nameOf,
  sortEntries,
} from "./files-logic";

const entry = (path: string, type = EntryType.FILE) =>
  create(FileEntrySchema, { path, type, fileId: type === EntryType.DIRECTORY ? "" : path });

const bytes = (text: string) => new TextEncoder().encode(text);

describe("files-logic", () => {
  it("names the directory, the file and the crumbs of a path", () => {
    expect([dirOf(""), dirOf("a/"), dirOf("a/b/"), dirOf("a/b.py"), dirOf("b.py")]).toEqual([
      "",
      "a",
      "a/b",
      "a",
      "",
    ]);
    expect(["", "a/", "a/b.py"].map(isDirPath)).toEqual([true, true, false]);
    expect(["", "a/", "a/b/", "a/b.py", "b.py"].map(nameOf)).toEqual([
      "",
      "a",
      "b",
      "b.py",
      "b.py",
    ]);
    expect(crumbs("")).toEqual([]);
    expect(crumbs("a/")).toEqual([{ name: "a", path: "a/" }]);
    expect(crumbs("a/b/")).toEqual([
      { name: "a", path: "a/" },
      { name: "b", path: "a/b/" },
    ]);
    expect(crumbs("a/b.py")).toEqual([{ name: "a", path: "a/" }]);
    expect(crumbs("b.py")).toEqual([]);
  });

  it("puts directories first and keeps the order otherwise", () => {
    const sorted = sortEntries([
      entry("a.py"),
      entry("src", EntryType.DIRECTORY),
      entry("b.py"),
      entry("lib", EntryType.DIRECTORY),
    ]);
    expect(sorted.map((each) => each.path)).toEqual(["src", "lib", "a.py", "b.py"]);
  });

  it("calls a file binary on a NUL in its first 8,000 bytes", () => {
    const early = new Uint8Array(BINARY_PROBE).fill(0x61);
    early[7_999] = 0;
    expect(decode(entry("a.bin"), early, BigInt(BINARY_PROBE)).kind).toBe("binary");
    const late = new Uint8Array(BINARY_PROBE + 1).fill(0x61);
    late[8_000] = 0;
    expect(decode(entry("a.bin"), late, BigInt(BINARY_PROBE + 1)).kind).toBe("text");
  });

  it("cuts a larger file at its last newline and says its size", () => {
    const content = bytes(`${"line\n".repeat(MAX_SHOWN / 5)}tail`);
    const shown = decode(entry("big.py"), content, BigInt(300 * 1024));
    expect(shown.kind).toBe("text");
    if (shown.kind !== "text") return;
    expect(shown.cut).toBe(true);
    expect(shown.size).toBe(BigInt(300 * 1024));
    expect(shown.lines.at(-1)).toBe("line");
    expect(shown.lines.join("\n").endsWith("tail")).toBe(false);
  });

  it("drops a CR before a line's newline and makes no empty line after the last", () => {
    const shown = decode(entry("a.py"), bytes("one\r\ntwo\n"), 9n);
    expect(shown.kind).toBe("text");
    if (shown.kind !== "text") return;
    expect(shown.lines).toEqual(["one", "two"]);
    expect(shown.cut).toBe(false);
  });

  it("shows a symlink's target and decodes invalid UTF-8 with a replacement", () => {
    expect(decode(entry("link", EntryType.SYMLINK), bytes("lib.py"), 6n)).toEqual({
      kind: "symlink",
      target: "lib.py",
    });
    const shown = decode(entry("a.txt"), new Uint8Array([0x61, 0xff, 0x62]), 3n);
    expect(shown.kind).toBe("text");
    if (shown.kind !== "text") return;
    expect(shown.lines).toEqual(["a\ufffdb"]);
  });
});
