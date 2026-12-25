//! Connections maintained by the daemon independently of read-only TOML settings.
use super::*;
use crate::config::IndexerConfig;
use std::{fs, io::Write, os::unix::fs::PermissionsExt};

#[derive(Clone, Serialize, Deserialize)]
pub struct Spec {
    pub name: String,
    pub kind: String,
    pub url: String,
    #[serde(default)]
    pub username: String,
    pub category: String,
    pub enabled: bool,
    pub priority: u8,
    pub interval: u32,
    #[serde(default)]
    pub import_options: crate::importer::ClientOptions,
}

#[derive(Serialize, Deserialize)]
pub enum Request {
    List,
    Test {
        spec: Spec,
        key: String,
        editing: bool,
    },
    Save {
        spec: Spec,
        key: String,
        editing: bool,
    },
    Remove {
        name: String,
    },
}

#[derive(Serialize, Deserialize, Default)]
pub struct Reply {
    #[serde(default)]
    pub presets: Vec<crate::indexers::Preset>,
    pub managed: Vec<Spec>,
    pub external: Vec<(String, String)>,
    pub message: String,
    pub categories: Vec<(String, String)>,
    pub success: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Saved {
    spec: Spec,
    key: String,
}

impl Spec {
    fn is_sab(&self) -> bool {
        self.kind == "sabnzbd"
    }
    fn is_qbit(&self) -> bool {
        self.kind == "qbittorrent"
    }
    fn is_client(&self) -> bool {
        self.is_sab() || self.is_qbit()
    }
    fn is_rss(&self) -> bool {
        self.kind == "rss"
    }
    fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            matches!(
                self.kind.as_str(),
                "torznab" | "newznab" | "rss" | "sabnzbd" | "qbittorrent"
            ),
            "Unknown protocol"
        );
        anyhow::ensure!(
            !self.name.trim().is_empty()
                && self.name.len() <= 100
                && !self.name.contains(char::is_control),
            "Invalid name"
        );
        let url = url::Url::parse(&self.url)?;
        anyhow::ensure!(
            self.url.len() <= 2048
                && url.host_str().is_some()
                && (url.scheme() == "https" || (self.is_client() && url.scheme() == "http"))
                && url.username().is_empty()
                && url.password().is_none()
                && url.fragment().is_none()
                && url.query().is_none(),
            "Invalid endpoint"
        );
        anyhow::ensure!(
            (1..=86400).contains(&self.interval)
                && self.priority > 0
                && self.category.len() <= 128
                && !self.category.contains(char::is_control),
            "Invalid options"
        );
        if self.is_sab() {
            anyhow::ensure!(self.name == "SABnzbd", "Invalid client name");
        } else if self.is_qbit() {
            anyhow::ensure!(
                self.name == "qBittorrent"
                    && !self.username.trim().is_empty()
                    && self.username.len() <= 128
                    && !self.username.contains(char::is_control),
                "Invalid client name or username"
            );
        } else if self.is_rss() {
            anyhow::ensure!(
                self.name != "SABnzbd" && self.name != "qBittorrent",
                "Invalid feed name"
            );
        } else {
            anyhow::ensure!(
                self.name != "SABnzbd"
                    && self.name != "qBittorrent"
                    && (self.category.is_empty()
                        || self.category.split(',').all(|s| s.parse::<u32>().is_ok())),
                "Invalid indexer"
            );
        }
        Ok(())
    }
}

impl Saved {
    fn secret(&self) -> Option<SecretString> {
        (!self.key.is_empty()).then(|| SecretString::new(&self.key))
    }
    #[cfg(feature = "sabnzbd")]
    fn client(&self) -> Result<Arc<crate::clients::sabnzbd::SabnzbdClient>> {
        Ok(Arc::new(
            crate::clients::sabnzbd::SabnzbdClient::new(
                self.spec.url.clone(),
                self.secret().context("Missing API key")?,
            )?
            .with_category(Some(self.spec.category.clone())),
        ))
    }
    #[cfg(feature = "qbittorrent")]
    fn qbit_client(&self) -> Result<Arc<crate::clients::qbittorrent::QbittorrentClient>> {
        Ok(Arc::new(crate::clients::qbittorrent::QbittorrentClient::new(
            self.spec.url.clone(),
            self.spec.username.clone(),
            self.secret().context("Missing password")?,
        )?))
    }
}

