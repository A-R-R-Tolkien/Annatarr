use annatarr_plugin_sdk::discovery::*;
use serde_json::Value;

struct Tmdb;
const FEEDS: &[(&str, &str, &str)] = &[
    ("trending", "Trending this week", "trending/movie/week"),
    ("popular", "Popular movies", "movie/popular"),
    ("top-rated", "Top rated", "movie/top_rated"),
    ("upcoming", "Coming soon", "movie/upcoming"),
];

impl Guest for Tmdb {
    fn list_feeds() -> Vec<Feed> {
        FEEDS
            .iter()
            .map(|&(id, title, _)| Feed {
                id: id.into(),
                title: title.into(),
                media_type: "movie".into(),
            })
            .collect()
    }
    fn discover(
        feed_id: String,
        number: u32,
        responses: Vec<HttpResponse>,
        _: Vec<u8>,
    ) -> DiscoveryStep {
        let Some((_, _, path)) = FEEDS
            .iter()
            .find(|f| f.0 == feed_id && (1..=500).contains(&number))
        else {
            return DiscoveryStep::Failed("Invalid feed or page".into());
        };
        let Some(response) = responses.first() else {
            return DiscoveryStep::Need(NeedMore {
                state: vec![],
                requests: vec![HttpRequest {
                    id: 1,
                    url: format!("https://api.themoviedb.org/3/{path}?page={number}"),
                    headers: vec![],
                    credential: Some("tmdb".into()),
                }],
            });
        };
        let parsed = serde_json::from_slice::<Value>(&response.body).ok();
        let Some(data) = parsed.filter(|d| {
            response.status == 200 && response.error.is_none() && d["results"].is_array()
        }) else {
            return DiscoveryStep::Failed("TMDB unavailable".into());
        };
        let items = data["results"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["adult"] != true)
            .filter_map(|m| {
                let id = m["id"].as_u64().filter(|id| *id > 0)?;
                Some(Recommendation {
                    title: m["title"].as_str()?.into(),
                    year: m["release_date"]
                        .as_str()
                        .and_then(|s| s.get(..4))
                        .and_then(|y| y.parse().ok()),
                    overview: m["overview"]
                        .as_str()
                        .unwrap_or_default()
                        .chars()
                        .take(400)
                        .collect(),
                    poster: m["poster_path"]
                        .as_str()
                        .map(|p| format!("https://image.tmdb.org/t/p/w342{p}")),
                    external_ids: vec![("tmdb_id".into(), id.to_string())],
                })
            })
            .take(50)
            .collect();
        let next_page = (u64::from(number)
            < data["total_pages"].as_u64().unwrap_or_default().min(500))
        .then_some(number + 1);
        DiscoveryStep::Done(Page { items, next_page })
    }
}
#[cfg(target_arch = "wasm32")]
export_discovery!(Tmdb);
