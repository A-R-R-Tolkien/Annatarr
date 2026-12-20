-- Runtime supporting tables for Torznab/Newznab cached capabilities and observed library files

CREATE TABLE indexer_caps (
    indexer_name TEXT PRIMARY KEY,
    url TEXT NOT NULL,
    caps_json TEXT NOT NULL,
    fetched_at TEXT NOT NULL
);

CREATE TABLE library_files (
    id INTEGER PRIMARY KEY,
    library_path TEXT NOT NULL,
    plugin_name TEXT NOT NULL,
    file_path TEXT NOT NULL UNIQUE,
    size_bytes INTEGER NOT NULL,
    quality TEXT,
    updated_at TEXT NOT NULL
);

CREATE INDEX idx_library_files_plugin ON library_files(plugin_name);
CREATE INDEX idx_candidates_release ON candidates(release_id);
CREATE INDEX idx_grabs_state ON grabs(state);
CREATE INDEX idx_media_items_type_monitored ON media_items(media_type, monitored);
