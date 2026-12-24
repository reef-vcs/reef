section: Fixed

- When a workspace's file watch cannot be attached at first, for example while macOS's file-event service is stalled, Reef now keeps retrying it in the background, and the "its file watch could not be attached" inbox item clears on its own, with no daemon restart or workspace move (#675).
