section: Changed

- `reef repo register` on a registered repository now succeeds (exit 0, where it exited 4 with `already_exists`) and takes in what git has that jj has not: branches, tags, and a `HEAD` git moved. It says which it did, and the JSON gains `already_registered`, `imported_branches`, `imported_tags` and `imported_head`. A script that relied on exit 4 to mean "registered already" reads `already_registered` instead. The API call did not refuse before; it now imports too (#798).
