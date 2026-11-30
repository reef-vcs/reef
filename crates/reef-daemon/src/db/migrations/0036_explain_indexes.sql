-- R3.37: explain finds the instruction comment whose text a provenance record's instruction hash
-- names, and QueryChanges' `models` the changes whose records declared a model. Indexes only.
-- Released migrations are never edited.
CREATE INDEX comments_by_text_sha256 ON comments(repo_id, text_sha256)
             WHERE kind = 'instruction' AND status = 'committed';
CREATE INDEX provenance_by_model ON provenance(repo_id, model, recorded_at)
             WHERE model IS NOT NULL;
