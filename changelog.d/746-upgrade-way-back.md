section: Upgrading

- The next daemon migrates the database, and reef 0.5.1 then refuses it. A way back is a copy of the state directory made before that: note `state_dir` in `reef daemon status`, run `reef daemon stop`, and copy the directory before you run anything else with the new binaries.
