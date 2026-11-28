-- GameDisk and GameSync (v0.5.0): game images, per-client game disks,
-- scheduled jobs, and the publication history that rollback reads.

-- A game image's versions are shared game bases. They never boot on their
-- own: they are exported next to a system disk as extra LUNs.
ALTER TABLE images ADD COLUMN kind TEXT NOT NULL DEFAULT 'system'
    CHECK (kind IN ('system', 'game'));

CREATE TRIGGER images_kind_is_fixed
BEFORE UPDATE OF kind ON images
WHEN NEW.kind <> OLD.kind
BEGIN
    SELECT RAISE(ABORT, 'an image kind cannot change');
END;

-- A system-disk assignment names a system image.
CREATE TRIGGER clients_system_disk_is_a_system_image
BEFORE UPDATE OF image_id ON clients
WHEN NEW.image_id IS NOT NULL
     AND (SELECT kind FROM images WHERE id = NEW.image_id) <> 'system'
BEGIN
    SELECT RAISE(ABORT, 'a system-disk assignment must name a system image');
END;

-- Which game disks an enrolled client gets, and at which LUN. LUN 0 is the
-- system disk.
CREATE TABLE client_games (
    client_id  TEXT NOT NULL REFERENCES clients (id),
    image_id   TEXT NOT NULL REFERENCES images (id),
    lun        INTEGER NOT NULL CHECK (lun BETWEEN 1 AND 7),
    -- Optional explicit pin; otherwise new game disks use the published version.
    version_id TEXT REFERENCES image_versions (id),
    writeback  TEXT NOT NULL CHECK (writeback IN ('disposable', 'persistent', 'maintenance')),
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),

    PRIMARY KEY (client_id, image_id),
    UNIQUE (client_id, lun)
) STRICT;

CREATE TRIGGER client_games_name_a_game_image
BEFORE INSERT ON client_games
WHEN (SELECT kind FROM images WHERE id = NEW.image_id) IS NOT 'game'
BEGIN
    SELECT RAISE(ABORT, 'a game assignment must name a game image');
END;

CREATE TRIGGER client_games_pin_belongs_to_the_game
BEFORE INSERT ON client_games
WHEN NEW.version_id IS NOT NULL AND NOT EXISTS (
    SELECT 1 FROM image_versions v WHERE v.id = NEW.version_id AND v.image_id = NEW.image_id
)
BEGIN
    SELECT RAISE(ABORT, 'a pinned version must be a version of the game');
END;

CREATE TRIGGER client_games_update_pin_belongs_to_the_game
BEFORE UPDATE OF version_id, image_id ON client_games
WHEN NEW.version_id IS NOT NULL AND NOT EXISTS (
    SELECT 1 FROM image_versions v WHERE v.id = NEW.version_id AND v.image_id = NEW.image_id
)
BEGIN
    SELECT RAISE(ABORT, 'a pinned version must be a version of the game');
END;

-- A client's private writable overlay of one game version: a thin snapshot of
-- the shared base, exported as an extra LUN of the client's system-disk
-- target. Its lifecycle follows storage_sessions.
CREATE TABLE game_disks (
    id          TEXT PRIMARY KEY NOT NULL CHECK (length(id) = 36),
    client_id   TEXT NOT NULL REFERENCES clients (id),
    image_id    TEXT NOT NULL REFERENCES images (id),
    version_id  TEXT NOT NULL REFERENCES image_versions (id),
    writeback   TEXT NOT NULL CHECK (writeback IN ('disposable', 'persistent', 'maintenance')),
    state       TEXT NOT NULL
                CHECK (state IN ('provisioning', 'ready', 'resetting', 'unknown', 'removed')),
    volume_name TEXT NOT NULL UNIQUE,
    volume_uuid TEXT,
    boot_count  INTEGER NOT NULL DEFAULT 0 CHECK (boot_count >= 0),
    detail      TEXT,
    created_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    updated_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    last_boot_at TEXT,
    removed_at  TEXT,

    CHECK ((state = 'removed') = (removed_at IS NOT NULL)),
    CHECK (state <> 'ready' OR volume_uuid IS NOT NULL)
) STRICT;

CREATE UNIQUE INDEX game_disks_one_live_per_game
    ON game_disks (client_id, image_id) WHERE state <> 'removed';
CREATE UNIQUE INDEX game_disks_one_maintenance_per_version
    ON game_disks (version_id) WHERE writeback = 'maintenance' AND state <> 'removed';

-- Every move of an image's published pointer, for history and rollback.
CREATE TABLE image_publications (
    seq            INTEGER PRIMARY KEY AUTOINCREMENT,
    image_id       TEXT NOT NULL REFERENCES images (id),
    version_id     TEXT NOT NULL REFERENCES image_versions (id),
    previous_id    TEXT REFERENCES image_versions (id),
    action         TEXT NOT NULL CHECK (action IN ('publish', 'rollback')),
    actor          TEXT NOT NULL,
    job_id         TEXT REFERENCES jobs (id),
    at             TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
) STRICT;

CREATE INDEX image_publications_by_image ON image_publications (image_id, seq);

-- Versions published before this migration: one history row each, oldest
-- publication first, so rollback has something to return to.
INSERT INTO image_publications (image_id, version_id, action, actor, at)
SELECT image_id, id, 'publish', 'migration', published_at
FROM image_versions
WHERE state = 'published' AND published_at IS NOT NULL
-- The current pointer last: rollback returns to the one before it.
ORDER BY id IN (SELECT published_version_id FROM images WHERE published_version_id IS NOT NULL),
         published_at;

-- A job that must not start before this UTC time (scheduled promotion).
ALTER TABLE jobs ADD COLUMN not_before TEXT;

CREATE INDEX jobs_by_schedule ON jobs (state, not_before);
