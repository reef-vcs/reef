section: Fixed

- A remote token's request limit (`max_requests_per_token`) now counts a `DescribeChange`, `AbandonChange`, `EditFiles`, `RebaseChange`, `UndoOperation`, `TransitionChange` or `RevertChange` whose client reset the request until its rewrite ends (#614). Before, resetting freed the token's slot while the spawned rewrite kept running, so a token could run more rewrites at once than its limit allows. Local calls are unchanged. No API revision.
