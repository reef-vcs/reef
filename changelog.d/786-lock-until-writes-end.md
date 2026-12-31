section: Fixed

- A stopping daemon keeps its instance lock until the removals and copies it began have ended, so it can no longer delete or change what the next daemon stored, such as an artifact uploaded again while a garbage collection was still removing it. When that work outlasts the usual 15 s, `reef daemon stop` and the next command wait up to 5 minutes for it and say so (#786).
