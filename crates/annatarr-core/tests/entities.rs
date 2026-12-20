use annatarr_core::db::Database;
use anyhow::Result;

#[tokio::test]
async fn artist_album_track_links_and_monitoring() -> Result<()> {
    let db = Database::open_in_memory().await?;
    let artist = db
        .insert_media_item("music", "artist", "Artist", true, "{}")
        .await?
        .id;
    let other = db
        .insert_media_item("other", "artist", "Other", true, "{}")
        .await?
        .id;
    for file in ["a", "b"] {
        db.upsert_library_file("library", "music", file, 42, None)
            .await?;
    }
    let files = db.list_library_files_for_plugin("music").await?;
    let track = |n: i32| {
        vec![
            ("album".to_owned(), "Album".to_owned()),
            ("track".to_owned(), n.to_string()),
        ]
    };
    let first = db.link_entity_file(artist, files[0].id, &track(1)).await?;
    assert_eq!(
        db.link_entity_file(artist, files[0].id, &track(1)).await?,
        first
    );
    let second = db.link_entity_file(artist, files[0].id, &track(2)).await?;
    db.link_entity_file(artist, files[1].id, &track(1)).await?;
    assert!(
        db.link_entity_file(other, files[0].id, &track(1))
            .await
            .is_err()
    );
    let tree = db.media_entities(artist).await?;
    assert_eq!(tree.len(), 4);
    assert_eq!(tree[2].file_count, 2);
    assert_eq!(tree[3].file_count, 1);
    assert_eq!(db.evaluation_files("music", Some(second)).await?.len(), 1);
    let album = tree[1].id;
    assert!(!db.monitor_entity(other, album, false).await?);
    assert!(!db.monitor_entity(artist, tree[0].id, false).await?);
    assert!(db.monitor_entity(artist, first, false).await?);
    assert!(db.monitor_entity(artist, album, false).await?);
    assert_eq!(db.resolve_entity(artist, &track(3)).await?, (None, false));
    assert!(!db.media_entities(artist).await?[3].effective);
    db.monitor_entity(artist, album, true).await?;
    assert_eq!(
        db.resolve_entity(artist, &track(1)).await?,
        (Some(first), false)
    );
    assert_eq!(
        db.resolve_entity(artist, &track(2)).await?,
        (Some(second), true)
    );
    db.update_media_item(artist, "Renamed", false, "{}").await?;
    let tree = db.media_entities(artist).await?;
    assert_eq!(tree[0].value, "Renamed");
    assert!(tree.iter().all(|e| !e.effective));
    db.remove_library_file("a").await?;
    assert_eq!(db.media_entities(artist).await?[3].file_count, 0);
    db.delete_media_item(artist).await?;
    assert!(db.media_entities(artist).await?.is_empty());
    assert_eq!(db.list_library_files_for_plugin("music").await?.len(), 1);
    Ok(())
}
