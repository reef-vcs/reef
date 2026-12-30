-- The store's schema (ADR 0129 decision 4 and its amendment), whole, so that
-- later parts of R4.02 add no migration. Once merged this file never changes:
-- the runner refuses a database that recorded another digest.

CREATE TABLE store_meta (                             -- one row, written by init (decision 8)
    id                       smallint PRIMARY KEY CHECK (id = 1),
    store_id                 bytea NOT NULL CHECK (length(store_id) = 16),   -- also in meta/owner
    owner_id                 bytea NOT NULL CHECK (length(owner_id) = 16),   -- this database's fence identity
    owner_generation         bigint NOT NULL,                                -- advanced by the heartbeat
    owner_pending_generation bigint,                                         -- set before the record's PUT
    owner_pending_write_id   bytea CHECK (length(owner_pending_write_id) = 16),
    owner_pending_owner_id   bytea CHECK (length(owner_pending_owner_id) = 16),  -- a takeover's, set before its PUT
    epoch                    bigint NOT NULL CHECK (epoch >= 1),   -- the store's floor; GetStoreInfo reports it
    retention_window_secs    bigint NOT NULL CHECK (retention_window_secs >= 86400),
    retention_pending_secs   bigint CHECK (retention_pending_secs >= 86400), -- a reduction waiting out the old window
    retention_pending_at     timestamptz,
    created_at               timestamptz NOT NULL,
    CONSTRAINT store_meta_pending_pair
        CHECK ((owner_pending_generation IS NULL) = (owner_pending_write_id IS NULL))
);

