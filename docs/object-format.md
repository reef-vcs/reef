# Reef object format

The Reef object backend's format is fixed by [ADR 0128](adr/0128-reef-object-backend.md), decisions 1 to 5 and 15, and its amendment of 2026-12-27 (#698). This page restates it for the specification work of R6.02, with the pinned vectors. `reef-objects` is the reference implementation; its vectors are in [chunking.json](../crates/reef-objects/tests/vectors/chunking.json) and [objects.json](../crates/reef-objects/tests/vectors/objects.json), written by `cargo run -p reef-objects --example write_vectors` and recomputed by the tests.

## Object ids

An object's id is BLAKE3 with a derived key over its canonical encoding:

```text
id = BLAKE3.derive_key("reef-vcs object v1", encoding)   // 32 bytes
```

`encoding` begins with the kind byte, so a blob whose bytes look like a tree is a blob. Object format version 1 has this one context string; a second format would use another context string and be a migration.

## Encoding primitives

- `u8`: one byte.
- `uvarint`: unsigned LEB128 in its shortest form, at most 9 bytes (values below 2^63).
- `i64be`, `i32be`: big-endian two's complement.
- `id`: 32 bytes.
- `lbytes`: `uvarint` length, then that many bytes.

A decoder refuses a non-minimal `uvarint`, trailing bytes, and any rule below that fails. An encoding is at most 16 MiB (16,777,216 bytes). A chunk list's children's kinds are checked as the children are read, and by the store's `COMPLETE` rule (ADR 0127 decision 7).

## Kinds

| Kind | Byte | Encoding after the kind byte, in order | Rules |
| --- | --- | --- | --- |
| Blob | `0x01` | the content | at most 262,144 bytes |
| Chunk list | `0x02` | `level:u8`, `total_size:uvarint`, `count:uvarint`, then `count` × (`child:id`, `child_size:uvarint`) | `count` 2 to 1,024; `level` 0 to 4; every `child_size` ≥ 1 and they sum to `total_size`; a level-0 list's children are blobs; a level-n list's children are level-(n−1) chunk lists, except the last, which may be any lower-level list or a blob; an encoding is at most 41,997 bytes |
| Symlink | `0x03` | the target | at most 65,535 bytes; reading a symlink requires UTF-8 |
| Tree | `0x04` | `count:uvarint`, then `count` entries: `name:lbytes`, `type:u8`, payload, and `git_mode:lbytes` when the type's high bit is set | names UTF-8, non-empty, not `.` or `..`, without `/` or NUL, strictly ascending by bytes |
| Commit | `0x05` | `parents`: `uvarint` count and ids; `predecessors`: count and ids; `trees`: count and ids; `labels`: count and `lbytes` each; `change_id`: 16 bytes; `description:lbytes`; `author`; `committer`; `git_origin:lbytes`; `signature:lbytes` | at least one parent; `trees` count odd; `labels` count 0, or equal to `trees` count when that is above 1; text fields UTF-8 |

A tree entry's type is `0x01` regular file (payload `id`, then `size:uvarint`, the content's length in bytes), `0x02` executable file (the same), `0x03` symlink (`id`, of the symlink object), `0x04` tree (`id`), or `0x05` git submodule (payload `lbytes`, 20 or 32 bytes, the commit id jj holds in `TreeValue::GitSubmodule`).

`type | 0x80` adds `git_mode`, the entry's mode in the git tree it was imported from: the bytes that tree held before the space, 1 to 16 of them, each `0` to `7`, with a value (read as octal, leading zeros ignored) of at most `0o177777`. It is present only when those bytes are not the canonical spelling for the type: `100644` (file), `100755` (executable), `120000` (symlink), `40000` (tree), `160000` (submodule). So a zero-padded `040000` or `0100644` is stored. jj-lib never sees or writes it.

A `git_mode` also has its entry's type, and a decoder refuses one that does not. With `v` its value, `v & 0o170000` is `0o100000` for both file types (with `v & 0o100` clear for `0x01` and set for `0x02`), `0o120000` for `0x03`, `0o040000` for `0x04`, and `0o160000` for `0x05`.

