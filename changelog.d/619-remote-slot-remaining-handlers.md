section: Fixed

- A remote token's request limit (`max_requests_per_token`) now counts a reset request's snapshot, move and comment work (`SnapshotWorkspace`, `MoveWorkspace`, `CreateComment`, `UpdateInstruction`, `ClaimInstruction` and `WithdrawHelpRequest`) until that work ends (#619). Before, resetting freed the token's slot while the work ran on. Local calls are unchanged. No API revision.
