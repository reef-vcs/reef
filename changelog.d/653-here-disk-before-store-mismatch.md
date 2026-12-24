section: Fixed

- When a workspace's only block is a lockfile that no longer matches a mounted store, `reef here` now asks to free disk space first when the disk is nearly full, and keeps the low-space warning, instead of sending the agent to a build the disk refuses (#653).
