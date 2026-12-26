//! Rebuilding the SQLite index from the packs (ADR 0128 decision 8).

#[cfg(test)]
mod tests {
    use reef_objects::git::{self, GitEntry, GitHash};
    use reef_objects::object::{Commit, Entry, EntryValue, Object, Person, Tree};
    use reef_objects::{ObjectId, decode};

    use crate::{MapKind, ObjectCache};

    fn person() -> Person<'static> {
        Person {
            name: "Ada Lovelace",
            email: "ada@example.com",
            millis: 1_700_000_000_000,
            tz_minutes: 0,
        }
    }

    #[test]
    fn the_index_rebuilds_from_packs() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ObjectCache::init(dir.path()).unwrap();

        let content = b"hello rebuild";
        let mut blob_encoding = vec![1];
        blob_encoding.extend_from_slice(content);
        let blob_id = ObjectId::of(&blob_encoding);

        let ghost_id = ObjectId::of(&[1, b'g', b'h', b'o', b's', b't']);
        let mut tree_encoding = Vec::new();
        Object::Tree(Tree {
            entries: vec![
                Entry {
                    name: "a.txt",
                    value: EntryValue::File {
                        id: blob_id,
                        executable: false,
                        size: content.len() as u64,
                    },
                    git_mode: None,
                },
                Entry {
                    name: "ghost",
                    value: EntryValue::File {
                        id: ghost_id,
                        executable: false,
                        size: 42,
                    },
                    git_mode: None,
                },
            ],
        })
        .encode(&mut tree_encoding);
        let tree_id = ObjectId::of(&tree_encoding);

        let blob_git = git::blob_id(GitHash::Sha1, &content[..]).unwrap();
        let tree_git = git::tree_id(
            GitHash::Sha1,
            &[GitEntry {
                name: b"a.txt",
                mode: 0o100_644,
                id: &blob_git,
            }],
        )
        .unwrap();
        let origin = format!(
            "tree {}\nauthor Ada <ada@example.com> 1700000000 +0000\n\
             committer Ada <ada@example.com> 1700000000 +0000\n\nmessage\n",
            git::hex(&tree_git)
        );
        let commit_git = git::commit_id(GitHash::Sha1, origin.as_bytes()).unwrap();
        let mut commit_encoding = Vec::new();
        Object::Commit(Commit {
            parents: vec![ObjectId::ROOT_COMMIT],
            predecessors: Vec::new(),
            trees: vec![tree_id],
            labels: Vec::new(),
            change_id: [0x44; 16],
            description: "message\n",
            author: person(),
            committer: person(),
            git_origin: origin.as_bytes(),
            signature: &[],
        })
        .encode(&mut commit_encoding);
        let commit_id = ObjectId::of(&commit_encoding);
        assert!(decode(&commit_encoding).is_ok());

        cache.insert(&blob_encoding, false).unwrap();
        cache.insert(&tree_encoding, true).unwrap();
        cache.insert(&commit_encoding, false).unwrap();
        cache.mark_on_store(&[commit_id]).unwrap();
        cache.flush().unwrap();
        drop(cache);

        for name in ["index.sqlite3", "index.sqlite3-wal", "index.sqlite3-shm"] {
            let _ = std::fs::remove_file(dir.path().join(name));
        }
        let stats = ObjectCache::rebuild_index(dir.path()).unwrap();
        assert_eq!(stats.objects, 3);
        assert_eq!(stats.packs, 1);

        let cache = ObjectCache::open(dir.path()).unwrap();
        for (id, encoding) in [
            (&blob_id, &blob_encoding),
            (&tree_id, &tree_encoding),
            (&commit_id, &commit_encoding),
        ] {
            assert_eq!(cache.get(id).unwrap().as_deref(), Some(encoding.as_slice()));
            let stat = cache.stat(id).unwrap().unwrap();
            assert!(!stat.on_store, "a rebuilt index has on_store 0");
            assert!(stat.added_at_ms > 0);
        }
        assert_eq!(
            cache.file_size(&blob_id).unwrap(),
            Some(content.len() as u64)
        );
        assert_eq!(cache.file_size(&ghost_id).unwrap(), Some(42));

        let map = cache.git_map();
        assert_eq!(map.claims(MapKind::Commit, &commit_git).unwrap(), vec![commit_id]);
        assert_eq!(map.claims(MapKind::Tree, &tree_git).unwrap(), vec![tree_id]);
        assert_eq!(map.to_reef(MapKind::Commit, &commit_git).unwrap(), None);
        let conn = rusqlite::Connection::open(dir.path().join("index.sqlite3")).unwrap();
        let mut stmt = conn
            .prepare("SELECT name, state, length FROM packs")
            .unwrap();
        let packs: Vec<(String, i64, i64)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(packs.len(), 1);
        assert_eq!(packs[0].1, 1, "pack {} is sealed", packs[0].0);
        assert!(packs[0].2 >= 32);
    }
}
