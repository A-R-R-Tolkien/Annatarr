//! Downloader components are pure protocol translators. Only the host can send
//! requests. Pin each client's routes before attaching credentials or payloads.
use super::{ClientItem, ClientItemState};
use anyhow::{Context, Result, ensure};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use wasmtime::{
    Config, Engine, Store, StoreLimits, StoreLimitsBuilder,
    component::{Component, Linker, ResourceTable},
};
use wasmtime_wasi::{WasiCtx, WasiCtxView, WasiView};

wasmtime::component::bindgen!({
    path: "../../wit/downloader",
    world: "downloader",
});

struct Sandbox {
    wasi: WasiCtx,
    table: ResourceTable,
    limits: StoreLimits,
}

impl WasiView for Sandbox {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Plugin {
    name: &'static str,
    cache: &'static Mutex<Option<(PathBuf, Arc<Runtime>)>>,
}

macro_rules! plugin {
    ($name:literal) => {{
        static CACHE: Mutex<Option<(PathBuf, Arc<Runtime>)>> = Mutex::new(None);
        Plugin {
            name: $name,
            cache: &CACHE,
        }
    }};
}
#[cfg(feature = "qbittorrent")]
pub(super) const QBIT: Plugin = plugin!("qbittorrent");
#[cfg(feature = "sabnzbd")]
pub(super) const SAB: Plugin = plugin!("sabnzbd");

struct Runtime {
    engine: Engine,
    pre: DownloaderPre<Sandbox>,
}

impl Runtime {
    fn load(path: &Path) -> Result<Self> {
        let mut config = Config::new();
        config.consume_fuel(true).wasm_component_model(true);
        let engine = Engine::new(&config).map_err(wasm_error)?;
        let bytes = std::fs::read(path)
            .with_context(|| format!("reading downloader component '{}'", path.display()))?;
        let component = Component::from_binary(&engine, &bytes).map_err(wasm_error)?;
        let mut linker = Linker::new(&engine);
        wasmtime_wasi::p2::add_to_linker_sync(&mut linker).map_err(wasm_error)?;
        let pre = DownloaderPre::new(linker.instantiate_pre(&component).map_err(wasm_error)?)
            .map_err(wasm_error)?;
        Ok(Self { engine, pre })
    }
}

fn wasm_error(e: wasmtime::Error) -> anyhow::Error {
    anyhow::anyhow!("downloader component: {e:#}")
}

impl Plugin {
    fn resolve_path(self, plugins_dir: Option<&Path>) -> Result<PathBuf> {
        let env_var = format!("ANNATARR_{}_WASM", self.name.to_uppercase());
        if let Some(override_path) = std::env::var_os(&env_var) {
            return Ok(PathBuf::from(override_path));
        }
        let rel = format!("{}/{}.wasm", self.name, self.name);
        let mut candidates = Vec::new();
        if let Some(dir) = plugins_dir {
            candidates.push(dir.join(&rel));
        }
        candidates.push(PathBuf::from("data/plugins").join(&rel));
        candidates.push(PathBuf::from("plugins").join(&rel));
        #[cfg(test)]
        candidates.push(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins").join(&rel));

        for candidate in &candidates {
            if candidate.is_file() {
                return Ok(candidate.clone());
            }
        }
        let searched = candidates
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        anyhow::bail!(
            "missing {} downloader component (searched: {searched}). Run `just build-plugins` or set {env_var}.",
            self.name
        );
    }

    fn runtime(self, path: &Path) -> Result<Arc<Runtime>> {
        if let Some((cached_path, rt)) = self
            .cache
            .lock()
            .map_err(|_| anyhow::anyhow!("downloader component cache poisoned"))?
            .as_ref()
            && cached_path == path
        {
            return Ok(Arc::clone(rt));
        }
        let loaded = Arc::new(Runtime::load(path)?);
        let mut guard = self
            .cache
            .lock()
            .map_err(|_| anyhow::anyhow!("downloader component cache poisoned"))?;
        *guard = Some((path.to_path_buf(), Arc::clone(&loaded)));
        Ok(loaded)
    }

    async fn call<T: Send + 'static>(
        self,
        plugins_dir: Option<&Path>,
        f: impl FnOnce(Downloader, &mut Store<Sandbox>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let plugins_dir = plugins_dir.map(Path::to_path_buf);
        tokio::task::spawn_blocking(move || {
            let path = self.resolve_path(plugins_dir.as_deref())?;
            let runtime = self.runtime(&path)?;
            let mut store = Store::new(
                &runtime.engine,
                Sandbox {
                    wasi: WasiCtx::builder().build(),
                    table: ResourceTable::new(),
                    limits: StoreLimitsBuilder::new()
                        .memory_size(64 << 20)
                        .memories(4)
                        .tables(8)
                        .build(),
                },
            );
            store.limiter(|s| &mut s.limits);
            store.set_fuel(200_000_000).map_err(wasm_error)?;
            let instance = runtime.pre.instantiate(&mut store).map_err(wasm_error)?;
            f(instance, &mut store)
        })
        .await?
    }

    pub(super) async fn plan(self, plugins_dir: Option<&Path>, action: Operation) -> Result<Request> {
        let request = self
            .call(plugins_dir, move |guest, s| {
                guest
                    .call_plan(s, action)
                    .map_err(wasm_error)?
                    .context("unsupported downloader operation")
            })
            .await?;
        validate(self.name, action, &request)?;
        Ok(request)
    }

    pub(super) async fn items(
        self,
        plugins_dir: Option<&Path>,
        action: Operation,
        body: String,
    ) -> Result<Vec<ClientItem>> {
        self.call(plugins_dir, move |guest, s| {
            let items = guest
                .call_items(s, action, &body)
                .map_err(wasm_error)?
                .map_err(anyhow::Error::msg)?;
            items
                .into_iter()
                .map(|item| {
                    ensure!(
                        item.progress.is_finite() && !item.id.trim().is_empty(),
                        "invalid downloader item"
                    );
                    Ok(ClientItem {
                        client_type: self.name.into(),
                        client_ref: item.id,
                        title: item.title,
                        content_path: item.content_path.map(Into::into),
                        progress: item.progress.clamp(0., 1.),
                        state: match item.status {
                            State::Queued => ClientItemState::Queued,
                            State::Downloading => ClientItemState::Downloading,
                            State::Paused => ClientItemState::Paused,
                            State::Completed => ClientItemState::Completed,
                            State::Failed => ClientItemState::Failed,
                        },
                    })
                })
                .collect()
        })
        .await
    }

    pub(super) async fn receipt(self, plugins_dir: Option<&Path>, body: String) -> Result<Option<String>> {
        self.call(plugins_dir, move |guest, s| {
            guest
                .call_receipt(s, &body)
                .map_err(wasm_error)?
                .map_err(anyhow::Error::msg)
        })
        .await
    }
}

fn validate(name: &str, action: Operation, r: &Request) -> Result<()> {
    use Operation::*;
    let expected = match (name, action) {
        ("qbittorrent", Queue | History) => ("/api/v2/torrents/info", None, None, None),
        ("qbittorrent", Magnet) => ("/api/v2/torrents/add", None, Some("urls"), None),
        ("qbittorrent", Torrent) => ("/api/v2/torrents/add", None, Some("torrents"), None),
        ("sabnzbd", Queue) => ("/api", Some("queue"), None, None),
        ("sabnzbd", History) => ("/api", Some("history"), None, None),
        ("sabnzbd", Nzb) => ("/api", Some("addfile"), Some("nzbfile"), Some("cat")),
        _ => anyhow::bail!("unsupported {name} operation"),
    };
    ensure!(
        (
            r.path.as_str(),
            r.mode.as_deref(),
            r.payload_field.as_deref(),
            r.category_field.as_deref()
        ) == expected,
        "unauthorized {name} request"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use Operation::*;

    #[cfg(feature = "qbittorrent")]
    #[tokio::test]
    async fn qbit_component() -> Result<()> {
        for op in [Queue, History, Magnet, Torrent] {
            QBIT.plan(None, op).await?;
        }
        assert!(QBIT.plan(None, Nzb).await.is_err());
        let mut request = QBIT.plan(None, Magnet).await?;
        assert!(validate("qbittorrent", Queue, &request).is_err());
        request.path = "https://example.org".into();
        assert!(validate("qbittorrent", Magnet, &request).is_err());
        let body = r#"[{"hash":"AB","name":"one","state":"pausedDL","progress":0.5},{"hash":"CD","name":"two","state":"stalledUP","content_path":"/data/two","progress":1},{"hash":"EF","name":"three","state":"missingFiles"}]"#;
        let queue = QBIT.items(None, Queue, body.into()).await?;
        assert_eq!(queue.len(), 2);
        assert_eq!(queue[0].client_ref, "ab");
        assert_eq!(queue[0].state, ClientItemState::Paused);
        let history = QBIT.items(None, History, body.into()).await?;
        assert_eq!(history.len(), 2);
        assert_eq!(
            history[0].content_path.as_deref(),
            Some(std::path::Path::new("/data/two"))
        );
        assert_eq!(history[1].state, ClientItemState::Failed);
        assert!(QBIT.receipt(None, "Fails.".into()).await.is_err());
        assert_eq!(QBIT.receipt(None, "Ok.".into()).await?, None);
        Ok(())
    }

    #[cfg(feature = "sabnzbd")]
    #[tokio::test]
    async fn sab_component() -> Result<()> {
        for op in [Queue, History, Nzb] {
            SAB.plan(None, op).await?;
        }
        assert!(SAB.plan(None, Magnet).await.is_err());
        let mut request = SAB.plan(None, Queue).await?;
        request.mode = Some("addfile".into());
        assert!(validate("sabnzbd", Queue, &request).is_err());
        let queue=SAB.items(None, Queue,r#"{"queue":{"slots":[{"nzo_id":"a","filename":"one","percentage":"25","status":"Queued"}]}}"#.into()).await?;
        assert_eq!(queue[0].progress, 0.25);
        assert_eq!(queue[0].state, ClientItemState::Queued);
        let history=SAB.items(None, History,r#"{"history":{"slots":[{"nzo_id":"b","name":"two","storage":"/data/two","status":"Completed"}]}}"#.into()).await?;
        assert_eq!(history[0].state, ClientItemState::Completed);
        assert_eq!(
            history[0].content_path.as_deref(),
            Some(std::path::Path::new("/data/two"))
        );
        assert!(SAB.items(None, Queue, "invalid".into()).await.is_err());
        assert!(SAB.receipt(None, r#"{"status":true}"#.into()).await.is_err());
        assert!(
            SAB.receipt(None, r#"{"status":false,"error":"rejected"}"#.into())
                .await
                .is_err()
        );
        assert_eq!(
            SAB.receipt(None, r#"{"status":true,"nzo_ids":["123"]}"#.into())
                .await?
                .as_deref(),
            Some("123")
        );
        Ok(())
    }
}

#[cfg(all(test, feature = "qbittorrent", feature = "sabnzbd"))]
#[tokio::test]
async fn submit_through_components() -> Result<()> {
    use super::{Downloader as _, qbittorrent::QbittorrentClient, sabnzbd::SabnzbdClient};
    use crate::{http::GrabPayload, secrets::SecretString};
    use axum::{Router, extract::Query, routing::post};
    use std::collections::HashMap;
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
        )
        .route(
            "/sab/api",
            post(
                |Query(params): Query<HashMap<String, String>>, body: String| async move {
                    if params["apikey"] == "secret"
                        && params["mode"] == "addfile"
                        && body.contains("name=\"nzbfile\"")
                        && body.contains("<nzb/>")
                        && body.contains("name=\"cat\"\r\n\r\nmovies")
                    {
                        r#"{"status":true,"nzo_ids":["job"]}"#
                    } else {
                        r#"{"status":false}"#
                    }
                },
            ),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let task = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
    let qbit = QbittorrentClient::new(base.clone(), "admin".into(), SecretString::new("pw"))?;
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
    let sab = SabnzbdClient::new(format!("{base}/sab/api"), SecretString::new("secret"))?
        .with_category(Some("movies".into()));
    let job = sab
        .add(GrabPayload::Nzb {
            filename: "foo.nzb".into(),
            bytes: b"<nzb/>".to_vec(),
        })
        .await?;
    assert_eq!(job.reference, "job");
    task.abort();
    Ok(())
}
