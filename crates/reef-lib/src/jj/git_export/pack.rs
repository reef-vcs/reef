//! A [`GitObjectSink`] that writes a git pack and its version 2 index, with deltas against
//! the last version of the same path. The pack needs no object outside itself.
//!
//! git writes objects of one pack as they are given and does not look for deltas between
//! them again, on a repack or a push, so a pack without deltas stays many times too large.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Read, Seek as _, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

use gix::objs::Kind;
use gix::zlib::{Compression, stream::deflate};

use super::GitObjectSink;

/// How large an object may be to be kept as a base or written as a delta. A larger one is
/// streamed whole.
const MAX_DELTA_OBJECT: u64 = 16 << 20;

/// How many bytes of last versions are kept to write deltas against. The oldest go first,
/// and what comes after them is written whole.
const MAX_BASE_BYTES: usize = 128 << 20;

/// git's own default: each level costs a reader one more object.
const MAX_CHAIN: u8 = 50;

/// The block the delta encoder matches by.
const BLOCK: usize = 16;

const OFS_DELTA: u8 = 6;

/// One object written.
pub(super) struct Packed {
    pub id: gix::ObjectId,
    pub offset: u64,
    /// Its type and size, when it was streamed whole: a reader streams it too.
    pub streamed: Option<(Kind, u64)>,
    crc: u32,
}

struct Base {
    stamp: u64,
    kind: Kind,
    content: Vec<u8>,
    offset: u64,
    depth: u8,
}

/// The last versions kept, by id, and in the order they came.
#[derive(Default)]
struct Bases {
    by_id: HashMap<gix::ObjectId, Base>,
    by_age: BTreeMap<u64, gix::ObjectId>,
    bytes: usize,
    stamp: u64,
}

impl Bases {
    fn take(&mut self, id: gix::ObjectId) -> Option<Base> {
        let base = self.by_id.remove(&id)?;
        self.by_age.remove(&base.stamp);
        self.bytes -= base.content.len();
        Some(base)
    }

    fn insert(&mut self, id: gix::ObjectId, mut base: Base) {
        self.stamp += 1;
        base.stamp = self.stamp;
        self.bytes += base.content.len();
        self.by_age.insert(base.stamp, id);
        self.by_id.insert(id, base);
        while self.bytes > MAX_BASE_BYTES {
            let Some((_, oldest)) = self.by_age.pop_first() else {
                break;
            };
            if let Some(base) = self.by_id.remove(&oldest) {
                self.bytes -= base.content.len();
            }
        }
    }
}

/// The file being written, with the place and checksum of the entry under way.
struct Out {
    file: BufWriter<File>,
    offset: u64,
    crc: u32,
}