impl ApiService {
    fn connection_path(&self) -> PathBuf {
        self.config.app.data_dir.join("connections.secret")
    }

    pub(crate) fn load_connections(&self) -> Result<()> {
        let path = self.connection_path();
        let meta = match path.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            other => other?,
        };
        anyhow::ensure!(
            meta.is_file() && meta.permissions().mode() & 0o077 == 0 && meta.len() <= 2_000_000,
            "Invalid connections.secret file or permissions"
        );
        let entries: Vec<Saved> = serde_json::from_slice(&fs::read(path)?)
            .map_err(|_| anyhow::anyhow!("Invalid connections.secret"))?;
        for e in &entries {
            e.spec.validate()?;
        }
        self.activate(entries, false)
    }

    fn external_sab(&self) -> bool {
        self.config
            .clients
            .sabnzbd
            .as_ref()
            .is_some_and(|c| c.enabled)
    }
    fn external_qbit(&self) -> bool {
        self.config
            .clients
            .qbittorrent
            .as_ref()
            .is_some_and(|c| c.enabled)
    }
    fn reserved(&self, name: &str) -> bool {
        self.config.indexers.iter().any(|i| i.name == name)
            || self.config.feeds.iter().any(|f| f.name == name)
            || (name == "SABnzbd" && self.external_sab())
            || (name == "qBittorrent" && self.external_qbit())
    }
    fn activate(&self, entries: Vec<Saved>, persist: bool) -> Result<()> {
        #[cfg(feature = "sabnzbd")]
        let client = entries
            .iter()
            .find(|e| e.spec.is_sab() && e.spec.enabled && !self.external_sab())
            .map(Saved::client)
            .transpose()?;
        #[cfg(feature = "qbittorrent")]
        let qbit = entries
            .iter()
            .find(|e| e.spec.is_qbit() && e.spec.enabled && !self.external_qbit())
            .map(Saved::qbit_client)
            .transpose()?;
        if persist {
            let dir = &self.config.app.data_dir;
            fs::create_dir_all(dir)?;
            let mut file = tempfile::NamedTempFile::new_in(dir)?;
            file.as_file()
                .set_permissions(fs::Permissions::from_mode(0o600))?;
            let bytes = serde_json::to_vec(&entries)?;
            anyhow::ensure!(bytes.len() <= 2_000_000, "Too many connections");
            file.write_all(&bytes)?;
            file.as_file().sync_all()?;
            file.persist(self.connection_path())?;
        }
        for entry in &entries {
            if let Some(key) = entry.secret() {
                self.fetcher.register_secret(&key);
            }
        }
        #[cfg(feature = "sabnzbd")]
        self.grabber.set_managed_sab(client);
        #[cfg(feature = "qbittorrent")]
        self.grabber.set_managed_qbit(qbit);
        *self.connections.lock().unwrap() = entries;
        self.search_cache.lock().unwrap().clear();
        Ok(())
    }

    pub(crate) fn readers(&self) -> Vec<Arc<dyn ClientReader>> {
        let mut readers = self.client_readers.clone();
        readers.extend(self.grabber.managed_readers());
        readers
    }

    pub(crate) fn managed_schedule(&self) -> Vec<Spec> {
        self.connections
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.spec.enabled && !self.reserved(&e.spec.name))
            .map(|e| e.spec.clone())
            .collect()
    }

    pub(super) fn feed_sources(&self) -> Vec<crate::config::FeedConfig> {
        let mut entries = self.config.feeds.clone();
        for entry in self.connections.lock().unwrap().iter() {
            let s = &entry.spec;
            if !s.is_rss() || !s.enabled || self.reserved(&s.name) {
                continue;
            }
            entries.push(crate::config::FeedConfig {
                name: s.name.clone(),
                url: s.url.clone(),
                poll_interval_secs: s.interval.into(),
                plugins: vec![],
            });
        }
        entries
    }

    pub(super) fn indexer_sources(&self) -> Vec<(IndexerConfig, Option<SecretString>)> {
        let mut entries: Vec<_> = self
            .config
            .indexers
            .iter()
            .map(|i| (i.clone(), self.indexer_keys.get(&i.name).cloned()))
            .collect();
        for entry in self.connections.lock().unwrap().iter() {
            let s = &entry.spec;
            if s.is_client() || s.is_rss() || !s.enabled || self.reserved(&s.name) {
                continue;
            }
            let mut url = url::Url::parse(&s.url).expect("validated connection");
            if !s.category.is_empty() {
                url.query_pairs_mut().append_pair("cat", &s.category);
            }
            entries.push((
                IndexerConfig {
                    name: s.name.clone(),
                    kind: s.kind.clone(),
                    url: url.to_string(),
                    poll_interval_secs: s.interval.into(),
                    plugins: vec![],
                    api_key: None,
                    api_key_file: None,
                    api_key_env: None,
                },
                entry.secret(),
            ));
        }
        entries
    }

    pub async fn connections(&self, request: Request) -> Reply {
        let _lock = self.settings_lock.lock().await;
        let mut entries = self.connections.lock().unwrap().clone();
        let fail = |message: &str| Reply {
            message: message.into(),
            ..Default::default()
        };
        let mut reply = Reply {
            success: true,
            ..Default::default()
        };
        let save = matches!(request, Request::Save { .. });
        match request {
            Request::List => {
                reply.presets = match self.db.indexer_presets().await {
                    Ok(presets) => presets,
                    Err(err) => return fail(&err.to_string()),
                };
                reply.managed = entries.into_iter().map(|e| e.spec).collect();
                reply.external = self
                    .config
                    .indexers
                    .iter()
                    .map(|i| (i.name.clone(), i.kind.clone()))
                    .chain(
                        self.config
                            .feeds
                            .iter()
                            .map(|f| (f.name.clone(), "rss".into())),
                    )
                    .collect();
                for c in &self.client_readers {
                    reply
                        .external
                        .push((c.client_type().into(), c.client_type().into()));
                }
                return reply;
            }
            Request::Remove { name } => {
                if !entries.iter().any(|e| e.spec.name == name) {
                    return fail("Connection no longer exists.");
                }
                entries.retain(|e| e.spec.name != name);
                reply.message = "Connection removed.".into();
            }
            Request::Test { spec, key, editing } | Request::Save { spec, key, editing } => {
                if spec.validate().is_err() {
                    return fail(
                        "Check the name, category and interval. Use a base URL without credentials or query parameters. Indexers require HTTPS.",
                    );
                }
                if self.reserved(&spec.name) {
                    return fail(
                        "This name is managed in the configuration file. Edit that file or choose another name.",
                    );
                }
                let previous = entries.iter().find(|e| e.spec.name == spec.name);
                if editing != previous.is_some() {
                    return fail("Connection already exists or was removed. Reload settings.");
                }
                let mut key = if spec.is_qbit() {
                    key
                } else {
                    key.trim().to_owned()
                };
                if key.is_empty()
                    && let Some(old) = previous
                {
                    if (old.spec.url != spec.url
                        || old.spec.kind != spec.kind
                        || old.spec.username != spec.username)
                        && !old.key.is_empty()
                    {
                        return fail("Re-enter the key when changing the endpoint, protocol, or username.");
                    }
                    key.clone_from(&old.key);
                }
                let invalid_chars = if spec.is_qbit() {
                    key.contains(char::is_control)
                } else {
                    key.contains(char::is_whitespace)
                };
                if (spec.is_client() && key.is_empty()) || key.len() > 4096 || invalid_chars {
                    return fail("Enter a valid API key or password.");
                }
                let entry = Saved { spec, key };
                if !save || entry.spec.enabled {
                    if let Err(message) = self.test_connection(&entry, &mut reply).await {
                        return fail(&message);
                    }
                }
                if !save {
                    reply.message = "Connection verified. No changes saved.".into();
                    return reply;
                }
                entries.retain(|e| e.spec.name != entry.spec.name);
                entries.push(entry);
                entries.sort_by_key(|e| e.spec.priority);
                reply.message = "Connection saved.".into();
            }
        }
        if self.activate(entries, true).is_err() {
            return fail("Could not save the connection. Check data directory permissions.");
        }
        reply
    }

    async fn test_connection(
        &self,
        entry: &Saved,
        _reply: &mut Reply,
    ) -> std::result::Result<(), String> {
        if entry.spec.is_sab() {
            #[cfg(feature = "sabnzbd")]
            {
                if let Some(k) = entry.secret() {
                    self.fetcher.register_secret(&k);
                }
                let client = entry
                    .client()
                    .map_err(|_| "Cannot initialize SABnzbd.".to_owned())?;
                if let Err(err) = client.queue().await {
                    tracing::warn!(
                        url = %entry.spec.url,
                        error = %self.fetcher.redact_str(&format!("{err:#}")),
                        "SABnzbd connection test failed"
                    );
                    return Err(
                        "Cannot read the SABnzbd queue. Check the base URL and full API key."
                            .to_owned(),
                    );
                }
                return Ok(());
            }
            #[cfg(not(feature = "sabnzbd"))]
            return Err("SABnzbd support is disabled in this daemon.".into());
        }
        if entry.spec.is_qbit() {
            #[cfg(feature = "qbittorrent")]
            {
                if let Some(k) = entry.secret() {
                    self.fetcher.register_secret(&k);
                }
                let client = entry
                    .qbit_client()
                    .map_err(|_| "Cannot initialize qBittorrent.".to_owned())?;
                if let Err(err) = client.queue().await {
                    tracing::warn!(
                        url = %entry.spec.url,
                        error = %self.fetcher.redact_str(&format!("{err:#}")),
                        "qBittorrent connection test failed"
                    );
                    return Err(
                        "Cannot read the qBittorrent queue. Check the base URL, username, and password."
                            .to_owned(),
                    );
                }
                return Ok(());
            }
            #[cfg(not(feature = "qbittorrent"))]
            return Err("qBittorrent support is disabled in this daemon.".into());
        }
        if entry.spec.is_rss() {
            let s = &entry.spec;
            let error = "Could not fetch or parse the RSS/Atom feed. Check the HTTPS URL.";
            let xml = self
                .fetcher
                .fetch_feed(&s.name, &s.url)
                .await
                .map_err(|_| error.to_owned())?;
            crate::feeds::parse_feed_bytes(&s.name, &xml).map_err(|_| error.to_owned())?;
            return Ok(());
        }
        #[cfg(feature = "torznab")]
        {
            use crate::feeds::torznab::*;
            let key = entry.secret();
            if let Some(k) = &key {
                self.fetcher.register_secret(k);
            }
            let s = &entry.spec;
            let error =
                "Could not verify indexer capabilities. Check the HTTPS API endpoint and key.";
            let url =
                build_torznab_url(&s.url, "caps", key.as_ref()).map_err(|_| error.to_owned())?;
            let xml = match self.fetcher.fetch_feed(&s.name, &url).await {
                Ok(xml) => xml,
                Err(err) => {
                    tracing::warn!(
                        indexer = %s.name,
                        error = %self.fetcher.redact_str(&err.to_string()),
                        "indexer caps fetch failed"
                    );
                    return Err(error.into());
                }
            };
            if let Some((code, desc)) = parse_torznab_error(&xml) {
                tracing::warn!(
                    indexer = %s.name,
                    code = %code,
                    description = %self.fetcher.redact_str(&desc),
                    "indexer returned API error for caps"
                );
                return Err(self.format_torznab_error(
                    "Indexer rejected the capabilities request",
                    &code,
                    &desc,
                ));
            }
            let caps = parse_torznab_caps(&xml).map_err(|_| error.to_owned())?;
            if !caps.search_available {
                return Err(error.into());
            }
            _reply.categories = caps
                .categories
                .into_iter()
                .take(150)
                .map(|c| (c.id, c.name))
                .collect();
            let url =
                build_torznab_url(&s.url, "search", key.as_ref()).map_err(|_| error.to_owned())?;
            let xml = match self
                .fetcher
                .fetch_feed(&s.name, &format!("{url}&limit=1"))
                .await
            {
                Ok(xml) => xml,
                Err(err) => {
                    tracing::warn!(
                        indexer = %s.name,
                        error = %self.fetcher.redact_str(&err.to_string()),
                        "indexer search test fetch failed"
                    );
                    return Err(error.into());
                }
            };
            if let Some((code, desc)) = parse_torznab_error(&xml) {
                tracing::warn!(
                    indexer = %s.name,
                    code = %code,
                    description = %self.fetcher.redact_str(&desc),
                    "indexer returned API error during connection test"
                );
                return Err(self.format_torznab_error("Indexer rejected the search", &code, &desc));
            }
            if !xml.windows(4).any(|v| v == b"<rss") {
                let preview = self.sanitize_text(&String::from_utf8_lossy(&xml), 200);
                tracing::warn!(
                    indexer = %s.name,
                    bytes = xml.len(),
                    preview = %preview,
                    "indexer search test returned non-RSS response"
                );
                return Err(
                    "Indexer returned a non-RSS response. Check the API key, endpoint URL, and account limits."
                        .into(),
                );
            }
            if let Err(parse_err) = crate::feeds::parse_feed_bytes(&s.name, &xml) {
                let preview = self.sanitize_text(&String::from_utf8_lossy(&xml), 200);
                let redacted_err = self.sanitize_text(&parse_err.to_string(), 200);
                tracing::warn!(
                    indexer = %s.name,
                    error = %redacted_err,
                    preview = %preview,
                    "indexer search test returned unparseable RSS"
                );
                return Err(format!("Indexer returned invalid RSS XML: {redacted_err}"));
            }
            Ok(())
        }
        #[cfg(not(feature = "torznab"))]
        Err("Indexer support is disabled in this daemon.".into())
    }

    #[cfg(feature = "torznab")]
    fn sanitize_text(&self, raw: &str, max_chars: usize) -> String {
        let redacted = self.fetcher.redact_str(raw);
        let normalized: String = redacted
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        normalized.chars().take(max_chars).collect()
    }

    #[cfg(feature = "torznab")]
    fn format_torznab_error(&self, prefix: &str, code: &str, desc: &str) -> String {
        let code = self.sanitize_text(code, 32);
        let desc = self.sanitize_text(desc, 200);
        match (code.is_empty(), desc.is_empty()) {
            (false, false) => format!("{prefix} (error {code}: {desc})."),
            (true, false) => format!("{prefix} ({desc})."),
            (false, true) => format!("{prefix} (error {code})."),
            (true, true) => format!("{prefix}. Check the API key and account limits."),
        }
    }
}

