section: Fixed

- `reef diff --symbols` and `GetDiff` no longer drop a call site from their response while a SCIP upload lands (#605). A response could disagree with itself when the upload committed between reading the references and checking whether the caller file had a SCIP upload, losing a tags call site while holding no SCIP entry for that file. Call sites and their SCIP coverage are now read in one snapshot, so each response is consistent. No API revision.
