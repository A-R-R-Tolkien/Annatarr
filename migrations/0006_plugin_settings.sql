-- Only enumerated non-secret preferences are stored here. Credentials remain host grants.
CREATE TABLE plugin_settings (
    plugin_name TEXT PRIMARY KEY,
    values_json TEXT NOT NULL CHECK(json_valid(values_json))
);
