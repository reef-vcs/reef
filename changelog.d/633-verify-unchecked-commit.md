section: Fixed

- A snapshot that fails after recording its commit no longer leaves a changed store lockfile unchecked (#633). The next snapshot checks the lockfiles at the new commit and marks the workspace `store-hash-mismatch`, and a restart's first snapshot checks them too. No API revision.
