-- Images, storage sessions, snapshots, durable jobs and audit (v0.2.0, v0.3.0).
--
-- The catalog records intent and stable backend identities (LVM UUIDs). Live
-- state (who is logged in, pool usage) is always read from the helper, never
-- cached here.

CREATE TABLE images (
    id                   TEXT PRIMARY KEY NOT NULL CHECK (length(id) = 36),
    name                 TEXT NOT NULL UNIQUE
                         CHECK (
                             length(name) BETWEEN 1 AND 64
                             AND substr(name, 1, 1) GLOB '[a-z0-9]'
                             AND name NOT GLOB '*[^a-z0-9._-]*'
                         ),
    -- The default version for new sessions. Changing it never moves a
    -- session that is already pinned to another version.
    published_version_id TEXT REFERENCES image_versions (id),
    created_at           TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
) STRICT;

CREATE TABLE image_versions (
    id                TEXT PRIMARY KEY NOT NULL CHECK (length(id) = 36),
    image_id          TEXT NOT NULL REFERENCES images (id),
    number            INTEGER NOT NULL CHECK (number >= 1),
    state             TEXT NOT NULL DEFAULT 'draft'
                      CHECK (state IN ('draft', 'validated', 'published', 'retired')),
    source_format     TEXT NOT NULL
                      CHECK (source_format IN ('raw', 'vhd', 'vhdx', 'wim', 'maintenance')),
    architecture      TEXT NOT NULL CHECK (architecture IN ('x86_64')),
    os_build          TEXT,
    driver_profile    TEXT,
    virtual_size      INTEGER CHECK (virtual_size IS NULL OR virtual_size > 0),
    partition_layout  TEXT CHECK (partition_layout IS NULL OR partition_layout IN ('none', 'mbr', 'gpt')),
    -- 'bcd-required': a WIM deployment whose boot store Windows must create.
    boot_files        TEXT,
    blake3            TEXT CHECK (blake3 IS NULL OR (length(blake3) = 64 AND blake3 NOT GLOB '*[^0-9a-f]*')),
    parent_version_id TEXT REFERENCES image_versions (id),
    volume_name       TEXT NOT NULL UNIQUE,
    volume_uuid       TEXT,
    note              TEXT,
    created_at        TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    validated_at      TEXT,
    published_at      TEXT,
    retired_at        TEXT,
    retired_reason    TEXT,

    UNIQUE (image_id, number),
    CHECK (state IN ('draft', 'retired')
           OR (blake3 IS NOT NULL AND virtual_size IS NOT NULL AND volume_uuid IS NOT NULL)),
    CHECK ((state = 'retired') = (retired_at IS NOT NULL))
) STRICT;

CREATE TRIGGER image_pointer_names_published_version
BEFORE UPDATE OF published_version_id ON images
WHEN NEW.published_version_id IS NOT NULL AND NOT EXISTS (
    SELECT 1 FROM image_versions v
    WHERE v.id = NEW.published_version_id AND v.image_id = NEW.id AND v.state = 'published'
)
BEGIN
    SELECT RAISE(ABORT, 'published_version_id must name a published version of this image');
END;

CREATE TRIGGER published_pointer_target_stays
BEFORE UPDATE OF state ON image_versions
WHEN NEW.state <> 'published'
     AND EXISTS (SELECT 1 FROM images i WHERE i.published_version_id = NEW.id)
BEGIN
    SELECT RAISE(ABORT, 'the published version of an image cannot leave the published state');
END;

-- Rebuild clients: add the system-disk profile and its assignment.
CREATE TABLE clients_v2 (
    id            TEXT PRIMARY KEY NOT NULL
                  CHECK (length(id) = 36),
    mac           TEXT NOT NULL UNIQUE
                  CHECK (
                      length(mac) = 17
                      AND mac GLOB '[0-9a-f][0-9a-f]:[0-9a-f][0-9a-f]:[0-9a-f][0-9a-f]:[0-9a-f][0-9a-f]:[0-9a-f][0-9a-f]:[0-9a-f][0-9a-f]'
                  ),
    state         TEXT NOT NULL DEFAULT 'discovered'
                  CHECK (state IN ('discovered', 'enrolled')),
    profile       TEXT
                  CHECK (profile IS NULL OR profile IN ('linux-diagnostic', 'system-disk')),
    image_id      TEXT REFERENCES images (id),
    -- Optional explicit pin; otherwise new sessions use the published version.
    version_id    TEXT REFERENCES image_versions (id),
    writeback     TEXT
                  CHECK (writeback IS NULL OR writeback IN ('disposable', 'persistent', 'maintenance')),
    first_seen_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    last_seen_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    enrolled_at   TEXT,

    CHECK (profile IS NULL OR state = 'enrolled'),
    CHECK ((state = 'enrolled') = (enrolled_at IS NOT NULL)),
    CHECK ((coalesce(profile, '') = 'system-disk') = (image_id IS NOT NULL AND writeback IS NOT NULL)),
    CHECK (version_id IS NULL OR image_id IS NOT NULL)
) STRICT;

INSERT INTO clients_v2 (id, mac, state, profile, first_seen_at, last_seen_at, enrolled_at)
SELECT id, mac, state, profile, first_seen_at, last_seen_at, enrolled_at FROM clients;
DROP TABLE clients;
ALTER TABLE clients_v2 RENAME TO clients;

