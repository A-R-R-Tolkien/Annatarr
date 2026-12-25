-- Only validated catalog entries are selectable. Legacy metadata remains informational.
ALTER TABLE definitions ADD COLUMN preset_json TEXT;