impl Write for Out {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file.write_all(buf)?;
        self.offset += buf.len() as u64;
        self.crc = crc32(self.crc, buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// Makes the new file `path`, and opens nothing that is already there, a link included.
pub(super) fn create_new(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(path)
}

pub(super) struct PackSink {
    out: Out,
    hash: gix::hash::Kind,
    entries: Vec<Packed>,
    held: HashSet<gix::ObjectId>,
    bases: Bases,
}

impl PackSink {
    /// A pack in the new file `path`.
    pub(super) fn create(path: &Path, hash: gix::hash::Kind) -> io::Result<Self> {
        let mut out = Out {
            file: BufWriter::new(create_new(path)?),
            offset: 0,
            crc: 0,
        };
        // The count is written when it is known.
        out.write_all(b"PACK\0\0\0\x02\0\0\0\0")?;
        Ok(Self {
            out,
            hash,
            entries: Vec::new(),
            held: HashSet::new(),
            bases: Bases::default(),
        })
    }

    /// How many bytes the pack takes so far.
    pub(super) fn written(&self) -> u64 {
        self.out.offset
    }

    /// Completes the pack, writes its index to the new file `index`, and syncs both. Returns
    /// the pack's checksum, which names it, and the objects in it; `None` for a pack of no
    /// objects, which no reader needs.
    pub(super) fn finish(mut self, index: &Path) -> io::Result<Option<(String, Vec<Packed>)>> {
        if self.entries.is_empty() {
            return Ok(None);
        }
        let count = u32::try_from(self.entries.len())
            .map_err(|_| io::Error::other("a pack holds at most 4,294,967,295 objects"))?;
        let mut file = self.out.file.into_inner()?;
        file.seek(SeekFrom::Start(8))?;
        file.write_all(&count.to_be_bytes())?;
        file.seek(SeekFrom::Start(0))?;
        let mut hasher = gix::hash::hasher(self.hash);
        let mut buffer = vec![0; 1 << 16];
        loop {
            let n = file.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            hasher.update(&buffer[..n]);
        }
        let checksum = hasher.try_finalize().map_err(io::Error::other)?;
        file.write_all(checksum.as_bytes())?;
        file.sync_all()?;

        self.entries.sort_by_key(|entry| entry.id);
        write_index(index, self.hash, &self.entries, checksum)?;
        Ok(Some((checksum.to_string(), self.entries)))
    }

    /// The header of an entry of type `kind` whose data is `size` bytes.
    fn header(&mut self, kind: u8, mut size: u64) -> io::Result<()> {
        let mut bytes = Vec::with_capacity(10);
        let mut byte = (kind << 4) | low(size & 0x0f);
        size >>= 4;
        while size != 0 {
            bytes.push(byte | 0x80);
            byte = low(size & 0x7f);
            size >>= 7;
        }
        bytes.push(byte);
        self.out.write_all(&bytes)
    }

    /// Compresses `data` into the entry under way, and returns its length.
    fn compress(&mut self, data: &mut dyn Read) -> io::Result<u64> {
        let mut compressed = deflate::Write::new(&mut self.out, Compression::DEFAULT);
        let read = io::copy(data, &mut compressed)?;
        compressed.flush()?;
        Ok(read)
    }

    /// How far back the entry at `offset` finds its base.
    fn distance(&mut self, mut distance: u64) -> io::Result<()> {
        let mut bytes = [0; 10];
        let mut at = bytes.len() - 1;
        bytes[at] = low(distance & 0x7f);
        loop {
            distance >>= 7;
            if distance == 0 {
                break;
            }
            distance -= 1;
            at -= 1;
            bytes[at] = 0x80 | low(distance & 0x7f);
        }
        self.out.write_all(&bytes[at..])
    }
}

fn type_number(kind: Kind) -> u8 {
    match kind {
        Kind::Commit => 1,
        Kind::Tree => 2,
        Kind::Blob => 3,
        Kind::Tag => 4,
    }
}

impl GitObjectSink for PackSink {
    fn put(
        &mut self,
        kind: Kind,
        id: gix::ObjectId,
        size: u64,
        body: &mut dyn Read,
        base: Option<gix::ObjectId>,
    ) -> io::Result<()> {
        // A pack holds an object once: git refuses one that holds it twice.
        if !self.held.insert(id) {
            return Ok(());
        }
        let offset = self.out.offset;
        self.out.crc = 0;
        let short = || io::Error::other(format!("object {id} is not {size} bytes"));
        if size > MAX_DELTA_OBJECT {
            self.header(type_number(kind), size)?;
            if self.compress(body)? != size {
                return Err(short());
            }
        } else {
            let mut content = Vec::new();
            body.read_to_end(&mut content)?;
            if content.len() as u64 != size {
                return Err(short());
            }
            let delta = base
                .and_then(|base| self.bases.take(base))
                .filter(|base| base.kind == kind && base.depth < MAX_CHAIN)
                .and_then(|base| {
                    let delta = delta(&base.content, &content);
                    (delta.len() < content.len() / 2).then_some((delta, base))
                });
            let depth = if let Some((delta, base)) = delta {
                self.header(OFS_DELTA, delta.len() as u64)?;
                self.distance(offset - base.offset)?;
                self.compress(&mut &*delta)?;
                base.depth + 1
            } else {
                self.header(type_number(kind), size)?;
                self.compress(&mut &*content)?;
                0
            };
            let base = Base {
                stamp: 0,
                kind,
                content,
                offset,
                depth,
            };
            self.bases.insert(id, base);
        }
        self.entries.push(Packed {
            id,
            offset,
            streamed: (size > MAX_DELTA_OBJECT).then_some((kind, size)),
            crc: self.out.crc,
        });
        Ok(())
    }
}

/// git's version 2 index of `entries`, which are in id order.
fn write_index(
    path: &Path,
    hash: gix::hash::Kind,
    entries: &[Packed],
    pack: gix::ObjectId,
) -> io::Result<()> {
    let mut bytes = b"\xfftOc\0\0\0\x02".to_vec();
    let mut fanout = [0u32; 256];
    for entry in entries {
        fanout[usize::from(entry.id.as_bytes()[0])] += 1;
    }
    let mut total = 0;
    for count in fanout {
        total += count;
        bytes.extend_from_slice(&total.to_be_bytes());
    }
    for entry in entries {
        bytes.extend_from_slice(entry.id.as_bytes());
    }
    for entry in entries {
        bytes.extend_from_slice(&entry.crc.to_be_bytes());
    }
    // An offset past 31 bits goes to a table of its own, named by its place there.
    let mut large = Vec::new();
    for entry in entries {
        let small = u32::try_from(entry.offset)
            .ok()
            .filter(|offset| offset >> 31 == 0);
        let small = small.unwrap_or_else(|| {
            large.extend_from_slice(&entry.offset.to_be_bytes());
            0x8000_0000 | u32::try_from(large.len() / 8 - 1).unwrap_or_default()
        });
        bytes.extend_from_slice(&small.to_be_bytes());
    }
    bytes.extend_from_slice(&large);
    bytes.extend_from_slice(pack.as_bytes());
    let mut hasher = gix::hash::hasher(hash);
    hasher.update(&bytes);
    let checksum = hasher.try_finalize().map_err(io::Error::other)?;
    bytes.extend_from_slice(checksum.as_bytes());
    let mut file = create_new(path)?;
    file.write_all(&bytes)?;
    file.sync_all()
}

/// The lowest eight bits of `value`.
fn low(value: impl Into<u64>) -> u8 {
    value.into().to_le_bytes()[0]
}

const CRC: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut n = 0;
    let mut first = 0;
    while n < 256 {
        let mut c = first;
        let mut bit = 0;
        while bit < 8 {
            c = if c & 1 == 1 {
                0xedb8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            bit += 1;
        }
        table[n] = c;
        n += 1;
        first += 1;
    }
    table
};

/// zlib's CRC-32 of `bytes` after those that gave `crc`.
fn crc32(crc: u32, bytes: &[u8]) -> u32 {
    !bytes.iter().fold(!crc, |c, byte| {
        CRC[usize::from(c.to_le_bytes()[0] ^ byte)] ^ (c >> 8)
    })
}

/// A git delta that turns `base` into `new`: each 16-byte block of `base` found in `new`,
/// grown as far as both agree, is copied, and the rest is inserted.
fn delta(base: &[u8], new: &[u8]) -> Vec<u8> {
    let mut blocks: HashMap<&[u8], usize> = HashMap::with_capacity(base.len() / BLOCK);
    for (n, block) in base.as_chunks::<BLOCK>().0.iter().enumerate() {
        blocks.entry(block).or_insert(n * BLOCK);
    }
    let mut out = Vec::new();
    push_size(&mut out, base.len());
    push_size(&mut out, new.len());
    let (mut at, mut inserted) = (0, 0);
    while at + BLOCK <= new.len() {
        let Some(&found) = blocks.get(&new[at..at + BLOCK]) else {
            at += 1;
            continue;
        };
        let (mut start, mut from) = (at, found);
        while start > inserted && from > 0 && new[start - 1] == base[from - 1] {
            start -= 1;
            from -= 1;
        }
        let (mut end, mut to) = (at + BLOCK, found + BLOCK);
        while end < new.len() && to < base.len() && new[end] == base[to] {
            end += 1;
            to += 1;
        }
        push_insert(&mut out, &new[inserted..start]);
        push_copy(&mut out, from, end - start);
        at = end;
        inserted = end;
    }
    push_insert(&mut out, &new[inserted..]);
    out
}

fn push_size(out: &mut Vec<u8>, mut size: usize) {
    while size >= 0x80 {
        out.push(low(size as u64) | 0x80);
        size >>= 7;
    }
    out.push(low(size as u64));
}

fn push_insert(out: &mut Vec<u8>, bytes: &[u8]) {
    for chunk in bytes.chunks(127) {
        out.push(low(chunk.len() as u64));
        out.extend_from_slice(chunk);
    }
}

/// Copy instructions of at most 64 KiB each, which a size of no bytes means. Only the bytes
/// of the offset and size that are not zero are written, as the instruction's bits say.
fn push_copy(out: &mut Vec<u8>, mut from: usize, mut length: usize) {
    while length > 0 {
        let size = length.min(0x1_0000);
        let instruction = out.len();
        out.push(0x80);
        let written = if size == 0x1_0000 { 0 } else { size };
        let fields = (0..4)
            .map(|n| (n, from >> (8 * n)))
            .chain((0..2).map(|n| (4 + n, written >> (8 * n))));
        for (bit, value) in fields {
            let byte = low(value as u64);
            if byte != 0 {
                out[instruction] |= 1 << bit;
                out.push(byte);
            }
        }
        from += size;
        length -= size;
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    fn git(repo: &Path, args: &[&str]) -> Vec<u8> {
        let output = Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    fn blob(content: &[u8]) -> gix::ObjectId {
        gix::objs::compute_hash(gix::hash::Kind::Sha1, Kind::Blob, content).unwrap()
    }

    /// Versions that make the encoder copy more than one instruction takes, insert more
    /// than one takes, and find nothing at all; an object given twice; and a streamed one.
    #[test]
    fn git_reads_every_object_of_a_pack() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q", "--bare"]);
        let first: Vec<u8> = (0..60_000u32)
            .flat_map(|line| format!("line {line}\n").into_bytes())
            .collect();
        let mut second = first.clone();
        second.splice(100..100, std::iter::repeat_n(b'x', 1000));
        second.extend_from_slice(b"one more line\n");
        let unlike: Vec<u8> = (0..5000u32).flat_map(u32::to_le_bytes).collect();
        let large = vec![7; usize::try_from(MAX_DELTA_OBJECT).unwrap() + 1];
        let contents: [&[u8]; 6] = [&first, &second, b"", &unlike, &large, &first];

        let temporary = dir.path().join("pack.tmp");
        let mut sink = PackSink::create(&temporary, gix::hash::Kind::Sha1).unwrap();
        let mut last = None;
        for content in contents {
            let id = blob(content);
            let size = content.len() as u64;
            sink.put(Kind::Blob, id, size, &mut &*content, last)
                .unwrap();
            last = Some(id);
        }
        let index = dir.path().join("idx.tmp");
        let (checksum, objects) = sink.finish(&index).unwrap().unwrap();
        assert_eq!(objects.len(), 5);
        let name = dir.path().join(format!("objects/pack/pack-{checksum}"));
        std::fs::rename(&temporary, name.with_extension("pack")).unwrap();
        std::fs::rename(&index, name.with_extension("idx")).unwrap();

        let index = name.with_extension("idx");
        let listed = git(dir.path(), &["verify-pack", "-v", index.to_str().unwrap()]);
        let listed = String::from_utf8_lossy(&listed);
        assert!(listed.contains("chain length = 1: 1 object"), "{listed}");
        for content in contents {
            let id = blob(content).to_string();
            assert_eq!(git(dir.path(), &["cat-file", "blob", &id]), content);
        }
    }

    #[test]
    fn a_pack_of_nothing_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let sink = PackSink::create(&dir.path().join("pack"), gix::hash::Kind::Sha1).unwrap();
        assert!(sink.finish(&dir.path().join("idx")).unwrap().is_none());
    }

    #[test]
    fn the_oldest_base_is_dropped_first() {
        let mut bases = Bases::default();
        let size = usize::try_from(MAX_DELTA_OBJECT).unwrap();
        let ids: Vec<gix::ObjectId> = (0..=MAX_BASE_BYTES / size)
            .map(|n| blob(&n.to_le_bytes()))
            .collect();
        for id in &ids {
            let base = Base {
                stamp: 0,
                kind: Kind::Blob,
                content: vec![0; size],
                offset: 0,
                depth: 0,
            };
            bases.insert(*id, base);
        }
        assert!(bases.bytes <= MAX_BASE_BYTES);
        assert!(bases.take(ids[0]).is_none());
        assert!(bases.take(ids[1]).is_some());
    }

    /// An offset past 31 bits goes to the index's second table, which a pack over 2 GiB
    /// needs.
    #[test]
    fn a_large_offset_reads_back_from_the_index() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("idx");
        let offsets = [12, 1 << 31, (1 << 40) + 5];
        let entries: Vec<Packed> = offsets
            .iter()
            .zip(1u8..)
            .map(|(&offset, n)| Packed {
                id: gix::ObjectId::from([n; 20]),
                offset,
                streamed: None,
                crc: 0,
            })
            .collect();
        let pack = gix::ObjectId::from([9; 20]);
        write_index(&path, gix::hash::Kind::Sha1, &entries, pack).unwrap();
        let read = gix::odb::pack::index::File::at(&path, gix::hash::Kind::Sha1).unwrap();
        for (n, offset) in (0..).zip(offsets) {
            assert_eq!(read.pack_offset_at_index(n), offset);
        }
    }
}
