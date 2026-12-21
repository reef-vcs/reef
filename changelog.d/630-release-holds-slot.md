section: Fixed

- A remote token's request limit (`max_requests_per_token`) now also counts `ReleaseWorkspace` through its reclaim and final snapshot when a client resets the request (#630). Before, resetting freed the token's slot while the release ran on. Local calls are unchanged. No API revision.
