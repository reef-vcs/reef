section: Changed

- Connecting to a remote daemon now gives up after 30 s when the address or the TLS handshake does not answer, instead of waiting on the operating system or indefinitely (#741).