A signature is `name:lbytes`, `email:lbytes`, `millis:i64be`, `tz_minutes:i32be`, as jj's `Signature` and `Timestamp`. `trees` is the commit's `root_tree` in `Merge`'s order (add, remove, add, …); empty `labels` stands for a resolved merge. `git_origin` is empty or the raw body of the git commit this commit was converted from. `signature` is empty or the bytes jj's signing function returned for the encoding up to and excluding the `signature` field; it is last, so the signed data is a prefix.

## Limits

| Limit | Value |
| --- | --- |
| Object encoding | 16 MiB (16,777,216 bytes) |
| Blob | 262,144 bytes (`CHUNK_MAX`) |
| Symlink target | 65,535 bytes |
| Chunk list count | 2 to 1,024 children (`LIST_FANOUT`) |
| Chunk list level | 0 to 4 |
| Chunk list encoding | at most 41,997 bytes |
| Whole object on the store wire | 1 MiB (`MAX_WHOLE`); larger trees and commits travel in parts |

## Constants

The empty tree's encoding is `04 00`; its id is `8c78e4dbafd0deac3a94f297ae82b3a4e9e049849699e01bc03f936f6c681c44`. The empty file is one empty blob (`01`); its id is `6486141ccd7b1ec545031f6146f44eb19326518fc0a6a83f41cd7942db602a35`. The root commit (32 zero bytes) is never stored or sent; it appears as a parent id.

## The chunker

A file's id is a function of its content: the chunker cuts the content into chunks. One chunk makes the file a blob and the `FileId` is the blob's id. More chunks make each a blob and the file a chunk list: up to 1,024 chunks are one level-0 list; beyond that, consecutive runs of 1,024 entries, the last run shorter, become lists of the level below, repeated until one list remains, and a run of one entry is carried up as that entry rather than wrapped. The `FileId` is the top list's id.

```text
MIN = 16384   AVG = 65536   MAX = 262144
MASK_S = 0xFFFF_8000_0000_0000      (17 high bits, used before AVG)
MASK_L = 0xFFFE_0000_0000_0000      (15 high bits, used from AVG)
GEAR[b] = u64::from_le_bytes(first 8 bytes of
          blake3::derive_key("reef-vcs 2026-12-24 fastcdc gear v1", &[b]))   for b in 0..=255

cut(data) -> length of the next chunk:
  n = len(data)
  if n <= MIN: return n
  end = min(n, MAX);  normal = min(end, AVG);  h = 0;  i = MIN
  while i < normal: h = (h << 1) wrapping+ GEAR[data[i]]; i += 1; if h & MASK_S == 0: return i
  while i < end:    h = (h << 1) wrapping+ GEAR[data[i]]; i += 1; if h & MASK_L == 0: return i
  return end
```

The content is cut repeatedly from its start, with `h` starting at 0 for each chunk, into chunks of 16,385 to 262,144 bytes, the last possibly shorter (the first test is after byte 16,384, so no chunk but the last is exactly `MIN`). `AVG` is where the mask changes, not the mean; nothing cuts in the first 16 KiB and 17 bits apply until 64 KiB, so on random content the mean chunk is about 78 KiB. `cut` reads at most `MAX` bytes, so a streaming writer calls it only when it holds at least `MAX` bytes or has reached the end; the cuts then depend on the content alone, not on how it was read. The gear table's 256 little-endian `u64` values have BLAKE3 `d4f7b0cfe41ef81e2a19a7cd222f837b959432b19f153fd19961111be2d7ee16`; `GEAR[0..4]` are `0x7b1b369728e310fb`, `0x50de62fb77a04196`, `0x92bc107d200ae6d0`, `0x7f26a420c8d8b28e` and `GEAR[255]` is `0x76fa2933408a0d16`.

A reader checks each child's length against its entry and the sum against `total_size`. A list whose cuts are not canonical still decodes and reads; it only fails to share an id with the canonical one, and `reef fsck` reports it.

## Test vectors

