section: Fixed

- Two clients uploading the same artifact at once no longer get `PermissionDenied` for one of them, nor an internal error when one of them cancels part-way, and a daemon stopped while storing an artifact no longer refuses its upload for a day (#768).
