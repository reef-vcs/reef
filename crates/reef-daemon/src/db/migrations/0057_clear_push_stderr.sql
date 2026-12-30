-- Through 0.5.1 the daemon turned git's curl trace on, so the stderr a failed landing push
-- stored could hold a credential, and ListPushes serves it. Clears every stored text, once:
-- state, reason, message and the retry schedule stay. Freed pages keep copies until a VACUUM,
-- which cannot run inside a migration's transaction. Released migrations are never edited.
UPDATE destination_pushes SET git_stderr = NULL WHERE git_stderr IS NOT NULL;
