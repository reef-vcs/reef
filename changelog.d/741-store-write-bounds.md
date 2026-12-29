section: Changed

- In `reef.store.v1`, `PutAttestations` refuses a change id that is not 32 lowercase hex digits, and a `ListStoreOperations` page is also cut at 3,145,728 bytes of operations so that it fits a message (#741).
