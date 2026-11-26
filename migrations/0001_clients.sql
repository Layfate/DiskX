-- Client discovery, enrollment, and diagnostic assignment (v0.1.0).
--
-- A client is discovered the first time its firmware asks for a boot script.
-- An operator enrolls it explicitly; only enrolled clients may hold a profile.

CREATE TABLE clients (
    id            TEXT PRIMARY KEY NOT NULL
                  CHECK (length(id) = 36),
    -- Normalized: lowercase hex, colon-separated.
    mac           TEXT NOT NULL UNIQUE
                  CHECK (
                      length(mac) = 17
                      AND mac GLOB '[0-9a-f][0-9a-f]:[0-9a-f][0-9a-f]:[0-9a-f][0-9a-f]:[0-9a-f][0-9a-f]:[0-9a-f][0-9a-f]:[0-9a-f][0-9a-f]'
                  ),
    state         TEXT NOT NULL DEFAULT 'discovered'
                  CHECK (state IN ('discovered', 'enrolled')),
    profile       TEXT
                  CHECK (profile IS NULL OR profile IN ('linux-diagnostic')),
    first_seen_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    last_seen_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    enrolled_at   TEXT,

    CHECK (profile IS NULL OR state = 'enrolled'),
    CHECK ((state = 'enrolled') = (enrolled_at IS NOT NULL))
) STRICT;
