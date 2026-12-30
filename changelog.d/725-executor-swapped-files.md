section: Fixed

- The executor's disk check of a git tree no longer hangs on a file swapped for a FIFO while it runs, or reads through one swapped for a symlink (#725).
- A listing whose pages make no progress is now an error, for an executor's job and `reef file list`, instead of being followed for ever.
