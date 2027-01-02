section: Fixed

- Several commands that start at once in a repository Reef has not seen all work. One no longer fails because the repository is "not open", and they no longer take in git's branches and tags, which hid commits, or failed where git has a ref it cannot read or `jj` holds its lock (#812).
