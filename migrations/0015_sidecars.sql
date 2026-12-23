-- Tracks sidecar/asset fetch attempts per library file and plugin.
CREATE TABLE sidecar_fetches (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    file_id INTEGER NOT NULL REFERENCES library_files(id) ON DELETE CASCADE,
    plugin_name TEXT NOT NULL,
    kind TEXT NOT NULL,
    language TEXT NOT NULL DEFAULT '',
    file_path TEXT,
    status TEXT NOT NULL CHECK(status IN ('downloaded', 'missing', 'failed')),
    last_error TEXT,
    attempted_at TEXT NOT NULL,
    UNIQUE(file_id, plugin_name, kind, language)
);

CREATE INDEX idx_sidecar_fetches_file ON sidecar_fetches(file_id);
