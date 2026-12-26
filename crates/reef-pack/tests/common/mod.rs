//! Shared helpers for `reef-pack`'s integration tests: object builders, deterministic content,
//! index inspection and child-process handshakes for crash and two-instance tests.

#![allow(
    dead_code,
    unreachable_pub,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "shared by several test binaries, each using part of it"
)]

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};

use reef_objects::object::{Commit, Entry, EntryValue, Object, Person, Tree};
use reef_objects::{ObjectId, decode};
use reef_pack::ObjectCache;

/// A blob's encoding and id.
pub fn blob(content: &[u8]) -> (ObjectId, Vec<u8>) {
    let mut encoding = Vec::with_capacity(1 + content.len());
    encoding.push(1);
    encoding.extend_from_slice(content);
    (ObjectId::of(&encoding), encoding)
}

/// A symlink's encoding and id.
pub fn symlink(target: &[u8]) -> (ObjectId, Vec<u8>) {
    let mut encoding = Vec::with_capacity(1 + target.len());
    encoding.push(3);
    encoding.extend_from_slice(target);
    (ObjectId::of(&encoding), encoding)
}

/// One entry of a test tree.
#[derive(Clone)]
pub enum TreeEntry {
    /// A regular file with an explicit size.
    File {
        /// The entry name.
        name: String,
        /// The file's root object id.
        id: ObjectId,
        /// Whether the executable bit is set.
        executable: bool,
        /// The recorded size.
        size: u64,
    },
    /// A subdirectory.
    Dir {
        /// The entry name.
        name: String,
        /// The subdirectory tree's id.
        id: ObjectId,
    },
}

/// A tree encoding and id.
pub fn tree(entries: &[TreeEntry]) -> (ObjectId, Vec<u8>) {
    let mut entries: Vec<&TreeEntry> = entries.iter().collect();
    entries.sort_by(|a, b| entry_name(a).cmp(entry_name(b)));
    let entries = entries
        .into_iter()
        .map(|entry| match entry {
            TreeEntry::File {
                name,
                id,
                executable,
                size,
            } => Entry {
                name: name.as_str(),
                value: EntryValue::File {
                    id: *id,
                    executable: *executable,
                    size: *size,
                },
                git_mode: None,
            },
            TreeEntry::Dir { name, id } => Entry {
                name: name.as_str(),
                value: EntryValue::Tree(*id),
                git_mode: None,
            },
        })
        .collect();
    let mut encoding = Vec::new();
    Object::Tree(Tree { entries }).encode(&mut encoding);
    (ObjectId::of(&encoding), encoding)
}

fn entry_name(entry: &TreeEntry) -> &str {
    match entry {
        TreeEntry::File { name, .. } | TreeEntry::Dir { name, .. } => name,
    }
}

/// A commit encoding and id. `git_origin` is empty or a raw git commit body.
pub fn commit(parents: &[ObjectId], trees: &[ObjectId], git_origin: &[u8]) -> (ObjectId, Vec<u8>) {
    let person = Person {
        name: "Ada Lovelace",
        email: "ada@example.com",
        millis: 1_700_000_000_123,
        tz_minutes: 0,
    };
    let commit = Commit {
        parents: parents.to_vec(),
        predecessors: Vec::new(),
        trees: trees.to_vec(),
        labels: Vec::new(),
        change_id: [0x44; 16],
        description: "test commit\n",
        author: person.clone(),
        committer: person,
        git_origin,
        signature: &[],
    };
    let mut encoding = Vec::new();
    Object::Commit(commit).encode(&mut encoding);
    (ObjectId::of(&encoding), encoding)
}

/// Deterministic pseudo-random, incompressible bytes (`SplitMix64`).
pub fn pseudo_random(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        for byte in z.to_le_bytes() {
            if out.len() == len {
                break;
            }
            out.push(byte);
        }
    }
    out
}

/// Opens the index database read-only.
pub fn inspect_index(dir: &Path) -> rusqlite::Connection {
    rusqlite::Connection::open(dir.join("index.sqlite3")).unwrap()
}

