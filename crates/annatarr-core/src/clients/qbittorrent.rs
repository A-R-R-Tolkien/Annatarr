//! qBittorrent WebUI v2 client implementing [`ClientReader`] and [`Downloader`].

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use serde::Deserialize;

mod identity;
use identity::{magnet_hash, torrent_hash};

use crate::clients::{ClientItem, ClientItemState, ClientReader, ClientRef, Downloader};
use crate::http::{GrabPayload, LocalClientHttp};
use crate::secrets::SecretString;

#[derive(Debug, Deserialize)]
struct QbitTorrentInfo {
    content_path: Option<String>,
    hash: String,
    name: String,
    state: String,
    #[serde(default)]
    progress: f32,
}

#[derive(Clone, Copy)]
enum View {
    Queue,
    History,
}

fn map_qbit_state(raw: &str, progress: f32) -> ClientItemState {
    match raw {
        "uploading" | "stalledUP" | "queuedUP" | "forcedUP" | "checkingUP" | "pausedUP"
        | "stoppedUP" => ClientItemState::Completed,
        "error" | "missingFiles" => ClientItemState::Failed,
        "pausedDL" | "stoppedDL" => ClientItemState::Paused,
        "queuedDL" => ClientItemState::Queued,
        _ if progress >= 1.0 => ClientItemState::Completed,
        _ => ClientItemState::Downloading,
    }
}

fn parse_torrents(view: View, body: &str) -> Result<Vec<ClientItem>> {
    let torrents: Vec<QbitTorrentInfo> =
        serde_json::from_str(body).context("invalid qBittorrent torrents/info JSON")?;
    torrents
        .into_iter()
        .filter_map(|t| {
            let status = map_qbit_state(&t.state, t.progress);
            let include = match view {
                View::Queue => status != ClientItemState::Completed,
                View::History => matches!(
                    status,
                    ClientItemState::Completed | ClientItemState::Failed
                ),
            };
            include.then(|| {
                ensure!(
                    t.progress.is_finite() && !t.hash.trim().is_empty(),
                    "invalid downloader item"
                );
                Ok(ClientItem {
                    client_type: "qbittorrent".into(),
                    client_ref: t.hash.to_ascii_lowercase(),
                    title: t.name,
                    content_path: t.content_path.map(PathBuf::from),
                    progress: t.progress.clamp(0.0, 1.0),
                    state: status,
                })
            })
        })
        .collect()
}

fn check_receipt(body: &str) -> Result<()> {
    if body.trim() == "Fails." {
        bail!("qBittorrent failed to add payload");
    }
    Ok(())
}

/// qBittorrent API client using cookie-authenticated WebUI v2 endpoints.
#[derive(Clone)]
pub struct QbittorrentClient {
    base_url: String,
    username: String,
    password: SecretString,
    http: LocalClientHttp,
    logged_in: Arc<AtomicBool>,
}

impl QbittorrentClient {
    /// Creates a new qBittorrent client.
    pub fn new(base_url: String, username: String, password: SecretString) -> Result<Self> {
        let trimmed = base_url.trim_end_matches('/');
        let base_url = trimmed
            .strip_suffix("/api/v2")
            .unwrap_or(trimmed)
            .to_owned();
        let http = LocalClientHttp::with_origin(&base_url)?;
        Ok(Self {
            base_url,
            username,
            password,
            http,
            logged_in: Arc::new(AtomicBool::new(false)),
        })
    }

    async fn login(&self) -> Result<()> {
        let login_url = format!("{}/api/v2/auth/login", self.base_url);
        tracing::debug!(base_url = %self.base_url, "authenticating with qBittorrent");
        let (status, body) = self
            .http
            .post_form(
                &login_url,
                &[
                    ("username", self.username.as_str()),
                    ("password", self.password.expose()),
                ],
            )
            .await
            .context("qBittorrent login request failed")?;
        if !(200..300).contains(&status) || body.trim() != "Ok." {
            self.logged_in.store(false, Ordering::Release);
            tracing::warn!(status, "qBittorrent authentication failed");
            bail!("qBittorrent authentication failed (HTTP {status})");
        }
        self.logged_in.store(true, Ordering::Release);
        Ok(())
    }

    async fn ensure_login(&self) -> Result<()> {
        if self.logged_in.load(Ordering::Acquire) {
            return Ok(());
        }
        self.login().await
    }

