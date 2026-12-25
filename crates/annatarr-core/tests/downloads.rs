use annatarr_core::{
    clients::{ClientItem, ClientItemState, MockClient},
    daemon::poll_clients_once,
    db::Database,
};
use std::sync::Arc;

#[tokio::test]
async fn older_active_job_survives_two_hundred_newer_completed_jobs() -> anyhow::Result<()> {
    let db = Database::open_in_memory().await?;
    let media = db
        .insert_media_item("saga", "show", "Test", true, "{}")
        .await?;
    for n in 0..201 {
        let id = db
            .insert_release_if_new(
                "feed",
                "Test",
                &format!("https://example.org/{n}"),
                "now",
                "{}",
            )
            .await?
            .unwrap();
        db.insert_grab(
            id,
            media.id,
            "mock",
            Some(&n.to_string()),
            if n == 0 { "grabbed" } else { "completed" },
            false,
        )
        .await?;
    }
    let client = Arc::new(MockClient::new("mock"));
    client.set_history(vec![ClientItem {
        content_path: None,
        client_type: "mock".into(),
        client_ref: "0".into(),
        title: "Test".into(),
        state: ClientItemState::Completed,
        progress: 1.0,
    }]);
    assert_eq!(db.active_grabs().await?.len(), 1);
    poll_clients_once(&db, &[client]).await?;
    assert!(db.active_grabs().await?.is_empty());
    assert_eq!(db.list_grabs(201).await?.last().unwrap().state, "completed");
    Ok(())
}

#[cfg(feature = "sabnzbd")]
#[tokio::test]
async fn sab_upload_queue_processing_completion_and_missing_id() -> anyhow::Result<()> {
    use annatarr_core::{
        clients::{ClientReader, Downloader, sabnzbd::SabnzbdClient},
        http::GrabPayload,
        secrets::SecretString,
    };
    use axum::{Json, Router, extract::Query, routing::any};
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let step = Arc::new(AtomicUsize::new(0));
    let counter = step.clone();
    let handler = move |Query(q): Query<HashMap<String, String>>, body: String| {
        let n = counter.fetch_add(1, Ordering::SeqCst);
        async move {
            assert_eq!(q["apikey"], "test key");
            assert_eq!(q["output"], "json");
            Json(match (n, q["mode"].as_str()) {
                (0, "addfile") => {
                    for expected in [
                        "name=\"nzbfile\"",
                        "filename=\"demo.nzb\"",
                        "<nzb/>",
                        "name=\"cat\"",
                        "movies",
                    ] {
                        assert!(body.contains(expected));
                    }
                    json!({"status":true,"nzo_ids":["job1"]})
                }
                (1, "queue") => {
                    json!({"queue":{"slots":[{"nzo_id":"job1","filename":"demo","percentage":"45","status":"Downloading"}]}})
                }
                (2..=3, "history") => {
                    json!({"history":{"slots":[{"nzo_id":"job1","name":"demo","storage":"/downloads/demo","status":if n==2{"Extracting"}else{"Completed"}}]}})
                }
                (4, "addfile") => json!({"status":true,"nzo_ids":[]}),
                (5, "queue") => json!({"status":false,"error":"unavailable"}),
                _ => panic!("unexpected request"),
            })
        }
    };
    let app = Router::new().route("/sab/api", any(handler));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let client = SabnzbdClient::new(
        format!("http://{}/sab/api/", listener.local_addr()?),
        SecretString::new("test key"),
    )?
    .with_category(Some("movies".into()))
    .with_plugins_dir(std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../plugins"));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let payload = || GrabPayload::Nzb {
        filename: "demo.nzb".into(),
        bytes: b"<nzb/>".to_vec(),
    };
    let job = client.add(payload()).await?;
    assert_eq!(job.reference, "job1");
    let queue = client.queue().await?;
    assert_eq!(queue[0].client_ref, job.reference);
    assert_eq!(queue[0].progress, 0.45);
    assert_eq!(
        client.history().await?[0].state,
        ClientItemState::Downloading
    );
    let history = client.history().await?;
    assert_eq!(
        history[0].content_path.as_deref(),
        Some(std::path::Path::new("/downloads/demo"))
    );
    assert_eq!(history[0].state, ClientItemState::Completed);
    assert!(
        client
            .add(payload())
            .await
            .unwrap_err()
            .to_string()
            .contains("no job ID")
    );
    assert!(client.queue().await.is_err());
    assert_eq!(step.load(Ordering::SeqCst), 6);
    server.abort();
    Ok(())
}

#[cfg(feature = "qbittorrent")]
#[tokio::test]
async fn torrent_upload_matches_client_history() -> anyhow::Result<()> {
    use annatarr_core::{
        clients::{ClientReader, Downloader, qbittorrent::QbittorrentClient},
        http::GrabPayload,
        secrets::SecretString,
    };
    use axum::{
        Json, Router,
        routing::{get, post},
    };
    let app=Router::new()
        .route("/api/v2/auth/login",post(|| async {"Ok."}))
        .route("/api/v2/torrents/add",post(|body: String| async move {
            assert!(body.contains("demo.torrent"));
            "Ok."
        }))
        .route("/api/v2/torrents/info",get(|| async {
            Json(serde_json::json!([{"name":"foo","content_path":"/downloads/foo","hash":"4e42b255e374e4071aa55ab6e08c6418055827fb","state":"uploading","progress":1.0}]))
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let client = QbittorrentClient::new(
        format!("http://{}", listener.local_addr()?),
        "test".to_owned(),
        SecretString::new("example"),
    )?
    .with_plugins_dir(std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../plugins"));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let job = client
        .add(GrabPayload::Torrent {
            filename: "demo.torrent".into(),
            bytes: b"d7:comment4:info4:infod4:name3:fooee".to_vec(),
        })
        .await?;
    let history = client.history().await?;
    assert_eq!(history[0].client_ref, job.reference);
    assert_eq!(
        history[0].content_path.as_deref(),
        Some(std::path::Path::new("/downloads/foo"))
    );
    assert_eq!(history[0].state, ClientItemState::Completed);
    server.abort();
    Ok(())
}