-- A client's storage session: a private writable thin volume (a snapshot of
-- the pinned image version, or for maintenance an exclusive clone) and the
-- LIO export it boots from.
CREATE TABLE storage_sessions (
    id            TEXT PRIMARY KEY NOT NULL CHECK (length(id) = 36),
    client_id     TEXT NOT NULL REFERENCES clients (id),
    version_id    TEXT NOT NULL REFERENCES image_versions (id),
    writeback     TEXT NOT NULL CHECK (writeback IN ('disposable', 'persistent', 'maintenance')),
    -- provisioning / resetting: a backend change is in flight.
    -- unknown: the backend state could not be confirmed; needs recovery.
    state         TEXT NOT NULL
                  CHECK (state IN ('provisioning', 'ready', 'resetting', 'unknown', 'removed')),
    volume_name   TEXT NOT NULL UNIQUE,
    volume_uuid   TEXT,
    target_name   TEXT NOT NULL UNIQUE,
    target_iqn    TEXT,
    initiator_iqn TEXT NOT NULL,
    chap_user     TEXT NOT NULL,
    chap_secret   TEXT NOT NULL,
    -- Restored from a snapshot, if so.
    restored_from TEXT REFERENCES snapshots (id),
    boot_count    INTEGER NOT NULL DEFAULT 0 CHECK (boot_count >= 0),
    detail        TEXT,
    created_at    TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    updated_at    TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    last_boot_at  TEXT,
    removed_at    TEXT,

    CHECK ((state = 'removed') = (removed_at IS NOT NULL)),
    CHECK (state <> 'ready' OR volume_uuid IS NOT NULL)
) STRICT;

CREATE UNIQUE INDEX storage_sessions_one_live_per_client
    ON storage_sessions (client_id) WHERE state <> 'removed';
CREATE UNIQUE INDEX storage_sessions_one_maintenance_per_version
    ON storage_sessions (version_id) WHERE writeback = 'maintenance' AND state <> 'removed';

-- Crash-consistent snapshots of a client's private volume.
CREATE TABLE snapshots (
    id          TEXT PRIMARY KEY NOT NULL CHECK (length(id) = 36),
    client_id   TEXT NOT NULL REFERENCES clients (id),
    session_id  TEXT NOT NULL REFERENCES storage_sessions (id),
    version_id  TEXT NOT NULL REFERENCES image_versions (id),
    state       TEXT NOT NULL CHECK (state IN ('creating', 'ready', 'deleting', 'deleted', 'unknown')),
    consistency TEXT NOT NULL DEFAULT 'crash-consistent' CHECK (consistency IN ('crash-consistent')),
    volume_name TEXT NOT NULL UNIQUE,
    volume_uuid TEXT,
    label       TEXT CHECK (label IS NULL OR length(label) <= 128),
    keep        INTEGER NOT NULL DEFAULT 0 CHECK (keep IN (0, 1)),
    created_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    deleted_at  TEXT,

    CHECK ((state = 'deleted') = (deleted_at IS NOT NULL)),
    CHECK (state <> 'ready' OR volume_uuid IS NOT NULL)
) STRICT;

CREATE INDEX snapshots_by_client ON snapshots (client_id, created_at);

CREATE TABLE jobs (
    id              TEXT PRIMARY KEY NOT NULL CHECK (length(id) = 36),
    kind            TEXT NOT NULL,
    state           TEXT NOT NULL DEFAULT 'queued'
                    CHECK (state IN ('queued', 'running', 'succeeded', 'failed', 'cancelled')),
    attempt         INTEGER NOT NULL DEFAULT 1 CHECK (attempt >= 1),
    progress_done   INTEGER NOT NULL DEFAULT 0,
    progress_total  INTEGER NOT NULL DEFAULT 0,
    error_code      TEXT,
    error_message   TEXT,
    actor           TEXT NOT NULL,
    correlation_id  TEXT NOT NULL,
    idempotency_key TEXT CHECK (idempotency_key IS NULL OR length(idempotency_key) BETWEEN 1 AND 128),
    -- SHA-256 of kind, resource and canonical payload.
    fingerprint     TEXT NOT NULL,
    resource        TEXT NOT NULL,
    payload         TEXT NOT NULL,
    result          TEXT,
    cancel_requested INTEGER NOT NULL DEFAULT 0 CHECK (cancel_requested IN (0, 1)),
    created_at      TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    started_at      TEXT,
    finished_at     TEXT,

    UNIQUE (actor, kind, idempotency_key),
    CHECK ((state IN ('succeeded', 'failed', 'cancelled')) = (finished_at IS NOT NULL)),
    CHECK (state <> 'failed' OR error_code IS NOT NULL)
) STRICT;

CREATE INDEX jobs_by_state ON jobs (state, created_at);

CREATE TABLE audit_log (
    seq            INTEGER PRIMARY KEY AUTOINCREMENT,
    at             TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    actor          TEXT NOT NULL,
    action         TEXT NOT NULL,
    resource       TEXT NOT NULL,
    outcome        TEXT NOT NULL CHECK (outcome IN ('requested', 'succeeded', 'failed', 'refused')),
    correlation_id TEXT NOT NULL,
    job_id         TEXT REFERENCES jobs (id),
    detail         TEXT
) STRICT;
