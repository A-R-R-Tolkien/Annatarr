-- media_items remains the owner of the root title, metadata and monitoring flag.
CREATE TABLE media_entities (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    media_id INTEGER NOT NULL REFERENCES media_items(id) ON DELETE CASCADE,
    parent_id INTEGER,
    kind TEXT NOT NULL,
    value TEXT NOT NULL,
    monitored INTEGER NOT NULL DEFAULT 1 CHECK(monitored IN (0,1)),
    UNIQUE(media_id,id),
    FOREIGN KEY(media_id,parent_id) REFERENCES media_entities(media_id,id) ON DELETE CASCADE,
    UNIQUE(parent_id,kind,value)
);
CREATE UNIQUE INDEX one_root_per_item ON media_entities(media_id) WHERE parent_id IS NULL;
CREATE INDEX entity_children ON media_entities(media_id,parent_id);

INSERT INTO media_entities(media_id,kind,value) SELECT id,media_type,title FROM media_items;
CREATE TRIGGER create_media_root AFTER INSERT ON media_items BEGIN
    INSERT INTO media_entities(media_id,kind,value) VALUES (NEW.id,NEW.media_type,NEW.title);
END;
CREATE TRIGGER rename_media_root AFTER UPDATE OF title ON media_items BEGIN
    UPDATE media_entities SET value=NEW.title WHERE media_id=NEW.id AND parent_id IS NULL;
END;

CREATE TABLE media_file_entities (
    file_id INTEGER NOT NULL REFERENCES library_files(id) ON DELETE CASCADE,
    entity_id INTEGER NOT NULL REFERENCES media_entities(id) ON DELETE CASCADE,
    PRIMARY KEY(file_id,entity_id)
);
CREATE INDEX files_by_entity ON media_file_entities(entity_id);
CREATE TRIGGER clear_reassigned_links AFTER UPDATE OF plugin_name ON library_files
WHEN OLD.plugin_name <> NEW.plugin_name BEGIN
    DELETE FROM media_file_entities WHERE file_id=NEW.id;
END;
