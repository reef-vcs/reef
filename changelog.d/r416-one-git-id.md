section: Changed

- A landing on a Reef-backend repository is refused, as `not_exportable`, when git could not hold the commit: a `<`, `>`, newline or NUL in a name or email, a time before 1970 or a zone over 99:59, a NUL in the message, a path git reads as `.git`, a symlinked `.gitmodules`, a submodule that names no commit, or a recorded git origin that says something else. The message names the commit, the path or field, and what to do, so that landed history can always leave for git (R4.16, API revision 85).
