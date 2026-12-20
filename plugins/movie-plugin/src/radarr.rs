use super::*;
use crate::provider::{self, Stage};

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Movie {
    #[serde(rename = "TmdbId", alias = "tmdbId")]
    id: u64,
    #[serde(default, alias = "title")]
    title: String,
    #[serde(alias = "images")]
    images: Option<Vec<Image>>,
    #[serde(alias = "year")]
    year: Option<i64>,
    #[serde(alias = "imdbId")]
    imdb_id: Option<String>,
    #[serde(alias = "overview")]
    overview: Option<String>,
    #[serde(alias = "runtime")]
    runtime: Option<i64>,
    #[serde(alias = "inCinema", alias = "InCinemas", alias = "PremierDate")]
    in_cinema: Option<String>,
    #[serde(alias = "premier")]
    premier: Option<String>,
}

#[derive(Deserialize)]
struct Image {
    #[serde(rename = "CoverType", alias = "coverType")]
    kind: Option<String>,
    #[serde(rename = "Url", alias = "url")]
    url: Option<String>,
}

impl Image {
    fn poster_path(&self) -> Option<&str> {
        if !self.kind.as_deref()?.eq_ignore_ascii_case("poster") {
            return None;
        }
        let path = self
            .url
            .as_deref()?
            .strip_prefix("https://image.tmdb.org/t/p/")?;
        path.find('/').map(|index| &path[index..])
    }
}

pub(super) fn step(
    item: &MediaItem,
    state: Option<&[u8]>,
    responses: &[HttpResponse],
    custom: bool,
) -> Step {
    let base = provider::origin(custom, "api.radarr.video");
    EnrichState::run_stage(state, responses, |stage, responses| {
        let advance = || -> Result<EnrichStageOutcome<Stage>, String> {
            let id = match stage {
                None => match provider::saved_id(item, "tmdb_id")? {
                    Some(id) => id,
                    None => {
                        return Ok(provider::lookup(
                            format!("{base}/v1/search?q={}", url_encode_query(movie_title(item))),
                            Stage::Search,
                        ));
                    }
                },
                Some(Stage::Search) => {
                    let movies: Vec<Movie> = provider::parse(responses)?;
                    if item.id == 0 {
                        return Ok(candidates(
                            movies.iter().map(|m| (m.id, m.title.as_str(), m.year)),
                        ));
                    }
                    let title = normalize_title(movie_title(item));
                    let year = get_int(&item.properties, "year");
                    provider::unique(
                        movies
                            .iter()
                            .filter(|m| {
                                normalize_title(&m.title) == title
                                    && year.is_none_or(|y| m.year == Some(y))
                            })
                            .map(|m| m.id),
                        "TMDB",
                    )?
                }
                Some(Stage::Details(id)) => {
                    let movie: Movie = provider::parse(responses)?;
                    if movie.id != id {
                        return Err("Unexpected provider movie ID".into());
                    }
                    let mut props = PropertyBuilder::new().text("tmdb_id", id.to_string());
                    if let Some(path) = movie.images.iter().flatten().find_map(Image::poster_path) {
                        props = props.text("poster_path", path);
                    }
                    if let Some(imdb) = movie.imdb_id {
                        props = props.text("imdb_id", imdb);
                    }
                    if let Some(runtime) = movie.runtime {
                        props = props.int("runtime", runtime);
                    }
                    if let Some(text) = movie.overview {
                        props = props.text("overview", text);
                    }
                    if let Some(date) = movie
                        .in_cinema
                        .or(movie.premier)
                        .and_then(|s| s.get(..10).map(str::to_owned))
                    {
                        props = props.text("release_date", date);
                    }
                    return Ok(EnrichStageOutcome::Done(props.build()));
                }
            };
            Ok(provider::lookup(
                format!("{base}/v1/movie/{id}"),
                Stage::Details(id),
            ))
        };
        advance().unwrap_or_else(EnrichStageOutcome::Failed)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use annatarr_plugin_sdk::{EnrichReplayHarness, configure};

    #[test]
    fn selects_year_and_maps_radarr_metadata_without_a_token() {
        let item = MediaItem {
            id: 1,
            title: "A Movie (1999)".into(),
            monitored: true,
            properties: PropertyBuilder::new().int("year", 1999).build(),
        };
        configure(vec![("metadata_provider".into(), "radarr".into())]);
        let (props,requests)=EnrichReplayHarness::run::<MoviePlugin,_>(&item,4,|r|{
            let body=match r.url.as_str(){
                "https://api.radarr.video/v1/search?q=A%20Movie"=>r#"[{"TmdbId":1,"Title":"A Movie","Year":1998},{"TmdbId":2,"Title":"A Movie","Year":1999}]"#,
                "https://api.radarr.video/v1/movie/2"=>r#"{"TmdbId":2,"ImdbId":"tt123","InCinema":"1999-10-15T00:00:00Z","Runtime":100,"Images":[{"CoverType":"Fanart","Url":"https://image.tmdb.org/t/p/original/bg.jpg"},{"CoverType":"Poster","Url":"https://image.tmdb.org/t/p/original/cover.jpg"}]}"#,
                _=>panic!("unexpected request")
            };
            HttpResponse{id:r.id,status:200,body:body.into(),error:None}
        }).unwrap();
        configure(vec![]);
        assert!(requests.iter().all(|r| r.request.credential.is_none()));
        assert_eq!(get_text(&props, "release_date"), Some("1999-10-15"));
        assert_eq!(get_text(&props, "poster_path"), Some("/cover.jpg"));
        assert_eq!(get_int(&props, "runtime"), Some(100));
    }
}
