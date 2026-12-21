-- A catalog is a named library. The original libraries table holds its roots.
CREATE TABLE catalogs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    plugin_name TEXT NOT NULL,
    name TEXT NOT NULL COLLATE NOCASE UNIQUE,
    slug TEXT NOT NULL COLLATE NOCASE UNIQUE,
    is_default INTEGER NOT NULL DEFAULT 0,
    layout TEXT NOT NULL DEFAULT '',
    monitored INTEGER NOT NULL DEFAULT 1,
    quality TEXT NOT NULL DEFAULT '',
    metadata_enabled INTEGER NOT NULL DEFAULT 1
);
CREATE UNIQUE INDEX catalog_default ON catalogs(plugin_name) WHERE is_default=1;
INSERT INTO catalogs(plugin_name,name,slug,is_default)
SELECT plugin_name,
    CASE plugin_name WHEN 'movie-plugin' THEN 'Movies' WHEN 'show-plugin' THEN 'TV Shows' ELSE 'Library '||hex(plugin_name) END,
    CASE plugin_name WHEN 'movie-plugin' THEN 'movies' WHEN 'show-plugin' THEN 'tv-shows' ELSE 'library-'||lower(hex(plugin_name)) END,1
FROM (SELECT plugin_name FROM media_items UNION SELECT plugin_name FROM libraries UNION SELECT plugin_name FROM library_files);

ALTER TABLE media_items ADD COLUMN catalog_id INTEGER REFERENCES catalogs(id);
ALTER TABLE libraries ADD COLUMN catalog_id INTEGER REFERENCES catalogs(id);
UPDATE media_items SET catalog_id=(SELECT id FROM catalogs WHERE plugin_name=media_items.plugin_name AND is_default);
UPDATE libraries SET catalog_id=(SELECT id FROM catalogs WHERE plugin_name=libraries.plugin_name AND is_default);
DROP INDEX media_items_plugin_title;
CREATE UNIQUE INDEX media_items_library_title ON media_items(catalog_id,trim(title) COLLATE NOCASE);
CREATE INDEX catalog_roots ON libraries(catalog_id);
CREATE VIEW catalog_media AS SELECT m.*, c.slug AS library_slug FROM media_items m JOIN catalogs c ON c.id=m.catalog_id;
CREATE VIEW catalog_files AS SELECT f.*,coalesce(l.catalog_id,c.id) AS catalog_id FROM library_files f
 LEFT JOIN libraries l ON l.path=f.library_path AND l.plugin_name=f.plugin_name
 LEFT JOIN catalogs c ON c.plugin_name=f.plugin_name AND c.is_default=1;
