section: Fixed

- `reef rebase` refused on a landing destination other than trunk now says which destination holds the commit. The suggested `reef ws create --new-on <head>` carries `--repo`, so it runs from outside the checkout (#564, #561).
- A branch of the same name on a remote other than `origin`, such as a fork's, no longer stops agents from describing, abandoning, rebasing or proposing the work it points at (#564).