    async fn read(&self, view: View) -> Result<Vec<ClientItem>> {
        self.ensure_login().await?;
        let url = format!("{}/api/v2/torrents/info", self.base_url);
        let (mut status, mut text) = self
            .http
            .get_text(&url, &[])
            .await
            .context("qBittorrent torrents/info request failed")?;
        if status == 403 {
            self.login().await?;
            (status, text) = self
                .http
                .get_text(&url, &[])
                .await
                .context("qBittorrent torrents/info retry failed")?;
        }
        if !(200..300).contains(&status) {
            bail!("qBittorrent torrents/info returned HTTP {status}");
        }
        parse_torrents(view, &text)
    }

    async fn post_add(&self, payload: &GrabPayload) -> Result<(u16, String)> {
        let url = format!("{}/api/v2/torrents/add", self.base_url);
        match payload {
            GrabPayload::Magnet(m) => self.http.post_form(&url, &[("urls", m.as_str())]).await,
            GrabPayload::Torrent { filename, bytes } => {
                self.http
                    .post_multipart_file(&url, &[], "torrents", filename.clone(), bytes.clone(), Vec::new())
                    .await
            }
            GrabPayload::Nzb { .. } => unreachable!(),
        }
    }
}

#[async_trait]
impl ClientReader for QbittorrentClient {
    fn client_type(&self) -> &str {
        "qbittorrent"
    }

    async fn queue(&self) -> Result<Vec<ClientItem>> {
        self.read(View::Queue).await
    }

    async fn history(&self) -> Result<Vec<ClientItem>> {
        self.read(View::History).await
    }
}

#[async_trait]
impl Downloader for QbittorrentClient {
    fn client_type(&self) -> &str {
        "qbittorrent"
    }

    fn supports_payload(&self, payload: &GrabPayload) -> bool {
        matches!(
            payload,
            GrabPayload::Magnet(_) | GrabPayload::Torrent { .. }
        )
    }

    async fn add(&self, payload: GrabPayload) -> Result<ClientRef> {
        let reference = match &payload {
            GrabPayload::Magnet(m) => magnet_hash(m)?,
            GrabPayload::Torrent { bytes, .. } => torrent_hash(bytes)?,
            GrabPayload::Nzb { .. } => bail!("qBittorrent does not support NZB payloads"),
        };
        self.ensure_login().await?;
        let (mut status, mut body) = self.post_add(&payload).await?;
        if status == 403 {
            self.login().await?;
            (status, body) = self.post_add(&payload).await?;
        }
        if !(200..300).contains(&status) {
            bail!("qBittorrent failed to add payload (HTTP {status})");
        }
        check_receipt(&body)?;
        Ok(ClientRef {
            client_type: "qbittorrent".into(),
            reference,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, routing::post};
    use std::path::Path;

    #[test]
    fn parses_queue_history_and_receipt() -> Result<()> {
        let body = r#"[{"hash":"AB","name":"one","state":"pausedDL","progress":0.5},{"hash":"CD","name":"two","state":"stalledUP","content_path":"/data/two","progress":1},{"hash":"EF","name":"three","state":"missingFiles"}]"#;
        let queue = parse_torrents(View::Queue, body)?;
        assert_eq!(queue.len(), 2);
        assert_eq!(queue[0].client_ref, "ab");
        assert_eq!(queue[0].state, ClientItemState::Paused);
        let history = parse_torrents(View::History, body)?;
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].content_path.as_deref(), Some(Path::new("/data/two")));
        assert_eq!(history[1].state, ClientItemState::Failed);
        assert!(parse_torrents(View::Queue, "invalid").is_err());
        assert!(check_receipt("Fails.").is_err());
        check_receipt("Ok.")?;
        Ok(())
    }

