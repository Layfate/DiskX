-- Operations (v0.8.0): health alerts and catalog/image backups.

-- One row per occurrence of a problem. The key is the Doctor check that
-- raised it; at most one alert per key is open at a time.
CREATE TABLE alerts (
    id               TEXT PRIMARY KEY NOT NULL CHECK (length(id) = 36),
    key              TEXT NOT NULL,
    severity         TEXT NOT NULL CHECK (severity IN ('warn', 'fail')),
    summary          TEXT NOT NULL,
    remedy           TEXT,
    opened_at        TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    last_seen_at     TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    resolved_at      TEXT,
    acknowledged_at  TEXT,
    acknowledged_by  TEXT,

    CHECK ((acknowledged_at IS NULL) = (acknowledged_by IS NULL))
) STRICT;

CREATE UNIQUE INDEX alerts_one_open_per_key ON alerts (key) WHERE resolved_at IS NULL;

-- A backup set: a consistent catalog copy, every bootable image version,
-- and a manifest with their digests, all in one directory.
CREATE TABLE backups (
    id              TEXT PRIMARY KEY NOT NULL CHECK (length(id) = 36),
    job_id          TEXT REFERENCES jobs (id),
    dir             TEXT NOT NULL,
    prefix          TEXT NOT NULL,
    created_at      TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    catalog_sha256  TEXT NOT NULL CHECK (length(catalog_sha256) = 64),
    versions        INTEGER NOT NULL CHECK (versions >= 0),
    bytes           INTEGER NOT NULL CHECK (bytes >= 0)
) STRICT;
