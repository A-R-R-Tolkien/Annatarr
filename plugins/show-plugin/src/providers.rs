use super::*;
use crate::provider::{self, Stage};
use annatarr_plugin_sdk::{EnrichStageOutcome as Outcome, EnrichState, HttpResponse, Step};
use serde::Deserialize;

#[derive(Deserialize)]
struct Search {
    #[serde(alias = "tvdbId")]
    id: u64,
    #[serde(alias = "title")]
    name: String,
}
#[derive(Deserialize)]
struct Hit {
    show: Search,
}

#[derive(Deserialize)]
struct Episode {
    #[serde(alias = "seasonNumber")]
    season: u32,
    #[serde(alias = "episodeNumber")]
    number: Option<u32>,
    #[serde(alias = "title")]
    name: Option<String>,
    #[serde(alias = "airDate")]
    airdate: Option<String>,
}

#[derive(Deserialize)]
struct Network {
    name: String,
}
#[derive(Deserialize)]
struct Externals {
    thetvdb: Option<u64>,
}
#[derive(Deserialize)]
struct Embedded {
    episodes: Vec<Episode>,
}
#[derive(Deserialize)]
struct Maze {
    id: u64,
    summary: Option<String>,
    status: Option<String>,
    premiered: Option<String>,
    genres: Vec<String>,
    network: Option<Network>,
    #[serde(rename = "webChannel")]
    web_channel: Option<Network>,
    externals: Option<Externals>,
    _embedded: Embedded,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Skyhook {
    tvdb_id: u64,
    tmdb_id: Option<u64>,
    overview: Option<String>,
    status: Option<String>,
    first_aired: Option<String>,
    network: Option<String>,
    #[serde(default)]
    genres: Vec<String>,
    episodes: Vec<Episode>,
}

fn details(resps: &[HttpResponse], id: u64, maze: bool) -> Result<Outcome<Stage>, String> {
    let mut props = PropertyBuilder::new();
    let (summary, status, date, genres, network, episodes) = if maze {
        let show: Maze = provider::parse(resps)?;
        if show.id != id {
            return Err("Unexpected TVMaze ID".into());
        }
        props = props.text("tvmaze_id", id.to_string());
        if let Some(tvdb) = show.externals.and_then(|x| x.thetvdb) {
            props = props.text("tvdb_id", tvdb.to_string());
        }
        let summary = show.summary.map(|s| {
            regex_lite::Regex::new("<[^>]*>")
                .unwrap()
                .replace_all(&s, "")
                .into_owned()
        });
        (
            summary,
            show.status,
            show.premiered,
            show.genres,
            show.network.or(show.web_channel).map(|n| n.name),
            show._embedded.episodes,
        )
    } else {
        let show: Skyhook = provider::parse(resps)?;
        if show.tvdb_id != id {
            return Err("Unexpected TVDB ID".into());
        }
        props = props.text("tvdb_id", id.to_string());
        if let Some(tmdb) = show.tmdb_id.filter(|v| *v > 0) {
            props = props.text("tmdb_id", tmdb.to_string());
        }
        (
            show.overview,
            show.status,
            show.first_aired,
            show.genres,
            show.network,
            show.episodes,
        )
    };
    for (key, value) in [
        ("overview", summary),
        ("status", status),
        ("first_air_date", date),
        ("network", network),
    ] {
        if let Some(v) = value {
            props = props.text(key, v);
        }
    }
    let entries = episodes
        .into_iter()
        .filter_map(|e| Some(([e.season, e.number?], e.name, e.airdate)))
        .collect::<Vec<_>>();
    let batches = entries
        .chunks(100)
        .map(serde_json::to_string)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    Ok(Outcome::Done(
        props
            .text("genres", genres.join(", "))
            .strings("entity_metadata", batches)
            .build(),
    ))
}

pub(super) fn step(
    item: &MediaItem,
    state: Option<&[u8]>,
    responses: &[HttpResponse],
    source: &str,
) -> Step {
    let maze = source == "tvmaze";
    let base = provider::origin(
        source == "custom",
        if maze {
            "api.tvmaze.com"
        } else {
            "skyhook.sonarr.tv"
        },
    );
    EnrichState::run_stage(state, responses, |stage, resps| {
        let advance = || -> Result<Outcome<Stage>, String> {
            let id = match stage {
                None => match provider::saved_id(item, if maze { "tvmaze_id" } else { "tvdb_id" })?
                {
                    Some(id) => id,
                    None => {
                        let path = if maze {
                            "/search/shows?q="
                        } else {
                            "/v1/tvdb/search/en/?term="
                        };
                        return Ok(provider::lookup(
                            format!("{base}{path}{}", super::tmdb::encode(&item.title)),
                            Stage::Search,
                        ));
                    }
                },
                Some(Stage::Search) => {
                    let shows: Vec<Search> = if maze {
                        provider::parse::<Vec<Hit>>(resps)?
                            .into_iter()
                            .map(|h| h.show)
                            .collect()
                    } else {
                        provider::parse(resps)?
                    };
                    let name = normalize_title(&item.title);
                    provider::unique(
                        shows
                            .iter()
                            .filter(|s| normalize_title(&s.name) == name)
                            .map(|s| s.id),
                        if maze { "TVMaze" } else { "TVDB" },
                    )?
                }
                Some(Stage::Details(id)) => return details(resps, id, maze),
            };
            let url = if maze {
                format!("{base}/shows/{id}?embed=episodes")
            } else {
                format!("{base}/v1/tvdb/shows/en/{id}")
            };
            Ok(provider::lookup(url, Stage::Details(id)))
        };
        advance().unwrap_or_else(Outcome::Failed)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use annatarr_plugin_sdk::{EnrichReplayHarness, configure};

    #[test]
    fn maps_tvmaze_and_skyhook_episodes() {
        for source in ["tvmaze", "sonarr", "custom"] {
            configure(vec![("metadata_provider".into(), source.into())]);
            let item = MediaItem {
                id: 1,
                title: "A Show".into(),
                monitored: true,
                properties: vec![],
            };
            let (props,calls)=EnrichReplayHarness::run::<ShowPlugin,_>(&item,4,|r|{
                let body=if r.url.ends_with("/search/shows?q=A%20Show"){
                    r#"[{"show":{"id":5,"name":"A Show"}}]"#
                }else if r.url.ends_with("/shows/5?embed=episodes"){
                    r#"{"id":5,"genres":[],"summary":"<p>Test</p>","externals":{"thetvdb":4},"_embedded":{"episodes":[{"season":1,"number":2,"name":"Pilot","airdate":"2020-01-01"}]}}"#
                }else if r.url.ends_with("/v1/tvdb/search/en/?term=A%20Show"){
                    r#"[{"tvdbId":4,"title":"A Show"}]"#
                }else if r.url.ends_with("/v1/tvdb/shows/en/4"){
                    r#"{"tvdbId":4,"overview":"Test","episodes":[{"seasonNumber":1,"episodeNumber":2,"title":"Pilot","airDate":"2020-01-01"}]}"#
                }else{panic!("unexpected request")};
                HttpResponse{id:r.id,status:200,body:body.into(),error:None}
            }).unwrap();
            configure(vec![]);
            assert!(calls.iter().all(|r| r.request.credential.is_none()));
            assert_eq!(get_text(&props, "overview"), Some("Test"));
            assert_eq!(get_text(&props, "tvdb_id"), Some("4"));
            let batch = props.iter().find(|p| p.key == "entity_metadata").unwrap();
            let annatarr_plugin_sdk::PropValue::Strings(data) = &batch.value else {
                panic!()
            };
            assert_eq!(data[0], r#"[[[1,2],"Pilot","2020-01-01"]]"#);
        }
    }
}
