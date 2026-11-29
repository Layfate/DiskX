-- Management (v0.6.0): scoped operator tokens, agent credentials, observed
-- client runtime, and authorized fleet actions.

-- Operator tokens. Only a SHA-256 of the token is stored; the token itself
-- is shown once, when it is created.
CREATE TABLE operators (
    id          TEXT PRIMARY KEY NOT NULL CHECK (length(id) = 36),
    name        TEXT NOT NULL UNIQUE
                CHECK (length(name) BETWEEN 1 AND 64
                       AND name NOT GLOB '*[^a-z0-9._-]*'
                       AND name <> 'bootstrap'),
    role        TEXT NOT NULL CHECK (role IN ('viewer', 'operator', 'admin')),
    token_hash  TEXT NOT NULL UNIQUE CHECK (length(token_hash) = 64),
    created_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    created_by  TEXT NOT NULL,
    expires_at  TEXT,
    revoked_at  TEXT
) STRICT;

-- One agent credential per client at most. The agent can act only as that
-- client.
CREATE TABLE agent_credentials (
    client_id   TEXT PRIMARY KEY NOT NULL REFERENCES clients (id),
    token_hash  TEXT NOT NULL UNIQUE CHECK (length(token_hash) = 64),
    issued_at   TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    issued_by   TEXT NOT NULL
) STRICT;

-- What an agent last reported. Observed, never desired state.
CREATE TABLE client_runtime (
    client_id      TEXT PRIMARY KEY NOT NULL REFERENCES clients (id),
    last_seen_at   TEXT NOT NULL,
    peer           TEXT NOT NULL,
    hostname       TEXT NOT NULL,
    os             TEXT NOT NULL,
    os_version     TEXT NOT NULL,
    agent_version  TEXT NOT NULL,
    uptime_seconds INTEGER NOT NULL CHECK (uptime_seconds >= 0),
    system_disk    TEXT
) STRICT;

-- Fleet actions. reboot and shutdown are carried out by the client's agent;
-- wake is a Wake-on-LAN packet the server sends itself.
CREATE TABLE client_actions (
    id             TEXT PRIMARY KEY NOT NULL CHECK (length(id) = 36),
    client_id      TEXT NOT NULL REFERENCES clients (id),
    kind           TEXT NOT NULL CHECK (kind IN ('reboot', 'shutdown', 'wake')),
    state          TEXT NOT NULL DEFAULT 'queued'
                   CHECK (state IN ('queued', 'delivered', 'succeeded', 'failed',
                                    'cancelled', 'expired')),
    requested_by   TEXT NOT NULL,
    correlation_id TEXT NOT NULL,
    created_at     TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    expires_at     TEXT NOT NULL,
    delivered_at   TEXT,
    finished_at    TEXT,
    detail         TEXT,

    CHECK ((state IN ('succeeded', 'failed', 'cancelled', 'expired')) = (finished_at IS NOT NULL)),
    CHECK (state <> 'delivered' OR delivered_at IS NOT NULL)
) STRICT;

CREATE INDEX client_actions_by_client ON client_actions (client_id, created_at);
CREATE INDEX client_actions_open ON client_actions (state) WHERE state IN ('queued', 'delivered');
