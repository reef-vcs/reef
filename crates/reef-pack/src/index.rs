//! The SQLite object index (ADR 0128 decision 8).

#[cfg(test)]
mod tests {
    use reef_objects::object::{Entry, EntryValue, Object, Tree};
    use reef_objects::{ObjectId, decode};

    use crate::ObjectCache;

    fn blob(content: &[u8]) -> (ObjectId, Vec<u8>) {
        let mut encoding = vec![1];
        encoding.extend_from_slice(content);
        (ObjectId::of(&encoding), encoding)
    }

    fn tree(name: &str, id: ObjectId, size: u64) -> Vec<u8> {
        let mut encoding = Vec::new();
        Object::Tree(Tree {
            entries: vec![Entry {
                name,
                value: EntryValue::File {
                    id,
                    executable: false,
                    size,
                },
                git_mode: None,
            }],
        })
        .encode(&mut encoding);
        encoding
    }

    fn source(dir: &std::path::Path, id: ObjectId) -> Option<(i64, i64)> {
        let conn = rusqlite::Connection::open(dir.join("index.sqlite3")).unwrap();
        conn.query_row(
            "SELECT size, source FROM file_sizes WHERE id = ?1",
            [id.as_bytes().as_slice()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .ok()
    }

    #[test]
    fn sizes_come_only_from_trusted_trees() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ObjectCache::init(dir.path()).unwrap();
        let (blob_id, blob_encoding) = blob(b"hello");

        let untrusted = tree("a", blob_id, 123);
        cache.insert(&untrusted, false).unwrap();
        cache.flush().unwrap();
        assert_eq!(cache.file_size(&blob_id).unwrap(), None);

        let complete = tree("b", blob_id, 999);
        cache.insert(&complete, true).unwrap();
        cache.flush().unwrap();
        assert_eq!(cache.file_size(&blob_id).unwrap(), Some(999));
        assert_eq!(source(dir.path(), blob_id), Some((999, 2)));

        // Content replaces a tree-derived size with source 1, and a later tree does not undo it.
        cache.insert(&blob_encoding, false).unwrap();
        cache.flush().unwrap();
        assert_eq!(cache.file_size(&blob_id).unwrap(), Some(5));
        assert_eq!(source(dir.path(), blob_id), Some((5, 1)));
        let complete_again = tree("c", blob_id, 777);
        cache.insert(&complete_again, true).unwrap();
        cache.flush().unwrap();
        assert_eq!(cache.file_size(&blob_id).unwrap(), Some(5));
        assert_eq!(source(dir.path(), blob_id), Some((5, 1)));

        // A tree this machine wrote records its sizes even when it is not on the store.
        let (local_id, local_encoding) = blob(b"written here");
        let own_tree = tree("own", local_id, local_encoding.len() as u64 - 1);
        assert!(decode(&own_tree).is_ok());
        cache.insert_local(&own_tree, false).unwrap();
        cache.flush().unwrap();
        assert_eq!(cache.file_size(&local_id).unwrap(), Some(12));
        assert_eq!(source(dir.path(), local_id), Some((12, 2)));
        assert!(!cache.stat(&ObjectId::of(&own_tree)).unwrap().unwrap().on_store);
    }
}
