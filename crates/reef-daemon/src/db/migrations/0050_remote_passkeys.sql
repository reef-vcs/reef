-- R3.40 (pull request 2): passkeys a paired device adds (ADR 0095). origin is the exact origin a
-- passkey was registered at, NULL for the local web UI, whose runs serve at names under
-- reef.localhost (its RP ID). created_remote_token and removed_remote_token name the paired
-- device's token (remote_tokens.id) that added or removed it, NULL when it was the daemon's machine.
-- A device's passkey is stored only once a person on the daemon's machine approves it; requests
-- are never stored. Released migrations are never edited.
ALTER TABLE passkeys ADD COLUMN origin TEXT;
ALTER TABLE passkeys ADD COLUMN created_remote_token TEXT;
ALTER TABLE passkeys ADD COLUMN removed_remote_token TEXT;
