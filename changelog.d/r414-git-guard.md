section: Changed

- A fetch or push that reaches `[publish]` or `[fetch] timeout` is now ended, with every helper and ssh it started, and its branch is free at once; before, git ran on until it exited by itself (R4.14).
- A credential helper or ssh command that asks a question on the terminal (`/dev/tty`) now fails at once, also under a daemon run in the foreground. Use a helper that stores the credential, or an SSH agent (R4.14).
- New: `[git] memory_limit` ends a fetch or push whose git and helpers hold more memory than that. The default is three quarters of the machine's memory, or of a lower cgroup limit on Linux. A git that writes more than 64 MiB to the daemon is ended too (R4.14).
