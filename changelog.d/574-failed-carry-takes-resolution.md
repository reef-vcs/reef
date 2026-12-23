section: Fixed

- After a carried snapshot that read a conflict back fails to check out, a later write that resolves that conflict, while its markers are unchanged on disk, is taken instead of being recorded as a nested conflict (#574).