`Sn` is the XOF output of `blake3::Hasher::new_derive_key("reef-vcs 2026-12-24 test vectors v1")` updated with `n` as 8 little-endian bytes. The pair vectors are `S6[..3 MiB] ‖ M ‖ S7[..4 MiB]` and `S8[..4 MiB] ‖ M ‖ S9[..3 MiB]` with `M = S5[..5 MiB]`; they share 64 chunks, 5,097,471 bytes, 97.2% of `M`.

| Vector | Length | Chunks | List levels (emission order) | `FileId` |
| --- | --- | --- | --- | --- |
| `empty` | 0 | 1 | - | `6486141ccd7b1ec545031f6146f44eb19326518fc0a6a83f41cd7942db602a35` |
| `zeros-1` | 1 | 1 | - | `6a90320bbc6bb78aac001062e737dd1ac7797ceaf6a971a3aef642677fb0c81a` |
| `zeros-16384` | 16384 | 1 | - | `304cf331407b8f4af8dc5c949850a3932bd72abb0a7147b6162753f5c912d351` |
| `zeros-16385` | 16385 | 1 | - | `02d76c657f8de0c13456454084f8146eb45584a1ebe292d4100e0c5f6d00d7a4` |
| `zeros-262144` | 262144 | 1 | - | `56614551a08eb00a2b3d5573ce29ace914c78004bb4a2bce27bee9c234a3c235` |
| `zeros-1048576` | 1048576 | 4 | 0 | `0eb1f535715677dfe09cb43f7984f3e3e5ae2f82f2276fb032de316ac218ed9a` |
| `seeded-100kib` | 102400 | 1 | - | `7bf978db60396794cdb446e1de87a399c5d5deb65ebef553fa1e540ea38bd25e` |
| `seeded-1mib` | 1048576 | 12 | 0 | `5d062b76a4b8d8976d29671b375f92987f59126cbac71e2479c6659009f70da7` |
| `seeded-10mib` | 10485760 | 131 | 0 | `386d72866081019cdb868a235ce49c312a35c414b539822e09d27be33aa12d4c` |
| `seeded-100mib` | 104857600 | 1304 | 0, 0, 1 | `b1c77527fecde86d465a60d8dcc985ba1b755290a49498690da8275d75d49aec` |
| `pair-a` | 12582912 | 159 | 0 | `0b3432fa13499665051b3b6eb6744791b290493b74b164bf6fc44a8ef43f3acc` |
| `pair-b` | 12582912 | 155 | 0 | `c666a584ee4489d469f8f222e1cca9d090b36f525a4bf57bae2839318ae5c929` |

The seeded vectors use `Sn` with seed `n`: 100 KiB seed 1 (one chunk above `MIN` with no cut, so a blob), 1 MiB seed 2, 10 MiB seed 3 and 100 MiB seed 4 (1,304 chunks under three lists on two levels).

## References and conflicts

A commit references its parents and its trees; a tree references its file, symlink and tree entries; a chunk list references its children. Predecessors and submodule ids are not references. A commit's references can name `ROOT_COMMIT` (a root commit's parent) or `EMPTY_TREE`; neither is stored or sent, so walks skip them. Conflicts are not objects: a conflicted commit lists its tree terms and labels, which is all jj 0.47 stores, and a conflicted tree has no evidence.

## Git ids

`reef_objects::git` recomputes git's object ids for both SHA-1 (collision-detecting, through `sha1dc`) and SHA-256:

- a blob's id is git's `blob <len>\0` hash of its content;
- a tree's id is git's `tree <len>\0` hash of its entries in git's order (a directory sorted as its name plus `/`), with modes in git's octal spelling;
- a commit's id is git's `commit <len>\0` hash of `git_origin`.

`origin_tree` reads the raw object id from the first line of a commit body, its lowercase-hex `tree` header. `origin_signature(kind, git_origin)` returns a commit body's signature and the body without that header, reading `gpgsig` for SHA-1 and `gpgsig-sha256` for SHA-256 and keeping each line's terminator in the signature. `reef_objects::git::tree_id` recomputes git's id for any Reef tree from its content, writing each entry's mode bytes as they are (a `git_mode` such as `100664` or `040000`, else the canonical spelling); a directory is sorted as `name/` by its file type, not only at the canonical `40000` mode.
