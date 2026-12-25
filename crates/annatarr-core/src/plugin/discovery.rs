//! Discovery protocol and bounded host-driven HTTP loop.
use super::*;
use crate::http::SafeHttpFetcher;

pub mod wire {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "discovery-plugin",
        additional_derives: [serde::Serialize, serde::Deserialize],
    });
}
pub mod filtered_wire {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "filtered-discovery-plugin",
        additional_derives: [serde::Serialize, serde::Deserialize],
    });
}
pub use wire::{DiscoveryStep, Feed, Page, Recommendation};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Source {
    pub plugin: String,
    pub feed: Feed,
}

pub fn valid_key(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 100
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

pub fn validate_feeds(feeds: &[Feed]) -> Result<()> {
    validate_feeds_inner(feeds, false)
}

pub fn validate_feeds_allow_empty(feeds: &[Feed]) -> Result<()> {
    validate_feeds_inner(feeds, true)
}

fn validate_feeds_inner(feeds: &[Feed], allow_empty: bool) -> Result<()> {
    let mut ids = BTreeSet::new();
    let min = usize::from(!allow_empty);
    anyhow::ensure!((min..=32).contains(&feeds.len()), "invalid feed count");
    for f in feeds {
        anyhow::ensure!(
            valid_key(&f.id)
                && ids.insert(&f.id)
                && valid_key(&f.media_type)
                && !f.title.trim().is_empty()
                && f.title.len() <= 128,
            "invalid discovery feed"
        );
    }
    Ok(())
}

fn validate_page(mut page: Page, number: u32) -> Result<Page> {
    anyhow::ensure!(
        page.items.len() <= 50 && page.next_page.is_none_or(|n| n > number && n <= 10000),
        "invalid discovery page"
    );
    let mut seen = BTreeSet::new();
    for item in &page.items {
        let mut keys = BTreeSet::new();
        anyhow::ensure!(
            !item.title.trim().is_empty()
                && item.title.len() <= 512
                && item.overview.len() <= 4096
                && item
                    .poster
                    .as_ref()
                    .is_none_or(|p| p.len() <= 1024 && p.starts_with("https://"))
                && (1..=8).contains(&item.external_ids.len())
                && item
                    .external_ids
                    .iter()
                    .all(|(k, v)| valid_key(k) && keys.insert(k) && valid_key(v)),
            "invalid recommendation"
        );
    }
    page.items.retain(|i| {
        if i.external_ids.iter().any(|id| seen.contains(id)) {
            return false;
        }
        seen.extend(i.external_ids.iter().cloned());
        true
    });
    Ok(page)
}

pub async fn fetch(
    runtime: &dyn PluginRuntime,
    fetcher: &SafeHttpFetcher,
    source: &Source,
    number: u32,
) -> Result<Page> {
    let name = &source.plugin;
    let generation = runtime
        .loaded_info(name)
        .context("provider unavailable")?
        .generation;
    let policy = runtime
        .discovery_policy(name)
        .context("provider unavailable")?;
    let mut state = vec![];
    let mut responses = vec![];
    for round in 0..policy.max_rounds.max(1) {
        match generation
            .run(runtime.discover(name, &source.feed.id, number, responses, state))
            .await?
        {
            DiscoveryStep::Done(page) => return validate_page(page, number),
            DiscoveryStep::Failed(_) => bail!("discovery failed"),
            DiscoveryStep::Need(n) => {
                anyhow::ensure!(
                    round + 1 < policy.max_rounds
                        && !n.requests.is_empty()
                        && n.requests.len() <= policy.max_requests_per_step,
                    "discovery exceeded grant"
                );
                let n = NeedMore {
                    state: n.state,
                    requests: n
                        .requests
                        .into_iter()
                        .map(|r| HttpRequest {
                            id: r.id,
                            method: HttpMethod::Get,
                            url: r.url,
                            headers: r.headers,
                            body: None,
                            credential: r.credential,
                            extra_credentials: Vec::new(),
                            session_bearer: None,
                            cookies: Vec::new(),
                        })
                        .collect(),
                };
                validate_requests(name, &n)?;
                responses = generation
                    .run(async { Ok(fetcher.execute_all(&policy, n.requests).await) })
                    .await?;
                state = n.state;
            }
        }
    }
    bail!("discovery exceeded rounds")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_and_deduplicates_recommendations() {
        let item = Recommendation {
            title: "One".into(),
            year: None,
            overview: String::new(),
            poster: None,
            external_ids: vec![("tmdb_id".into(), "12".into())],
        };
        let page = Page {
            items: vec![item.clone(), item],
            next_page: Some(2),
        };
        assert!(validate_page(page.clone(), 2).is_err());
        let mut page = validate_page(page, 1).unwrap();
        assert_eq!(page.items.len(), 1);
        page.items[0].external_ids.clear();
        assert!(validate_page(page, 1).is_err());
    }
}
