section: Added

- On a machine without a git program, `reef fetch`, `reef rebase` and a landing batch's fetch now work: Reef fetches over HTTPS and SSH with its own code, and `reef here` says so. A git setting it cannot follow stops the fetch and is named (`GIT_SETTING_UNSUPPORTED`). Publishing and landing pushes still need git (R4.14).
