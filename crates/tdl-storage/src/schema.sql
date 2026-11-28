-- Migration v1: Initial TDL Next SQLite WAL Schema
-- Note: ZERO auth_key or raw secret columns exist anywhere in SQLite!

CREATE TABLE IF NOT EXISTS namespaces (
    namespace       TEXT PRIMARY KEY,
    app_kind        TEXT NOT NULL,
    api_id          INTEGER,
    home_dc         INTEGER NOT NULL DEFAULT 2,
    user_id         INTEGER,
    username        TEXT,
    first_name      TEXT,
    last_name       TEXT,
    is_bot          INTEGER NOT NULL DEFAULT 0,
    secret_ref      TEXT,
    created_at_ms   INTEGER NOT NULL,
    updated_at_ms   INTEGER NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS tasks (
    id                  TEXT PRIMARY KEY,
    namespace           TEXT NOT NULL REFERENCES namespaces(namespace) ON DELETE CASCADE,
    kind                TEXT NOT NULL,
    state               TEXT NOT NULL,
    total_size          INTEGER NOT NULL,
    media_json          TEXT,
    source_link_json    TEXT,
    destination         TEXT,
    staging_path        TEXT,
    created_at_ms       INTEGER NOT NULL,
    updated_at_ms       INTEGER NOT NULL,
    rate_limit_until_ms INTEGER,
    attempt             INTEGER NOT NULL DEFAULT 0,
    last_error          TEXT
) STRICT;

CREATE INDEX IF NOT EXISTS idx_tasks_ns_state_updated
    ON tasks(namespace, state, updated_at_ms DESC);

CREATE TABLE IF NOT EXISTS chunk_bitmaps (
    task_id             TEXT PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE,
    total_size          INTEGER NOT NULL,
    completed_bytes     INTEGER NOT NULL,
    compact_ranges      BLOB NOT NULL,
    part_header_crc32   INTEGER,
    updated_at_ms       INTEGER NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS transfer_history (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id         TEXT NOT NULL,
    namespace       TEXT NOT NULL REFERENCES namespaces(namespace) ON DELETE CASCADE,
    kind            TEXT NOT NULL,
    final_state     TEXT NOT NULL,
    destination     TEXT,
    total_bytes     INTEGER NOT NULL,
    duration_ms     INTEGER NOT NULL,
    completed_at_ms INTEGER NOT NULL,
    error_summary   TEXT
) STRICT;

CREATE INDEX IF NOT EXISTS idx_history_ns_completed
    ON transfer_history(namespace, completed_at_ms DESC);

CREATE TABLE IF NOT EXISTS peer_cache (
    namespace       TEXT NOT NULL REFERENCES namespaces(namespace) ON DELETE CASCADE,
    peer_kind       TEXT NOT NULL,
    peer_id         INTEGER NOT NULL,
    access_hash     INTEGER,
    bot             INTEGER,
    is_self         INTEGER,
    username        TEXT,
    title           TEXT,
    phone           TEXT,
    contacts_hash   INTEGER,
    updated_at_ms   INTEGER NOT NULL,
    PRIMARY KEY (namespace, peer_kind, peer_id)
) STRICT;

-- Intentionally contains ZERO auth_key columns. Keys live exclusively in SecretStore.
CREATE TABLE IF NOT EXISTS dc_endpoints (
    namespace       TEXT NOT NULL REFERENCES namespaces(namespace) ON DELETE CASCADE,
    dc_id           INTEGER NOT NULL,
    ipv4            TEXT NOT NULL,
    ipv6            TEXT NOT NULL,
    media_only_addr TEXT,
    cdn_addr        TEXT,
    updated_at_ms   INTEGER NOT NULL,
    PRIMARY KEY (namespace, dc_id)
) STRICT;

CREATE TABLE IF NOT EXISTS updates_state (
    namespace       TEXT PRIMARY KEY REFERENCES namespaces(namespace) ON DELETE CASCADE,
    pts             INTEGER NOT NULL,
    qts             INTEGER NOT NULL,
    date            INTEGER NOT NULL,
    seq             INTEGER NOT NULL,
    updated_at_ms   INTEGER NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS channel_updates_state (
    namespace       TEXT NOT NULL REFERENCES namespaces(namespace) ON DELETE CASCADE,
    channel_id      INTEGER NOT NULL,
    pts             INTEGER NOT NULL,
    updated_at_ms   INTEGER NOT NULL,
    PRIMARY KEY (namespace, channel_id)
) STRICT;

CREATE TABLE IF NOT EXISTS app_metadata (
    key             TEXT PRIMARY KEY,
    value_json      TEXT NOT NULL,
    updated_at_ms   INTEGER NOT NULL
) STRICT;

-- Strictly redacted configuration audit summary (no api_hash, passwords, or tokens).
CREATE TABLE IF NOT EXISTS config_audit (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    namespace       TEXT NOT NULL,
    changed_at_ms   INTEGER NOT NULL,
    summary_json    TEXT NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS legacy_kv_extras (
    namespace       TEXT NOT NULL REFERENCES namespaces(namespace) ON DELETE CASCADE,
    kv_key          TEXT NOT NULL,
    kv_value        BLOB NOT NULL,
    PRIMARY KEY (namespace, kv_key)
) STRICT;

CREATE TABLE IF NOT EXISTS legacy_resume (
    namespace       TEXT NOT NULL REFERENCES namespaces(namespace) ON DELETE CASCADE,
    fingerprint     TEXT NOT NULL,
    indices_json    TEXT NOT NULL,
    updated_at_ms   INTEGER NOT NULL,
    PRIMARY KEY (namespace, fingerprint)
) STRICT;