CREATE TABLE signing_keys (
    key_id       text PRIMARY KEY CHECK (key_id ~ '^[0-9a-f]{64}$'),  -- SHA-256 of public_key
    public_key   bytea NOT NULL,                                       -- DER SubjectPublicKeyInfo, ed25519
    sealed_pkcs8 bytea NOT NULL,                                       -- nonce || AES-256-GCM(PKCS#8 PEM), AAD key_id
    kek_id       text NOT NULL,                                        -- first 16 hex of blake3(KEK)
    created_at   timestamptz NOT NULL,
    retired_at   timestamptz
);
CREATE UNIQUE INDEX signing_keys_one_current ON signing_keys ((true)) WHERE retired_at IS NULL;

CREATE TABLE tls_identity (                 -- the generated certificate's key, when no files are configured
    id           smallint PRIMARY KEY CHECK (id = 1),
    sealed_pkcs8 bytea NOT NULL,
    kek_id       text NOT NULL,
    certificate  bytea NOT NULL,             -- DER, re-issued over the same key
    not_after    timestamptz NOT NULL
);

CREATE TABLE tokens (
    token_id      text PRIMARY KEY CHECK (token_id ~ '^[0-9a-f]{16}$'),
    secret_digest bytea NOT NULL CHECK (length(secret_digest) = 32),  -- blake3(secret), 0049 decision 5
    scope         text NOT NULL CHECK (scope IN ('read', 'write', 'admin')),
    label         text NOT NULL,
    created_at    timestamptz NOT NULL,
    expires_at    timestamptz,
    revoked_at    timestamptz
);

CREATE TABLE repositories (
    repo_id          bigint PRIMARY KEY,
    name             text COLLATE "C" NOT NULL UNIQUE,
    object_format    integer NOT NULL CHECK (object_format = 1),
    default_bookmark text COLLATE "C" NOT NULL,
    created_at       timestamptz NOT NULL,
    epoch            bigint NOT NULL CHECK (epoch >= 1),   -- the repository's epoch (decision 8)
    quota_unanchored_objects    bigint,                    -- per-repository overrides; NULL is the configured default
    quota_unanchored_bytes      bigint,
    quota_unanchored_edge_bytes bigint,
    blocked_at       timestamptz,       -- set when a ledger key holds another history (decision 8)
    blocked_kind     smallint,          -- 1 log, 2 attestations
    blocked_epoch    bigint,
    blocked_sequence bigint,
    CONSTRAINT repositories_blocked_whole
        CHECK (num_nulls(blocked_at, blocked_kind, blocked_epoch, blocked_sequence) IN (0, 4))
);
CREATE TABLE repo_usage (                             -- exact, in the write path; 16 stripes so writers do not queue on one row
    repo_id               bigint NOT NULL REFERENCES repositories,
    stripe                smallint NOT NULL CHECK (stripe BETWEEN 0 AND 15),
    unanchored_bytes      bigint NOT NULL DEFAULT 0,
    unanchored_objects    bigint NOT NULL DEFAULT 0,
    unanchored_edge_bytes bigint NOT NULL DEFAULT 0,
    partial_bytes         bigint NOT NULL DEFAULT 0,
    PRIMARY KEY (repo_id, stripe)
);
CREATE TABLE log_heads (                              -- the log lock's row
    repo_id       bigint PRIMARY KEY REFERENCES repositories,
    head_sequence bigint NOT NULL CHECK (head_sequence >= 1),
    chain         bytea NOT NULL CHECK (length(chain) = 32)   -- the hash chain at the head
);
CREATE TABLE attestation_heads (                      -- the attestation lock's row
    repo_id              bigint PRIMARY KEY REFERENCES repositories,
    attestation_sequence bigint NOT NULL CHECK (attestation_sequence >= 0),
    chain                bytea NOT NULL CHECK (length(chain) = 32)   -- 32 zero bytes before the first
);
CREATE TABLE ledger_heads (                           -- the highest position of each kind this database has seen keyed (decision 8)
    repo_id              bigint PRIMARY KEY REFERENCES repositories,
    log_sequence         bigint NOT NULL DEFAULT 0,
    log_chain            bytea,                              -- the chain at log_sequence when it was keyed
    attestation_sequence bigint NOT NULL DEFAULT 0,
    attestation_chain    bytea
);

CREATE TABLE operations (
    repo_id     bigint NOT NULL REFERENCES repositories,
    sequence    bigint NOT NULL CHECK (sequence >= 1),
    id          text NOT NULL CHECK (id ~ '^[0-9a-f]{64}$'),  -- hex of the hash chain at this operation
    kind        smallint NOT NULL,                    -- StoreOperationKind
    recorded_at timestamptz NOT NULL,
    body        bytea NOT NULL,                       -- prost encoding of v1::StoreOperation, as returned
    PRIMARY KEY (repo_id, sequence)
);

CREATE TABLE refs (
    repo_id           bigint NOT NULL REFERENCES repositories,
    kind              smallint NOT NULL CHECK (kind IN (1, 2)),   -- 1 bookmark, 2 change id: RefKey's order
    name              text COLLATE "C" NOT NULL,                  -- C: Rust's byte order, for keyset pages
    commit_id         bytea NOT NULL CHECK (length(commit_id) = 32),
    visibility        smallint NOT NULL CHECK (visibility IN (1, 2)),
    owner_token_id    text NOT NULL,                              -- the creating caller, kept on update
    owner_identity_id text NOT NULL DEFAULT '',                   -- empty until R4.09
    updated_sequence  bigint NOT NULL,
    PRIMARY KEY (repo_id, kind, name),
    CHECK (kind = 2 OR visibility = 1)
);
CREATE TABLE protected_bookmarks (                    -- read by UpdateRefs step 5; written by R4.11 (and the test hooks)
    repo_id  bigint NOT NULL REFERENCES repositories,
    bookmark text COLLATE "C" NOT NULL,
    PRIMARY KEY (repo_id, bookmark)
);

CREATE TABLE segments (                               -- one bucket object of verified encodings
    repo_id    bigint NOT NULL REFERENCES repositories,
    segment_id bytea NOT NULL CHECK (length(segment_id) = 16),
    state      smallint NOT NULL CHECK (state IN (0, 1, 2)),   -- 0 pending (before its PUT), 1 live, 2 dead
    bytes      bigint NOT NULL,
    live       integer NOT NULL CHECK (live >= 0),    -- object rows naming it
    live_bytes bigint NOT NULL CHECK (live_bytes >= 0),
    created_at timestamptz NOT NULL,
    dead_at    timestamptz,
    PRIMARY KEY (repo_id, segment_id),
    CHECK ((state = 2) = (dead_at IS NOT NULL)),
    CHECK ((state = 1) = (live > 0))
);
CREATE INDEX segments_pending ON segments (repo_id, created_at) WHERE state = 0;
CREATE INDEX segments_dead ON segments (repo_id, dead_at) WHERE state = 2;

CREATE TABLE objects (
    repo_id        bigint NOT NULL,
    object_id      bytea NOT NULL CHECK (length(object_id) = 32),
    kind           smallint NOT NULL CHECK (kind BETWEEN 1 AND 5),
    size           integer NOT NULL CHECK (size BETWEEN 1 AND 16777216),  -- encoding length
    content_size   bigint,        -- a blob's length, a chunk list's total_size
    level          smallint,      -- a chunk list's level
    change_id      bytea,         -- a commit's, 16 bytes
    parent_count   smallint,      -- a commit's stored parents: the first parent_count ids of edges
    generation     bigint,        -- a commit's, set when it becomes complete
    edges          bytea,         -- 32-byte ids in references() order, ROOT_COMMIT and EMPTY_TREE dropped; NULL for blobs and symlinks
    segment_id     bytea NOT NULL,
    segment_offset integer NOT NULL CHECK (segment_offset >= 0),
    complete       boolean NOT NULL,
    anchored       boolean NOT NULL DEFAULT false,
    retained_until timestamptz NOT NULL,
    created_at     timestamptz NOT NULL,
    PRIMARY KEY (repo_id, object_id),
    FOREIGN KEY (repo_id, segment_id) REFERENCES segments,
    CHECK (NOT anchored OR complete)
);
CREATE INDEX objects_unanchored ON objects (repo_id, object_id) WHERE NOT anchored;
-- For the segment's foreign key and the collector's `NOT EXISTS` (decision 10).
CREATE INDEX objects_by_segment ON objects (repo_id, segment_id);

CREATE TABLE partial_uploads (                        -- per caller: 0127 decision 7
    repo_id        bigint NOT NULL REFERENCES repositories,
    token_id       text NOT NULL,
    object_id      bytea NOT NULL CHECK (length(object_id) = 32),
    size           bigint NOT NULL CHECK (size > 1048576 AND size <= 16777216),
    received       bigint NOT NULL CHECK (received >= 0 AND received < size),
    retained_until timestamptz NOT NULL,
    PRIMARY KEY (repo_id, token_id, object_id)
);
CREATE TABLE partial_parts (
    repo_id     bigint NOT NULL,
    token_id    text NOT NULL,
    object_id   bytea NOT NULL,
    part_offset bigint NOT NULL CHECK (part_offset % 1048576 = 0),
    data        bytea NOT NULL,
    PRIMARY KEY (repo_id, token_id, object_id, part_offset),
    FOREIGN KEY (repo_id, token_id, object_id) REFERENCES partial_uploads ON DELETE CASCADE
);
ALTER TABLE partial_parts ALTER COLUMN data SET STORAGE EXTERNAL;

CREATE TABLE attestations (
    repo_id           bigint NOT NULL REFERENCES repositories,
    attestation_id    text NOT NULL CHECK (attestation_id ~ '^[0-9a-f]{64}$'),
    sequence          bigint NOT NULL,               -- new when a witness is gained
    added_at          timestamptz NOT NULL,
    envelope          bytea NOT NULL,                -- canonical bytes, never re-encoded
    public_key        bytea NOT NULL,
    certificate       bytea NOT NULL,
    issuer_public_key bytea NOT NULL,
    subject_key       text NOT NULL,
    subject_hex       text NOT NULL,
    predicate_type    text NOT NULL,
    -- When the store first held the certificate, which a later put may add. One that arrives after
    -- its authority's key was stolen can be backdated; only this tells it from an earlier one.
    certificate_added_at timestamptz,
    PRIMARY KEY (repo_id, attestation_id),
    UNIQUE (repo_id, sequence),
    CONSTRAINT attestations_certificate_added CHECK ((certificate_added_at IS NULL) = (length(certificate) = 0))
);
CREATE TABLE attestation_log (                        -- the attestation chain at every sequence ever used
    repo_id  bigint NOT NULL REFERENCES repositories,  -- kept when a row moves to a new sequence
    sequence bigint NOT NULL CHECK (sequence >= 1),
    chain    bytea NOT NULL CHECK (length(chain) = 32),
    PRIMARY KEY (repo_id, sequence)
);
CREATE INDEX attestations_subject ON attestations (repo_id, subject_key, subject_hex, sequence);
CREATE INDEX attestations_predicate ON attestations (repo_id, predicate_type, sequence);
CREATE TABLE attestation_witnesses (
    repo_id        bigint NOT NULL,
    attestation_id text NOT NULL,
    key_id         text NOT NULL CHECK (key_id ~ '^[0-9a-f]{64}$'),    -- computed from public_key, never claimed
    position       smallint NOT NULL CHECK (position BETWEEN 0 AND 15), -- arrival order: 16 at most, structurally
    envelope       bytea NOT NULL,
    public_key     bytea NOT NULL,
    PRIMARY KEY (repo_id, attestation_id, key_id),
    UNIQUE (repo_id, attestation_id, position),
    FOREIGN KEY (repo_id, attestation_id) REFERENCES attestations ON DELETE CASCADE
);
CREATE TABLE attestation_changes (
    repo_id        bigint NOT NULL,
    attestation_id text NOT NULL,
    change_id      text COLLATE "C" NOT NULL,
    PRIMARY KEY (repo_id, attestation_id, change_id),
    FOREIGN KEY (repo_id, attestation_id) REFERENCES attestations ON DELETE CASCADE
);
CREATE INDEX attestation_changes_by_change ON attestation_changes (repo_id, change_id);

CREATE TABLE gc_state (
    repo_id         bigint PRIMARY KEY REFERENCES repositories,
    next_run_at     timestamptz NOT NULL,
    next_orphans_at timestamptz NOT NULL,
    lease_owner     text,
    lease_until     timestamptz,
    last_run_at     timestamptz,
    last_deleted    bigint NOT NULL DEFAULT 0
);
CREATE TABLE staging_pushes (                         -- what each reef/push/* bookmark's steps anchored (decision 10)
    repo_id      bigint NOT NULL REFERENCES repositories,
    bookmark     text COLLATE "C" NOT NULL CHECK (bookmark LIKE 'reef/push/%'),
    objects      bigint NOT NULL DEFAULT 0,
    bytes        bigint NOT NULL DEFAULT 0,
    edge_bytes   bigint NOT NULL DEFAULT 0,
    tip          bytea NOT NULL CHECK (length(tip) = 32),   -- the commit the staging bookmark last named
    last_step_at timestamptz NOT NULL,
    expired_at   timestamptz,                               -- set at expiry; only expired rows count against the quota
    PRIMARY KEY (repo_id, bookmark)
);
CREATE TABLE gc_resurrected (                         -- each touch of a collectable object: the touched object's id (decision 10);
                                                      -- its sequence keeps CACHE 1, so ids are allocated in time order
    id        bigserial PRIMARY KEY,
    repo_id   bigint NOT NULL,
    object_id bytea NOT NULL
);
CREATE INDEX gc_resurrected_by_repo ON gc_resurrected (repo_id, id);
