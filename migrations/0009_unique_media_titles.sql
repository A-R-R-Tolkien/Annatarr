CREATE UNIQUE INDEX media_items_plugin_title
    ON media_items (plugin_name, trim(title) COLLATE NOCASE);