/// `packs(name, state, length, live)`, ordered by name.
pub fn pack_rows(dir: &Path) -> Vec<(String, i64, i64, i64)> {
    let conn = inspect_index(dir);
    let mut stmt = conn
        .prepare("SELECT name, state, length, live FROM packs ORDER BY name")
        .unwrap();
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap();
    rows.map(Result::unwrap).collect()
}

/// One `objects` row: `(id, kind, pack, offset, stored, raw_len, added_at, on_store)`.
pub type RawObjectRow = (Vec<u8>, i64, i64, i64, i64, i64, i64, i64);

/// `objects(id, kind, pack, offset, stored, raw_len, added_at, on_store)`, ordered by id.
pub fn object_rows(dir: &Path) -> Vec<RawObjectRow> {
    let conn = inspect_index(dir);
    let mut stmt = conn
        .prepare(
            "SELECT id, kind, pack, offset, stored, raw_len, added_at, on_store \
             FROM objects ORDER BY id",
        )
        .unwrap();
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
            ))
        })
        .unwrap();
    rows.map(Result::unwrap).collect()
}

/// Asserts every row of `objects` ends inside its pack's `length`, every pack file is at least
/// its `length`, and every row reads back verified.
pub fn assert_index_sound(cache: &ObjectCache, dir: &Path) {
    let conn = inspect_index(dir);
    let mut stmt = conn
        .prepare(
            "SELECT o.id, o.pack, o.offset, o.stored, p.name, p.length \
             FROM objects o JOIN packs p ON p.pack = o.pack",
        )
        .unwrap();
    let rows: Vec<(Vec<u8>, i64, i64, i64, String, i64)> = stmt
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    for (id, _pack, offset, stored, name, length) in rows {
        assert!(
            offset >= 32 && offset + stored <= length,
            "row {} at {offset}+{stored} past {name}'s length {length}",
            hex(&id)
        );
        let file_len = std::fs::metadata(dir.join("packs").join(format!("{name}.pack")))
            .unwrap_or_else(|error| panic!("pack {name}: {error}"))
            .len();
        assert!(
            file_len >= u64::try_from(length).unwrap(),
            "pack {name} is {file_len} bytes, shorter than its length {length}"
        );
        let reef_id = ObjectId::from_bytes(&id).unwrap();
        let bytes = cache
            .get(&reef_id)
            .unwrap_or_else(|error| panic!("get {}: {error}", hex(&id)))
            .unwrap_or_else(|| panic!("row {} is in the index but not readable", hex(&id)));
        assert_eq!(ObjectId::of(&bytes), reef_id);
        decode(&bytes).unwrap();
    }
}

/// Lowercase hex.
pub fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// A running child test process with line handshakes on stdin and stdout.
pub struct ChildProcess {
    child: Child,
    stdout: BufReader<ChildStdout>,
    stdin: ChildStdin,
}

impl ChildProcess {
    /// Spawns this test binary running the ignored `helper` test with `envs`.
    pub fn spawn(helper: &str, envs: &[(&str, &str)]) -> ChildProcess {
        let exe = std::env::current_exe().unwrap();
        let mut command = Command::new(exe);
        command
            .args(["--exact", helper, "--nocapture", "--ignored"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        for (key, value) in envs {
            command.env(key, value);
        }
        let mut child = command.spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        ChildProcess {
            child,
            stdout,
            stdin,
        }
    }

    /// Reads child output until a line contains `marker`.
    pub fn read_marker(&mut self, marker: &str) {
        let mut line = String::new();
        loop {
            line.clear();
            let read = self.stdout.read_line(&mut line).unwrap();
            assert!(
                read > 0,
                "child exited before printing marker {marker:?}; last line {line:?}"
            );
            if line.contains(marker) {
                return;
            }
        }
    }

    /// Sends one line to the child's stdin.
    pub fn send(&mut self, line: &str) {
        writeln!(self.stdin, "{line}").unwrap();
        self.stdin.flush().unwrap();
    }

    /// Closes the child's stdin and waits for it.
    pub fn finish(self) -> ExitStatus {
        let ChildProcess {
            mut child,
            stdin,
            stdout: _,
        } = self;
        drop(stdin);
        child.wait().unwrap()
    }

    /// Kills the child and waits for it.
    pub fn kill(&mut self) -> ExitStatus {
        let _ = self.child.kill();
        self.child.wait().unwrap()
    }
}
