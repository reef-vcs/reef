# reef-sync

The client of a `reef.store.v1` store (ADR 0127): a checked method for every
call a daemon makes to a store except the object fetches.

A store is not trusted to behave. The client:

- sends a token only to the URL and pin the token was given for, over TLS;
- never exceeds the protocol's limits, whatever a store advertises;
- checks an answer's shape before believing it, and bounds what a listing
  may hold;
- retries what a retry can help, and gives up after two minutes without
  progress;
- compares an answer's epoch and `head_sequence` with the position saved when
  its request was sent, so answers arriving out of order are not a rollback;
- after an `UpdateRefs` with no usable answer, reads the store's operation log
  to learn whether it was applied, sends it again only when a log that reaches
  the repository's head does not show it, and otherwise says that the outcome
  is unknown.

It also pushes: the objects a commit reaches go from a `reef-pack` cache
children first, the ref moves last, and a push that was cut off resumes. It
stages under `reef/push/` when a store's quota is full. It marks nothing
`on_store`: that is the caller's job.

It links no jj-lib and no `reef-lib`.
