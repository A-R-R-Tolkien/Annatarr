//! Native request provider. Only the daemon holds the Seerr credential.
use reqwest::{Client, Url, header::HeaderValue};
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum Request {
    Pending { page: u32 },
    Decide { id: u64, decision: Decision },
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Decision {
    Approve,
    Decline,
}

#[derive(Serialize, Deserialize)]
pub struct Item {
    pub id: u64,
    pub title: String,
    pub requester: String,
    pub tv: bool,
    pub seasons: Vec<u64>,
    pub uhd: bool,
}

#[derive(Serialize, Deserialize)]
pub enum Reply {
    Pending { items: Vec<Item>, more: bool },
    Updated,
    Disabled,
    Unauthorized,
    Conflict,
    Unavailable,
}

#[derive(Clone)]
pub(crate) struct Plugin {
    base: Url,
    key: HeaderValue,
    client: Client,
}

impl Plugin {
    pub(crate) fn from_env() -> anyhow::Result<Option<Self>> {
        match (
            std::env::var_os("ANNATARR_SEERR_URL"),
            std::env::var_os("ANNATARR_SEERR_API_KEY"),
        ) {
            (None, None) => Ok(None),
            (Some(url), Some(key)) => Self::new(
                url.to_str().unwrap_or_default(),
                key.to_str().unwrap_or_default(),
            )
            .map(Some),
            _ => anyhow::bail!("Set both ANNATARR_SEERR_URL and ANNATARR_SEERR_API_KEY"),
        }
    }

    fn new(url: &str, key: &str) -> anyhow::Result<Self> {
        let mut base = Url::parse(url)?;
        anyhow::ensure!(
            matches!(base.scheme(), "http" | "https")
                && base.has_host()
                && base.username().is_empty()
                && base.password().is_none()
                && base.query().is_none()
                && base.fragment().is_none(),
            "Invalid Seerr base URL"
        );
        base.path_segments_mut()
            .map_err(|_| anyhow::anyhow!("Invalid Seerr URL"))?
            .pop_if_empty()
            .extend(["api", "v1", ""]);
        anyhow::ensure!(!key.trim().is_empty(), "Missing Seerr API key");
        let mut key = HeaderValue::from_str(key.trim())?;
        key.set_sensitive(true);
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(Duration::from_secs(8))
            .build()?;
        Ok(Self { base, key, client })
    }

    async fn fetch(&self, path: &str, write: bool) -> Result<serde_json::Value, Reply> {
        let url = self.base.join(path).map_err(|_| Reply::Unavailable)?;
        let request = if write {
            self.client.post(url).json(&serde_json::json!({}))
        } else {
            self.client.get(url)
        };
        let mut response = request
            .header("X-Api-Key", self.key.clone())
            .send()
            .await
            .map_err(|_| Reply::Unavailable)?;
        match response.status().as_u16() {
            200..=299 => {}
            401 | 403 => return Err(Reply::Unauthorized),
            400 | 404 | 409 if write => return Err(Reply::Conflict),
            _ => return Err(Reply::Unavailable),
        }
        if write {
            return Ok(serde_json::Value::Null);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| Reply::Unavailable)? {
            if bytes.len() + chunk.len() > 2_000_000 {
                return Err(Reply::Unavailable);
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes).map_err(|_| Reply::Unavailable)
    }

    pub(crate) async fn run(&self, request: Request) -> Reply {
        match request {
            Request::Decide { id, decision } => {
                let action = match decision {
                    Decision::Approve => "approve",
                    Decision::Decline => "decline",
                };
                self.fetch(&format!("request/{id}/{action}"), true)
                    .await
                    .map(|_| Reply::Updated)
                    .unwrap_or_else(|e| e)
            }
            Request::Pending { page } => self.pending(page).await.unwrap_or_else(|e| e),
        }
    }

    async fn pending(&self, page: u32) -> Result<Reply, Reply> {
        let skip = u64::from(page) * 10;
        let data = self
            .fetch(
                &format!("request?filter=pending&take=10&skip={skip}"),
                false,
            )
            .await?;
        let rows = data["results"].as_array().ok_or(Reply::Unavailable)?;
        let mut jobs = tokio::task::JoinSet::new();
        let mut items = Vec::new();
        for row in rows.iter().take(10) {
            if row["status"].as_u64() != Some(1) {
                continue;
            }
            let id = row["id"].as_u64().ok_or(Reply::Unavailable)?;
            let kind = match row["type"].as_str() {
                Some("movie") => "movie",
                Some("tv") => "tv",
                _ => return Err(Reply::Unavailable),
            };
            let media = row["media"]["tmdbId"].as_u64().ok_or(Reply::Unavailable)?;
            let user = &row["requestedBy"];
            let requester = user["displayName"]
                .as_str()
                .or_else(|| user["username"].as_str())
                .unwrap_or("Unknown user")
                .to_owned();
            let seasons = row["seasons"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|s| s["seasonNumber"].as_u64())
                .collect();
            let index = items.len();
            items.push(Item {
                id,
                title: format!("TMDB #{media}"),
                tv: kind == "tv",
                requester,
                seasons,
                uhd: row["is4k"].as_bool().unwrap_or(false),
            });
            let plugin = self.clone();
            jobs.spawn(async move {
                let details = plugin.fetch(&format!("{kind}/{media}"), false).await.ok()?;
                let title = details[if kind == "tv" { "name" } else { "title" }].as_str()?;
                let date = details[if kind == "tv" {
                    "firstAirDate"
                } else {
                    "releaseDate"
                }]
                .as_str()
                .and_then(|s| s.get(..4));
                Some((
                    index,
                    date.map_or_else(|| title.to_owned(), |year| format!("{title} ({year})")),
                ))
            });
        }
        while let Some(result) = jobs.join_next().await {
            if let Ok(Some((index, title))) = result {
                items[index].title = title;
            }
        }
        Ok(Reply::Pending {
            items,
            more: data["pageInfo"]["results"]
                .as_u64()
                .is_some_and(|n| n > skip + 10),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json, Router,
        http::{HeaderMap, StatusCode},
        routing::{get, post},
    };
    use serde_json::json;

    #[tokio::test]
    async fn seerr_pending_and_decisions() {
        let app=Router::new()
            .route("/seerr/api/v1/request",get(|headers:HeaderMap,axum::extract::RawQuery(query):axum::extract::RawQuery|async move{
                assert_eq!(headers["x-api-key"],"test-key");
                assert_eq!(query.as_deref(),Some("filter=pending&take=10&skip=10"));
                Json(json!({"pageInfo":{"results":23},"results":[
                    {"id":5,"type":"tv","status":1,"requestedBy":{"displayName":"Alex"},"media":{"tmdbId":42},"is4k":true,"seasons":[{"seasonNumber":2}]},
                    {"id":6,"type":"movie","status":1,"media":{"tmdbId":11}},
                    {"id":7,"type":"movie","status":2}
                ]}))
            }))
            .route("/seerr/api/v1/tv/42",get(||async{Json(json!({"name":"Example","firstAirDate":"2022-01-01"}))}))
            .route("/seerr/api/v1/request/5/approve",post(|headers:HeaderMap|async move{
                assert_eq!(headers["x-api-key"],"test-key");
                StatusCode::OK
            }))
            .route("/seerr/api/v1/request/6/decline",post(||async{StatusCode::NO_CONTENT}))
            .route("/seerr/api/v1/request/8/approve",post(||async{StatusCode::FORBIDDEN}));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/seerr/", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let plugin = Plugin::new(&url, "test-key").unwrap();
        let Reply::Pending { items, more } = plugin.run(Request::Pending { page: 1 }).await else {
            panic!("no results")
        };
        assert!(more);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].title, "Example (2022)");
        assert_eq!(items[0].seasons, [2]);
        assert!(items[0].uhd);
        assert_eq!(items[1].title, "TMDB #11");
        for (id, decision) in [(5, Decision::Approve), (6, Decision::Decline)] {
            assert!(matches!(
                plugin.run(Request::Decide { id, decision }).await,
                Reply::Updated
            ));
        }
        assert!(matches!(
            plugin
                .run(Request::Decide {
                    id: 7,
                    decision: Decision::Approve
                })
                .await,
            Reply::Conflict
        ));
        assert!(matches!(
            plugin
                .run(Request::Decide {
                    id: 8,
                    decision: Decision::Approve
                })
                .await,
            Reply::Unauthorized
        ));
        server.abort();
    }
}
