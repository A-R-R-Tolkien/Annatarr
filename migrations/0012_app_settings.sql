-- Non-secret operational settings editable live from the Web UI.
CREATE TABLE app_settings (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    dry_run INTEGER NOT NULL,
    max_grabs_per_cycle INTEGER NOT NULL CHECK (max_grabs_per_cycle > 0),
    imports_enabled INTEGER NOT NULL,
    imports_method TEXT NOT NULL,
    imports_fallback_to_copy INTEGER NOT NULL
);
