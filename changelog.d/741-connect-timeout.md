section: Changed

- Connecting to a remote daemon now gives up on an address after 30 s and tries the name's next one, and gives up on the TLS handshake after 30 s, instead of waiting on the operating system or indefinitely (#741).
