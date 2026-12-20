-- Persistent library directories managed via config or the Web UI / API.

CREATE TABLE libraries (
    id INTEGER PRIMARY KEY,
    path TEXT NOT NULL UNIQUE,
    plugin_name TEXT NOT NULL,
    created_at TEXT NOT NULL
);

CREATE INDEX idx_libraries_plugin ON libraries(plugin_name);
