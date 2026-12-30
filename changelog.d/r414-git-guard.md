section: Changed

- A fetch or push that reaches `[publish]` or `[fetch] timeout` is now ended, with every helper and ssh it started, and its branch is free at once; before, git ran on until it exited by itself (R4.14).
- A credential helper or ssh command that asks a question on the terminal (`/dev/tty`) now fails at once, also under a daemon run in the foreground. Use a helper that stores the credential, or an SSH agent (R4.14).
- Publish and landing pushes read the branch from the remote before they push, so a push URL that can be written and not read is refused (R4.14).
- New: `[git] memory_limit` (default 4 GiB) ends a fetch or push whose git holds more memory than that (R4.14).
