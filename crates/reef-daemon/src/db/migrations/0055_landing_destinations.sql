-- #479: every write and snapshot reads the repository's landing
-- destinations; without this index that read scans every landing row.
CREATE INDEX landings_destinations ON landings(repo_id, destination)
    WHERE outcome IN ('landed', 'queued');
