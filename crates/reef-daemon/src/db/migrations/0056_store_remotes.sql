-- R4.01 PR 1 and R4.03 (ADR 0128 decision 12): the daemon's record of a
-- store remote, the digest key of evidence, landing request ids and the
-- witnesses of attestations. All of the Phase 4 foundation's daemon tables
-- and columns land in this one migration, because a merged migration is
-- never edited: the store_remotes and attestation_witnesses tables stay
-- empty until R4.03 and R4.01 PR 2 fill them.
CREATE TABLE store_remotes (
  repo_id              TEXT NOT NULL REFERENCES repositories(id),
  name                 TEXT NOT NULL,           -- "origin"
  store_repository_id  TEXT NOT NULL,           -- must equal remote.toml's
  epoch                INTEGER NOT NULL,        -- the store's epoch last accepted (0127 decision 13)
  seen_sequence        INTEGER NOT NULL,        -- the highest head_sequence accepted in that epoch
  applied_sequence     INTEGER NOT NULL,        -- last store operation imported into the jj view
  attestation_sequence INTEGER NOT NULL,        -- last attestation listed
  stopped              TEXT,                    -- STORE_ROLLED_BACK or STORE_RESTORED; follower stopped until store-reset
  PRIMARY KEY (repo_id, name)
);
ALTER TABLE evidence ADD COLUMN digest TEXT NOT NULL DEFAULT 'gitTree';
CREATE TABLE landing_requests (       -- 0127 decision 14: one row per (caller, request id), kept 24 hours
  request_caller TEXT NOT NULL,       -- '' on the socket, the token id via the remote listener, 'web:<session id>' via the web listener
  request_id     TEXT NOT NULL,
  repo_id        TEXT NOT NULL REFERENCES repositories(id),
  workspace      TEXT NOT NULL,       -- as given; '' for none
  revision       TEXT NOT NULL,       -- as given
  commit_id      TEXT NOT NULL,       -- what revision resolved to
  landing_id     TEXT NOT NULL,       -- the landing the call returned
  created_at     INTEGER NOT NULL,    -- unix milliseconds; a row older than 24 hours is replaced
  PRIMARY KEY (request_caller, request_id)
);
CREATE TABLE attestation_witnesses (    -- 0127 decision 11: judged at each evaluation, never folded into added_at
  repo_id        TEXT NOT NULL REFERENCES repositories(id),
  attestation_id TEXT NOT NULL,         -- SHA-256 hex of the envelope
  key_id         TEXT NOT NULL,         -- SHA-256 hex of public_key, computed here
  witnessed_on   INTEGER NOT NULL,      -- unix milliseconds, as the witness claims
  envelope       BLOB NOT NULL,
  public_key     BLOB NOT NULL,
  PRIMARY KEY (repo_id, attestation_id, key_id)
);
