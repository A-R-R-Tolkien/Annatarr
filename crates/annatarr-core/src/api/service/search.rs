//! Manual search. Only the daemon sees indexer credentials and download URLs.
use super::*;
use crate::grab::GrabOutcome;
use std::collections::VecDeque;
use std::time::Instant;

#[derive(Serialize, Deserialize, Clone)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum Request {
    Options,
    Query {
        indexer: String,
        query: String,
        category: Option<u32>,
    },
    Grab {
        token: String,
        client: Option<String>,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Reply {
    Options {
        indexers: Vec<(String, String)>,
        clients: Vec<String>,
        dry_run: bool,
    },
    Results {
        items: Vec<Item>,
    },
    Grab {
        result: GrabOutcome,
    },
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Item {
    pub title: String,
    pub token: String,
    pub size: Option<u64>,
    pub published: Option<i64>,
    pub seeds: Option<u32>,
    pub leeches: Option<u32>,
    pub categories: Vec<String>,
    pub details: Option<String>,
}

pub(super) type Cache = VecDeque<(Instant, String, ReleaseRow)>;

impl ApiService {
    pub(super) async fn search_response(&self, body: &[u8]) -> ApiResponse {
        let Ok(request) = serde_json::from_slice(body) else {
            return ApiResponse::err(400, "Invalid search request");
        };
        match self.search(request).await {
            Ok(reply) => ApiResponse::json(200, &reply),
            Err(err) => {
                tracing::warn!(error = %err, "manual search request failed");
                ApiResponse::err(
                    400,
                    "Search or grab failed. Check indexer, client, or expired result.",
                )
            }
        }
    }

    pub async fn search(&self, request: Request) -> Result<Reply> {
        let clients: Vec<_> = self
            .readers()
            .iter()
            .map(|c| c.client_type().to_owned())
            .collect();
        match request {
            Request::Options => Ok(Reply::Options {
                indexers: self
                    .indexer_sources()
                    .iter()
                    .filter(|_| cfg!(feature = "torznab"))
                    .map(|(i, _)| (i.name.clone(), i.kind.clone()))
                    .collect(),
                clients,
                dry_run: self.grabber.is_dry_run(),
            }),
            #[cfg(not(feature = "torznab"))]
            Request::Query { .. } => bail!("Indexer support disabled"),
            #[cfg(feature = "torznab")]
            Request::Query {
                indexer,
                query,
                category,
            } => {
                anyhow::ensure!(
                    !query.trim().is_empty() && query.len() <= 256,
                    "Invalid query"
                );
                let sources = self.indexer_sources();
                let (idx, key) = sources
                    .iter()
                    .find(|(i, _)| i.name == indexer)
                    .context("Unknown indexer")?;
                let key = key.as_ref();
                let base = crate::feeds::torznab::build_torznab_url(&idx.url, "search", key)?;
                let mut url = url::Url::parse(&base)?;
                url.query_pairs_mut()
                    .append_pair("q", query.trim())
                    .append_pair("limit", "100");
                if let Some(id) = category {
                    let pairs: Vec<_> = url
                        .query_pairs()
                        .filter(|(k, _)| k != "cat")
                        .map(|(k, v)| (k.into_owned(), v.into_owned()))
                        .collect();
                    url.query_pairs_mut()
                        .clear()
                        .extend_pairs(pairs)
                        .append_pair("cat", &id.to_string());
                }
                let xml = self
                    .fetcher
                    .fetch_feed(&indexer, url.as_str())
                    .await
                    .map_err(|_| anyhow::anyhow!("Indexer request failed"))?;
                let results = parse(&xml, idx, key)?;
                tracing::debug!(
                    indexer = %indexer,
                    query = %query.trim(),
                    category = ?category,
                    results = results.len(),
                    "completed manual indexer search"
                );
                let mut cache = self.search_cache.lock().unwrap();
                let mut items = Vec::new();
                for (item, row) in results {
                    cache.push_back((Instant::now(), item.token.clone(), row));
                    items.push(item);
                }
                while cache.len() > 4096 {
                    cache.pop_front();
                }
                Ok(Reply::Results { items })
            }
            Request::Grab { token, client } => {
                anyhow::ensure!(
                    client.as_ref().is_none_or(|c| clients.contains(c)),
                    "Unknown client"
                );
                let row = self
                    .search_cache
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|(at, id, _)| id == &token && at.elapsed().as_secs() < 900)
                    .map(|(_, _, row)| row.clone())
                    .context("Expired result")?;
                tracing::debug!(
                    indexer = %row.indexer,
                    title = %row.title,
                    client = ?client,
                    "dispatching manual search grab"
                );
                Ok(Reply::Grab {
                    result: self
                        .grabber
                        .dispatch_manual(&row, client.as_deref())
                        .await?,
                })
            }
        }
    }
}

#[cfg(feature = "torznab")]
fn parse(
    xml: &[u8],
    idx: &crate::config::IndexerConfig,
    key: Option<&SecretString>,
) -> Result<Vec<(Item, ReleaseRow)>> {
    #[derive(Deserialize)]
    struct Rss {
        channel: Channel,
    }
    #[derive(Deserialize)]
    struct Channel {
        #[serde(default, rename = "item")]
        items: Vec<Entry>,
    }
    #[derive(Deserialize, Default)]
    #[serde(default)]
    struct Entry {
        title: String,
        link: String,
        comments: String,
        enclosure: Option<Enclosure>,
        #[serde(rename = "pubDate")]
        date: String,
        size: String,
        #[serde(rename = "attr")]
        attrs: Vec<Attr>,
    }
    #[derive(Deserialize)]
    struct Enclosure {
        #[serde(rename = "@url")]
        url: String,
        #[serde(rename = "@length")]
        length: Option<String>,
    }
    #[derive(Deserialize)]
    struct Attr {
        #[serde(rename = "@name")]
        name: String,
        #[serde(rename = "@value")]
        value: String,
    }
    let rss: Rss = quick_xml::de::from_reader(xml).context("Invalid indexer response")?;
    let origin = url::Url::parse(&idx.url)?.origin();
    let mut results = Vec::new();
    for e in rss.channel.items.into_iter().take(100) {
        let attr = |name: &str| {
            e.attrs
                .iter()
                .find(|a| a.name == name)
                .map(|a| a.value.as_str())
        };
        let link = e
            .enclosure
            .as_ref()
            .map(|c| c.url.as_str())
            .or_else(|| attr("magneturl"))
            .unwrap_or(&e.link)
            .trim();
        let sensitive = |s: &str| key.is_some_and(|k| s.contains(k.expose()));
        if !crate::feeds::is_allowed_release_link(link)
            || link.len() > 8192
            || e.title.trim().is_empty()
            || e.title.len() > 1024
            || sensitive(&e.title)
        {
            continue;
        }
        let size = attr("size")
            .and_then(|v| v.parse().ok())
            .or_else(|| e.size.parse().ok())
            .or_else(|| e.enclosure.as_ref()?.length.as_ref()?.parse().ok());
        let published = chrono::DateTime::parse_from_rfc2822(&e.date)
            .ok()
            .map(|d| d.timestamp());
        let details = [&e.comments, &e.link].into_iter().find_map(|s| {
            let url = url::Url::parse(s).ok()?;
            (s != link
                && s.len() < 2048
                && !sensitive(s)
                && url.origin() == origin
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none())
            .then(|| url.to_string())
        });
        let row = ReleaseRow {
            id: 0,
            indexer: idx.name.clone(),
            title: e.title.clone(),
            link: link.to_owned(),
            published: published.map(|p| p.to_string()).unwrap_or_default(),
            fetched_at: String::new(),
            raw_json: serde_json::json!({"size_bytes":size}).to_string(),
        };
        results.push((
            Item {
                token: hex::encode(rand::random::<[u8; 32]>()),
                title: e.title,
                size,
                published,
                details,
                seeds: attr("seeders").and_then(|v| v.parse().ok()),
                leeches: attr("leechers").and_then(|v| v.parse().ok()).or_else(|| {
                    let peers: u32 = attr("peers")?.parse().ok()?;
                    peers.checked_sub(attr("seeders")?.parse().ok()?)
                }),
                categories: e
                    .attrs
                    .iter()
                    .filter(|a| a.name == "category" && a.value.len() < 64)
                    .take(16)
                    .map(|a| a.value.clone())
                    .collect(),
            },
            row,
        ));
    }
    Ok(results)
}

#[cfg(all(test, feature = "torznab"))]
mod tests {
    use super::*;
    use crate::daemon::AppContext;

    #[tokio::test]
    async fn standalone_manual_search() -> Result<()> {
        let cfg = Config::from_toml_str(
            r#"
        [[indexers]]
        name="demo"
        url="https://example.com/api"
        "#,
        )?;
        let xml=include_str!("../../../../../tests/fixtures/torznab_search.xml")
            .replace("</item>",r#"<torznab:attr name="seeders" value="9"/><torznab:attr name="peers" value="13"/></item>"#);
        let (item, row) = parse(
            xml.as_bytes(),
            &cfg.indexers[0],
            Some(&SecretString::new("secret123")),
        )?
        .remove(0);
        assert_eq!(
            (item.seeds, item.leeches, item.size),
            (Some(9), Some(4), Some(52000000000))
        );
        assert!(!serde_json::to_string(&item)?.contains("secret123"));
        let db = Database::open_in_memory().await?;
        let ctx = AppContext::with_database(cfg, db.clone()).await?;
        assert!(ctx.api.schemas().is_empty());
        assert!(
            matches!(ctx.api.search(Request::Options).await?,Reply::Options{indexers,..} if indexers.len()==1)
        );
        let grab = Request::Grab {
            token: item.token.clone(),
            client: None,
        };
        assert!(ctx.api.search(grab.clone()).await.is_err());
        ctx.api
            .search_cache
            .lock()
            .unwrap()
            .push_back((Instant::now(), item.token, row.clone()));
        assert!(matches!(
            ctx.api.search(grab).await?,
            Reply::Grab {
                result: GrabOutcome::DryRunWouldGrab
            }
        ));
        assert!(db.list_grabs(10).await?.is_empty());
        assert!(db.list_releases(1).await?.is_empty());
        let first = Arc::new(crate::clients::MockClient::new("first"));
        let second = Arc::new(crate::clients::MockClient::new("second"));
        let grabber = Grabber::new(
            db.clone(),
            ctx.fetcher.clone(),
            vec![first.clone(), second.clone()],
            false,
        );
        let row = ReleaseRow {
            link: "magnet:?xt=urn:btih:0123456789012345678901234567890123456789".into(),
            ..row
        };
        let claim = || grabber.dispatch_manual(&row, Some("second"));
        let (a, b) = tokio::join!(claim(), claim());
        assert_ne!(
            matches!(a?, GrabOutcome::Grabbed { .. }),
            matches!(b?, GrabOutcome::Grabbed { .. })
        );
        assert!(first.submitted_payloads().is_empty());
        assert_eq!(second.submitted_payloads().len(), 1);
        let id = db.list_releases(1).await?[0].id;
        assert!(db.submission_blocked(id, 1).await?);
        assert!(ctx.api.list_grab_views().await?[0].media_title.is_none());
        Ok(())
    }
}