    #[tokio::test]
    async fn submits_magnet_and_torrent() -> Result<()> {
        let server = Router::new()
            .route("/api/v2/auth/login", post(|| async { "Ok." }))
            .route(
                "/api/v2/torrents/add",
                post(|body: String| async move {
                    if body.starts_with("urls=magnet%3A")
                        || (body.contains("name=\"torrents\"")
                            && body.contains("d4:infod4:name3:fooee"))
                    {
                        "Ok."
                    } else {
                        "Fails."
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let task = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
        let qbit = QbittorrentClient::new(base, "admin".into(), SecretString::new("pw"))?;
        let hash = "a".repeat(40);
        assert_eq!(
            qbit.add(GrabPayload::Magnet(format!("magnet:?xt=urn:btih:{hash}")))
                .await?
                .reference,
            hash
        );
        let torrent = qbit
            .add(GrabPayload::Torrent {
                filename: "foo.torrent".into(),
                bytes: b"d4:infod4:name3:fooee".to_vec(),
            })
            .await?;
        assert_eq!(torrent.reference.len(), 40);
        assert!(
            qbit.add(GrabPayload::Nzb {
                filename: "foo.nzb".into(),
                bytes: b"<nzb/>".to_vec(),
            })
            .await
            .is_err()
        );
        task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn sends_csrf_headers_forwards_sid_cookie_reuses_session_and_reauths_on_403() -> Result<()>
    {
        use axum::http::{HeaderMap, StatusCode, header};
        use axum::response::IntoResponse;
        use axum::routing::get;
        use std::sync::atomic::AtomicUsize;

        let logins = Arc::new(AtomicUsize::new(0));
        let info_calls = Arc::new(AtomicUsize::new(0));
        let logins_c = logins.clone();
        let info_c = info_calls.clone();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let expected_origin = format!("http://{addr}");
        let expected_referer = format!("http://{addr}/");
        let origin_login = expected_origin.clone();
        let referer_login = expected_referer.clone();
        let origin_info = expected_origin.clone();
        let referer_info = expected_referer.clone();

        let server = Router::new()
            .route(
                "/api/v2/auth/login",
                post(move |headers: HeaderMap, body: String| {
                    let logins = logins_c.clone();
                    let origin = origin_login.clone();
                    let referer = referer_login.clone();
                    async move {
                        assert_eq!(
                            headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()),
                            Some(origin.as_str())
                        );
                        assert_eq!(
                            headers.get(header::REFERER).and_then(|v| v.to_str().ok()),
                            Some(referer.as_str())
                        );
                        assert!(body.contains("username=admin"));
                        assert!(body.contains("password=my+pass+word"));
                        let n = logins.fetch_add(1, Ordering::SeqCst) + 1;
                        let mut resp_headers = HeaderMap::new();
                        resp_headers.insert(
                            header::SET_COOKIE,
                            format!("SID=sess{n}; HttpOnly; path=/; SameSite=Strict")
                                .parse()
                                .unwrap(),
                        );
                        (StatusCode::OK, resp_headers, "Ok.").into_response()
                    }
                }),
            )
            .route(
                "/api/v2/torrents/info",
                get(move |headers: HeaderMap| {
                    let info_calls = info_c.clone();
                    let origin = origin_info.clone();
                    let referer = referer_info.clone();
                    async move {
                        assert_eq!(
                            headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()),
                            Some(origin.as_str())
                        );
                        assert_eq!(
                            headers.get(header::REFERER).and_then(|v| v.to_str().ok()),
                            Some(referer.as_str())
                        );
                        let cookie = headers
                            .get(header::COOKIE)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        let call = info_calls.fetch_add(1, Ordering::SeqCst);
                        // First two calls use sess1; third call simulates session expiry -> 403;
                        // retry succeeds with sess2.
                        if call == 2 && cookie == "SID=sess1" {
                            return (StatusCode::FORBIDDEN, "Forbidden").into_response();
                        }
                        if (call < 2 && cookie == "SID=sess1")
                            || (call >= 3 && cookie == "SID=sess2")
                        {
                            (StatusCode::OK, "[]").into_response()
                        } else {
                            (StatusCode::FORBIDDEN, "Missing SID").into_response()
                        }
                    }
                }),
            );

        let task = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
        // Also verify trailing /api/v2 is normalized.
        let qbit = QbittorrentClient::new(
            format!("{expected_origin}/api/v2/"),
            "admin".into(),
            SecretString::new("my pass word"),
        )?;

        assert!(qbit.queue().await?.is_empty());
        assert!(qbit.history().await?.is_empty());
        assert_eq!(logins.load(Ordering::SeqCst), 1);

        // Triggers 403 on call 2, automatically re-authenticates once, and succeeds on call 3.
        assert!(qbit.queue().await?.is_empty());
        assert_eq!(logins.load(Ordering::SeqCst), 2);

        task.abort();
        Ok(())
    }
}
