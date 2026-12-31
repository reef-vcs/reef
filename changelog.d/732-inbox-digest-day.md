section: Fixed

- An open `WatchInbox` stream now sends the new digest when a landed change passes out of the last 24 hours, for a repository you have not marked. It used to keep counting the change until something else moved, while `GetInbox` did not (#732).
