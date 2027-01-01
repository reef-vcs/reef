//! `reef-export`: what makes a directory an export's, and what its refs are or are about to
//! be. One line each:
//!
//! ```text
//! reef export 1
//! hash sha1
//! ref <git id> <Reef commit id, or -> <full name>
//! pending-pack <checksum>
//! pending <git id> <Reef commit id, or -> <full name>
//! ```

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io;
use std::path::Path;

use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;

use super::{ExportDirError, MARKER, Result, io_at, write_atomically};

const HEADER: &str = "reef export 1";

/// A branch or tag as an export wrote it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Record {
    pub git: gix::ObjectId,
    /// The commit of ours it stands for; `None` for a tag of a file or a tree.
    pub commit: Option<CommitId>,
}

/// What a run is about to do.
#[derive(Clone, Debug)]
pub(super) struct Pending {
    /// The pack it adds, by its checksum in hex.
    pub pack: Option<String>,
    pub refs: BTreeMap<String, Record>,
}

#[derive(Clone, Debug)]
pub(super) struct Marker {
    pub hash: gix::hash::Kind,
    pub refs: BTreeMap<String, Record>,
    pub pending: Option<Pending>,
}

impl Marker {
    pub(super) fn new(hash: gix::hash::Kind) -> Self {
        Self {
            hash,
            refs: BTreeMap::new(),
            pending: None,
        }
    }

    /// The marker of `dir`, if it has one.
    pub(super) fn read(dir: &Path) -> Result<Option<Self>> {
        let path = dir.join(MARKER);
        let occupied = || ExportDirError::Occupied {
            dir: dir.to_owned(),
            why: format!("its {MARKER} is not an export's marker"),
        };
        match std::fs::symlink_metadata(&path) {
            Ok(found) if found.is_file() => {}
            Ok(_) => return Err(occupied()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io_at(&path)(error)),
        }
        let text = std::fs::read_to_string(&path).map_err(io_at(&path))?;
        Self::parse(&text).map(Some).ok_or_else(occupied)
    }

    fn parse(text: &str) -> Option<Self> {
        let mut lines = text.lines();
        if lines.next()? != HEADER {
            return None;
        }
        let hash = match lines.next()? {
            "hash sha1" => gix::hash::Kind::Sha1,
            "hash sha256" => gix::hash::Kind::Sha256,
            _ => return None,
        };
        let mut marker = Self::new(hash);
        let mut pending = Pending {
            pack: None,
            refs: BTreeMap::new(),
        };
        let mut is_pending = false;
        for line in lines {
            let (word, rest) = line.split_once(' ')?;
            match word {
                "ref" => {
                    let (name, record) = parse_record(rest)?;
                    marker.refs.insert(name, record);
                }
                "pending-pack" => {
                    // A name of a file to remove, so nothing but a checksum.
                    if !rest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                        return None;
                    }
                    pending.pack = Some(rest.to_owned());
                    is_pending = true;
                }
                "pending" => {
                    let (name, record) = parse_record(rest)?;
                    pending.refs.insert(name, record);
                    is_pending = true;
                }
                _ => return None,
            }
        }
        marker.pending = is_pending.then_some(pending);
        Some(marker)
    }

    /// Replaces the marker of `dir`, whole and synced.
    pub(super) fn write(&self, dir: &Path) -> Result<()> {
        let hash = match self.hash {
            gix::hash::Kind::Sha256 => "sha256",
            _ => "sha1",
        };
        let mut text = format!("{HEADER}\nhash {hash}\n");
        let mut records = |word: &str, refs: &BTreeMap<String, Record>| {
            for (name, record) in refs {
                let commit = record.commit.as_ref().map(CommitId::hex);
                let commit = commit.as_deref().unwrap_or("-");
                let _ = writeln!(text, "{word} {} {commit} {name}", record.git);
            }
        };
        records("ref", &self.refs);
        if let Some(pending) = &self.pending {
            records("pending", &pending.refs);
            if let Some(pack) = &pending.pack {
                let _ = writeln!(text, "pending-pack {pack}");
            }
        }
        write_atomically(&dir.join(MARKER), text.as_bytes())
    }
}

fn parse_record(text: &str) -> Option<(String, Record)> {
    let mut words = text.splitn(3, ' ');
    let git = gix::ObjectId::from_hex(words.next()?.as_bytes()).ok()?;
    let commit = match words.next()? {
        "-" => None,
        hex => Some(CommitId::try_from_hex(hex)?),
    };
    Some((words.next()?.to_owned(), Record { git, commit }))
}
