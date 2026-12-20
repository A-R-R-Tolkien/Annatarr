ALTER TABLE grabs ADD COLUMN attempts INTEGER NOT NULL DEFAULT 1;
CREATE INDEX idx_active_grabs ON grabs(client_type, client_ref)
WHERE state IN ('grabbed', 'downloading');