#[cfg(all(test, feature = "sabnzbd"))]
#[tokio::test]
async fn connection_sab_lifecycle() -> Result<()> {
    use crate::daemon::AppContext;
    use axum::{Json, Router, extract::Query, routing::get};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/sab", listener.local_addr()?);
    let server = Router::new().route(
        "/sab/api",
        get(|Query(query): Query<BTreeMap<String, String>>| async move {
            Json(
                if query["apikey"] == "test-private-key" && query["mode"] == "queue" {
                    serde_json::json!({"queue":{"slots":[]}})
                } else {
                    serde_json::json!({"error":"Bad key"})
                },
            )
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
    let dir = tempfile::tempdir()?;
    let mut cfg = Config::default();
    cfg.app.data_dir = dir.path().to_owned();
    let ctx = AppContext::initialize(cfg.clone()).await?;
    let mut spec = Spec {
        name: "SABnzbd".into(),
        kind: "sabnzbd".into(),
        url,
        username: String::new(),
        category: "movies".into(),
        priority: 10,
        interval: 30,
        import_options: Default::default(),
        enabled: true,
    };
    let save = |spec: &Spec, key: &str, editing| Request::Save {
        spec: spec.clone(),
        key: key.into(),
        editing,
    };
    assert!(
        !ctx.api
            .connections(save(&spec, "wrong", false))
            .await
            .success
    );
    assert!(
        ctx.api
            .connections(Request::Test {
                spec: spec.clone(),
                key: "test-private-key".into(),
                editing: false
            })
            .await
            .success
    );
    assert!(!ctx.api.connection_path().exists());
    assert!(
        ctx.api
            .connections(save(&spec, "test-private-key", false))
            .await
            .success
    );
    assert_eq!(
        ctx.api.connection_path().metadata()?.permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(ctx.api.readers().len(), 1);
    assert!(
        matches!(ctx.api.search(search::Request::Options).await?,search::Reply::Options{clients,..} if clients==["sabnzbd"])
    );
    let reply = ctx.api.connections(Request::List).await;
    assert!(!serde_json::to_string(&reply)?.contains("test-private-key"));
    assert!(!ctx.api.connections(save(&spec, "bad", true)).await.success);
    let mut changed = spec.clone();
    changed.url.push_str("/new");
    assert!(!ctx.api.connections(save(&changed, "", true)).await.success);
    drop(ctx);
    let ctx = AppContext::initialize(cfg).await?;
    assert!(ctx.api.readers()[0].queue().await?.is_empty());
    spec.enabled = false;
    assert!(ctx.api.connections(save(&spec, "", true)).await.success);
    assert!(ctx.api.readers().is_empty());
    assert!(
        ctx.api
            .connections(Request::Remove { name: spec.name })
            .await
            .success
    );
    assert!(ctx.api.connections(Request::List).await.managed.is_empty());
    task.abort();
    Ok(())
}

#[cfg(all(test, feature = "qbittorrent"))]
#[tokio::test]
async fn connection_qbit_lifecycle() -> Result<()> {
    use crate::daemon::AppContext;
    use axum::{Json, Router, routing::{get, post}};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let server = Router::new()
        .route(
            "/api/v2/auth/login",
            post(|body: String| async move {
                if body.contains("username=admin")
                    && (body.contains("password=qbit-secret")
                        || body.contains("password=qbit+secret+phrase"))
                {
                    "Ok."
                } else {
                    "Fails."
                }
            }),
        )
        .route(
            "/api/v2/torrents/info",
            get(|| async { Json(serde_json::json!([])) }),
        );
    let task = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
    let dir = tempfile::tempdir()?;
    let mut cfg = Config::default();
    cfg.app.data_dir = dir.path().to_owned();
    let ctx = AppContext::initialize(cfg.clone()).await?;
    let mut spec = Spec {
        name: "qBittorrent".into(),
        kind: "qbittorrent".into(),
        url,
        username: "admin".into(),
        category: String::new(),
        priority: 10,
        interval: 30,
        import_options: Default::default(),
        enabled: true,
    };
    let save = |spec: &Spec, key: &str, editing| Request::Save {
        spec: spec.clone(),
        key: key.into(),
        editing,
    };
    assert!(
        !ctx.api
            .connections(save(&spec, "wrong", false))
            .await
            .success
    );
    assert!(
        ctx.api
            .connections(Request::Test {
                spec: spec.clone(),
                key: "qbit secret phrase".into(),
                editing: false
            })
            .await
            .success
    );
    assert!(
        ctx.api
            .connections(Request::Test {
                spec: spec.clone(),
                key: "qbit-secret".into(),
                editing: false
            })
            .await
            .success
    );
    assert!(
        ctx.api
            .connections(save(&spec, "qbit-secret", false))
            .await
            .success
    );
    assert_eq!(ctx.api.readers().len(), 1);
    assert_eq!(ctx.api.readers()[0].client_type(), "qbittorrent");
    let reply = ctx.api.connections(Request::List).await;
    assert!(!serde_json::to_string(&reply)?.contains("qbit-secret"));
    // Changing username requires re-entering the password.
    let mut renamed_user = spec.clone();
    renamed_user.username = "other".into();
    assert!(
        !ctx.api
            .connections(save(&renamed_user, "", true))
            .await
            .success
    );
    drop(ctx);
    let ctx = AppContext::initialize(cfg).await?;
    assert_eq!(ctx.api.readers().len(), 1);
    assert!(ctx.api.readers()[0].queue().await?.is_empty());
    spec.enabled = false;
    assert!(ctx.api.connections(save(&spec, "", true)).await.success);
    assert!(ctx.api.readers().is_empty());
    assert!(
        ctx.api
            .connections(Request::Remove { name: spec.name })
            .await
            .success
    );
    task.abort();
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn connection_rss_validation_and_persistence() -> Result<()> {
    use crate::daemon::AppContext;
    let dir = tempfile::tempdir()?;
    let mut cfg = Config::default();
    cfg.app.data_dir = dir.path().to_owned();
    let ctx = AppContext::initialize(cfg.clone()).await?;
    let mut spec = Spec {
        name: "My RSS".into(),
        kind: "rss".into(),
        url: "http://example.org/rss".into(),
        username: String::new(),
        category: String::new(),
        priority: 10,
        interval: 600,
        import_options: Default::default(),
        enabled: false,
    };
    // Non-HTTPS RSS feed must be rejected.
    assert!(
        !ctx.api
            .connections(Request::Save {
                spec: spec.clone(),
                key: String::new(),
                editing: false
            })
            .await
            .success
    );
    spec.url = "https://example.org/rss".into();
    assert!(
        ctx.api
            .connections(Request::Save {
                spec: spec.clone(),
                key: String::new(),
                editing: false
            })
            .await
            .success
    );
    assert!(ctx.api.feed_sources().is_empty());
    assert_eq!(ctx.api.connections(Request::List).await.managed.len(), 1);
    assert!(
        ctx.api
            .connections(Request::Remove { name: spec.name })
            .await
            .success
    );
    assert!(ctx.api.connections(Request::List).await.managed.is_empty());
    Ok(())
}
