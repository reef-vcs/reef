section: Fixed

- Two clients uploading the same artifact at once no longer get `PermissionDenied` for one of them, and a daemon stopped while storing an artifact no longer refuses its upload for a day (#768).
