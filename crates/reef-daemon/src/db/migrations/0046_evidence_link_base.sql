-- #477: the tree of the linked commit's parents, merged, as the add read it. A person's pass
-- is about that commit's own diff, from this tree to the evidence's tree. NULL for a link
-- written before this migration, a landing's pin, or a commit whose parents merge with a
-- conflict. Released migrations are never edited.
ALTER TABLE evidence_links ADD COLUMN base_tree_id TEXT;
