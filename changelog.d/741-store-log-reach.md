section: Added

- `ListStoreOperationsResponse` in `reef.store.v1` carries `head_sequence` and `epoch`, so that a reader can tell a complete log from one that lags (store API revision 2) (#741).
