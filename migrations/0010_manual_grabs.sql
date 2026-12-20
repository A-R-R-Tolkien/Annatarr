-- Manual downloads have no associated library item.
CREATE TABLE grabs_new (
    id INTEGER PRIMARY KEY,
    release_id INTEGER NOT NULL REFERENCES releases(id),
    media_id INTEGER REFERENCES media_items(id),
    client_type TEXT NOT NULL,
    client_ref TEXT,
    state TEXT NOT NULL,
    dry_run INTEGER NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 1,
    UNIQUE(release_id, media_id)
);
INSERT INTO grabs_new SELECT id, release_id, media_id, client_type, client_ref,
    state, dry_run, created_at, updated_at, attempts FROM grabs;
DROP TABLE grabs;
ALTER TABLE grabs_new RENAME TO grabs;
CREATE UNIQUE INDEX manual_grab ON grabs(release_id) WHERE media_id IS NULL;
CREATE INDEX idx_grabs_state ON grabs(state);
CREATE INDEX idx_active_grabs ON grabs(client_type, client_ref)
WHERE state IN ('grabbed', 'downloading');
