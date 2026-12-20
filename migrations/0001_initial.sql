-- Initial schema for mediamon v1 (sections 9 and 18)

CREATE TABLE releases (
    id INTEGER PRIMARY KEY,
    indexer TEXT NOT NULL,
    title TEXT NOT NULL,
    link TEXT NOT NULL,
    published TEXT NOT NULL,
    fetched_at TEXT NOT NULL,
    raw_json TEXT NOT NULL,
    UNIQUE(indexer, link)
);

CREATE TABLE media_items (
    id INTEGER PRIMARY KEY,
    plugin_name TEXT NOT NULL,
    media_type TEXT NOT NULL,              -- opaque label from the plugin schema
    title TEXT NOT NULL,
    monitored INTEGER NOT NULL DEFAULT 1,
    properties_json TEXT NOT NULL,         -- validated against the plugin schema
    enrich_status TEXT,                    -- ok | failed | NULL
    enriched_at TEXT,
    created_at TEXT NOT NULL
);

CREATE TABLE candidates (
    id INTEGER PRIMARY KEY,
    release_id INTEGER NOT NULL REFERENCES releases(id),
    media_id INTEGER REFERENCES media_items(id),
    plugin_name TEXT NOT NULL,
    action TEXT NOT NULL,                  -- skip | grab | upgrade | manual-review
    reason TEXT,
    parsed_json TEXT NOT NULL,
    created_at TEXT NOT NULL,
    UNIQUE(release_id, plugin_name)
);

CREATE TABLE grabs (
    id INTEGER PRIMARY KEY,
    release_id INTEGER NOT NULL REFERENCES releases(id),
    media_id INTEGER NOT NULL REFERENCES media_items(id),
    client_type TEXT NOT NULL,
    client_ref TEXT,
    state TEXT NOT NULL,                   -- approved | grabbed | downloading | completed | failed | rejected
    dry_run INTEGER NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    UNIQUE(release_id, media_id)
);

CREATE TABLE file_events (
    id INTEGER PRIMARY KEY,
    path TEXT NOT NULL,
    event_type TEXT NOT NULL,              -- created | modified | deleted
    size_bytes INTEGER,
    detected_at TEXT NOT NULL
);

CREATE TABLE client_snapshots (
    id INTEGER PRIMARY KEY,
    client_type TEXT NOT NULL,
    snapshot_at TEXT NOT NULL,
    payload_json TEXT NOT NULL
);

CREATE TABLE feed_polls (
    id INTEGER PRIMARY KEY,
    feed_url TEXT NOT NULL,
    polled_at TEXT NOT NULL,
    status TEXT NOT NULL,                  -- ok | error
    error TEXT,
    entries_new INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE http_audit (
    id INTEGER PRIMARY KEY,
    plugin_name TEXT NOT NULL,
    url TEXT NOT NULL,
    status INTEGER,
    bytes INTEGER,
    cached INTEGER NOT NULL,
    at TEXT NOT NULL
);

CREATE TABLE definitions (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    kind TEXT NOT NULL,                  -- torznab | newznab | plugin | declarative
    version TEXT NOT NULL,
    previous_version TEXT,
    sha256 TEXT NOT NULL,
    source TEXT,
    installed_at TEXT NOT NULL
);
