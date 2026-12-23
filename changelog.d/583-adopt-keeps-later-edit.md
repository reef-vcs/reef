section: Fixed

- A snapshot that adopts a later write after an unsaved conflicted check-out no longer overwrites an edit made to that write's files during the snapshot. It now refuses, keeps the edit, and the next snapshot takes it (#583).
