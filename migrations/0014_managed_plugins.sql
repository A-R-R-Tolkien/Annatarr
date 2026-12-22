-- Web-UI/API-managed plugins installed independently of config.toml,
-- with explicitly approved outbound HTTP host grants.
CREATE TABLE managed_plugins (
    name TEXT PRIMARY KEY,
    enabled INTEGER NOT NULL DEFAULT 1,
    approved_hosts_json TEXT NOT NULL DEFAULT '[]',
    installed_path TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
