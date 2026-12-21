section: Fixed

- `GetDiff` call sites and the SCIP coverage check of each call site are now read in one transaction (#605). A SCIP upload committing during the lookup could drop a tags call site from the response while the rows held no SCIP entry for its file.
