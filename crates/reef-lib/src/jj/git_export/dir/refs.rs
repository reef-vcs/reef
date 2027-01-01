//! The refs of an export directory, read and written as files: `packed-refs`, which one
//! rename replaces, and the loose refs somebody's git may have written over it.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io;
use std::path::Path;

use super::{ExportDirError, Result, io_at, remove, write_atomically};

/// A ref's object, or `None` for one that names another ref or cannot be read.
type Values = BTreeMap<String, Option<gix::ObjectId>>;

pub(super) struct Refs {
    packed: Values,
    loose: Values,
}

impl Refs {
    pub(super) fn read(dir: &Path) -> Result<Self> {
        let path = dir.join("packed-refs");
        let mut packed = Values::new();
        if let Some(text) = read_file(dir, &path)? {
            for line in text.lines() {
                // A `^` line is what the tag above it leads to.
                if line.starts_with('#') || line.starts_with('^') {
                    continue;
                }
                if let Some((id, name)) = line.split_once(' ') {
                    let id = gix::ObjectId::from_hex(id.as_bytes()).ok();
                    packed.insert(name.to_owned(), id);
                }
            }
        }
        let mut loose = Values::new();
        let mut pending = vec!["refs".to_owned()];
        while let Some(prefix) = pending.pop() {
            let path = dir.join(&prefix);
            let entries = match std::fs::read_dir(&path) {
                Ok(entries) => entries,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(io_at(&path)(error)),
            };
            for entry in entries {
                let entry = entry.map_err(io_at(&path))?;
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                let name = format!("{prefix}/{name}");
                let kind = entry.file_type().map_err(io_at(&path))?;
                if kind.is_dir() {
                    pending.push(name);
                } else if Path::new(&name).extension() != Some("lock".as_ref()) {
                    let text = read_file(dir, &entry.path())?.unwrap_or_default();
                    let id = gix::ObjectId::from_hex(text.trim_end().as_bytes()).ok();
                    loose.insert(name, id);
                }
            }
        }
        Ok(Self { packed, loose })
    }

    /// The value of `name` as git reads it: a loose ref over a packed one.
    fn value(&self, name: &str) -> Option<&Option<gix::ObjectId>> {
        self.loose.get(name).or_else(|| self.packed.get(name))
    }

    pub(super) fn holds(&self, name: &str) -> bool {
        self.value(name).is_some()
    }

    pub(super) fn is(&self, name: &str, id: gix::ObjectId) -> bool {
        self.value(name) == Some(&Some(id))
    }

    pub(super) fn names(&self) -> impl Iterator<Item = &str> {
        self.packed
            .keys()
            .chain(self.loose.keys())
            .map(String::as_str)
    }

    /// What every ref points to.
    pub(super) fn values(&self) -> impl Iterator<Item = gix::ObjectId> {
        self.names()
            .filter_map(|name| self.value(name).copied().flatten())
    }

    /// Makes each ref of `updates` point where it says, all by one rename, and leaves the
    /// others as they are.
    pub(super) fn write(
        &self,
        dir: &Path,
        updates: &BTreeMap<String, gix::ObjectId>,
    ) -> Result<()> {
        let mut packed = self.packed.clone();
        // A loose ref would hide the packed one, so each is first folded into `packed-refs`
        // as it is, which changes nothing a reader sees.
        let loose: Vec<&String> = updates
            .keys()
            .filter(|name| self.loose.contains_key(*name))
            .collect();
        if !loose.is_empty() {
            for name in &loose {
                packed.insert((*name).clone(), self.loose[*name]);
            }
            write_packed(dir, &packed)?;
            for name in loose {
                remove(&dir.join(name))?;
            }
        }
        packed.extend(updates.iter().map(|(name, id)| (name.clone(), Some(*id))));
        write_packed(dir, &packed)
    }
}

fn write_packed(dir: &Path, refs: &Values) -> Result<()> {
    let mut text = "# pack-refs with: sorted \n".to_owned();
    for (name, id) in refs {
        if let Some(id) = id {
            let _ = writeln!(text, "{id} {name}");
        }
    }
    write_atomically(&dir.join("packed-refs"), text.as_bytes())
}

/// The text of the file `path`, if it is there. A link or anything else there is refused.
fn read_file(dir: &Path, path: &Path) -> Result<Option<String>> {
    match std::fs::symlink_metadata(path) {
        Ok(found) if found.is_file() => {}
        Ok(_) => {
            return Err(ExportDirError::Occupied {
                dir: dir.to_owned(),
                why: format!("{} is not a file", path.display()),
            });
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_at(path)(error)),
    }
    std::fs::read_to_string(path).map(Some).map_err(io_at(path))
}
