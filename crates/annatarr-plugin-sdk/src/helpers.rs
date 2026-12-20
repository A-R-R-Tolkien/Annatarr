//! Plugin authoring helpers: title normalization, quality ranking, property
//! builders, sans-IO enrichment state pipelines, and a native replay test harness.

use std::cmp::Ordering;

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::{
    FileInfo, HttpRequest, HttpResponse, MediaItem, MediaPlugin, MediaSchema, NeedMore, PropValue,
    Property, Step,
};

/// Normalizes a media or release title by lowercasing, removing apostrophes,
/// turning punctuation into spaces, and collapsing consecutive whitespace.
pub fn normalize_title(input: &str) -> String {
    let mut cleaned = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\'' | '\u{2019}' | '`' => {}
            '&' => cleaned.push_str(" and "),
            c if c.is_alphanumeric() => {
                for lc in c.to_lowercase() {
                    cleaned.push(lc);
                }
            }
            _ => cleaned.push(' '),
        }
    }
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Looks up the numeric rank of a quality label in `schema`.
pub fn quality_rank(schema: &MediaSchema, label: &str) -> Option<u32> {
    schema
        .qualities
        .iter()
        .find(|q| q.label == label)
        .map(|q| q.rank)
}

/// Compares two optional quality labels using the plugin's declared quality ranks.
///
/// Known ranked qualities always sort above unknown/missing qualities.
pub fn compare_quality(schema: &MediaSchema, lhs: Option<&str>, rhs: Option<&str>) -> Ordering {
    let lrank = lhs.and_then(|q| quality_rank(schema, q));
    let rrank = rhs.and_then(|q| quality_rank(schema, q));
    match (lrank, rrank) {
        (Some(l), Some(r)) => l.cmp(&r),
        (Some(_), None) => Ordering::Greater,
        (None, Some(_)) => Ordering::Less,
        (None, None) => Ordering::Equal,
    }
}

/// Finds the highest-ranked quality among existing files for a media item.
pub fn best_existing_quality<'a>(
    schema: &MediaSchema,
    files: &'a [FileInfo],
) -> Option<(&'a str, u32)> {
    files
        .iter()
        .filter_map(|f| {
            let label = f.quality.as_deref()?;
            let rank = quality_rank(schema, label)?;
            Some((label, rank))
        })
        .max_by_key(|(_, rank)| *rank)
}

/// Returns `true` if `candidate` meets or exceeds the configured `cutoff` quality.
pub fn meets_cutoff(schema: &MediaSchema, candidate: Option<&str>, cutoff: Option<&str>) -> bool {
    let Some(cutoff_label) = cutoff else {
        return false;
    };
    let Some(cutoff_rank) = quality_rank(schema, cutoff_label) else {
        return false;
    };
    let Some(cand_rank) = candidate.and_then(|c| quality_rank(schema, c)) else {
        return false;
    };
    cand_rank >= cutoff_rank
}

/// Fluent builder for `Vec<Property>`.
#[derive(Debug, Default, Clone)]
pub struct PropertyBuilder {
    props: Vec<Property>,
}

impl PropertyBuilder {
    /// Creates an empty builder.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a string property.
    pub fn text(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.props.push(Property {
            key: key.into(),
            value: PropValue::Text(value.into()),
        });
        self
    }

    /// Adds an integer property.
    pub fn int(mut self, key: impl Into<String>, value: i64) -> Self {
        self.props.push(Property {
            key: key.into(),
            value: PropValue::Int(value),
        });
        self
    }

    /// Adds a floating-point property.
    pub fn real(mut self, key: impl Into<String>, value: f64) -> Self {
        self.props.push(Property {
            key: key.into(),
            value: PropValue::Real(value),
        });
        self
    }

    /// Adds a boolean flag property.
    pub fn flag(mut self, key: impl Into<String>, value: bool) -> Self {
        self.props.push(Property {
            key: key.into(),
            value: PropValue::Flag(value),
        });
        self
    }

    /// Adds a string-list property.
    pub fn strings(mut self, key: impl Into<String>, values: Vec<String>) -> Self {
        self.props.push(Property {
            key: key.into(),
            value: PropValue::Strings(values),
        });
        self
    }

    /// Finishes and returns the constructed property list.
    pub fn build(self) -> Vec<Property> {
        self.props
    }
}

/// Looks up a text property by key.
pub fn get_text<'a>(props: &'a [Property], key: &str) -> Option<&'a str> {
    props.iter().find_map(|p| match (&p.key == key, &p.value) {
        (true, PropValue::Text(s)) => Some(s.as_str()),
        _ => None,
    })
}

/// Looks up an integer property by key.
pub fn get_int(props: &[Property], key: &str) -> Option<i64> {
    props.iter().find_map(|p| match (&p.key == key, &p.value) {
        (true, PropValue::Int(v)) => Some(*v),
        _ => None,
    })
}

/// Looks up a floating-point property by key.
pub fn get_real(props: &[Property], key: &str) -> Option<f64> {
    props.iter().find_map(|p| match (&p.key == key, &p.value) {
        (true, PropValue::Real(v)) => Some(*v),
        _ => None,
    })
}

/// Looks up a boolean property by key.
pub fn get_flag(props: &[Property], key: &str) -> Option<bool> {
    props.iter().find_map(|p| match (&p.key == key, &p.value) {
        (true, PropValue::Flag(v)) => Some(*v),
        _ => None,
    })
}

/// Looks up a string-list property by key.
pub fn get_strings<'a>(props: &'a [Property], key: &str) -> Option<&'a [String]> {
    props.iter().find_map(|p| match (&p.key == key, &p.value) {
        (true, PropValue::Strings(v)) => Some(v.as_slice()),
        _ => None,
    })
}

/// Helper for serializing typed multi-stage sans-IO enrichment state into the
/// opaque byte blob carried by the host across `enrich_step` calls.
pub struct EnrichState;

/// Outcome returned by a typed enrichment stage handler.
pub enum EnrichStageOutcome<S> {
    /// Request one or more HTTP fetches and advance to the next typed state.
    Need {
        /// HTTP requests for the host to execute.
        requests: Vec<HttpRequest>,
        /// Next typed state to serialize.
        next_state: S,
    },
    /// Enrichment succeeded with the final property list.
    Done(Vec<Property>),
    /// Enrichment failed with an error message.
    Failed(String),
}

impl EnrichState {
    /// Drives a typed stage machine across `enrich_step` calls without manual byte encoding.
    pub fn run_stage<S, F>(state: Option<&[u8]>, responses: &[HttpResponse], handler: F) -> Step
    where
        S: Serialize + DeserializeOwned,
        F: FnOnce(Option<S>, &[HttpResponse]) -> EnrichStageOutcome<S>,
    {
        let decoded = match state {
            Some(bytes) => match serde_json::from_slice::<S>(bytes) {
                Ok(s) => Some(s),
                Err(err) => {
                    return Step::Failed(format!("corrupt enrichment state: {err}"));
                }
            },
            None => None,
        };

        match handler(decoded, responses) {
            EnrichStageOutcome::Need {
                requests,
                next_state,
            } => match serde_json::to_vec(&next_state) {
                Ok(encoded) => Step::Need(NeedMore {
                    requests,
                    state: encoded,
                }),
                Err(err) => Step::Failed(format!("failed to encode enrichment state: {err}")),
            },
            EnrichStageOutcome::Done(props) => Step::Done(props),
            EnrichStageOutcome::Failed(msg) => Step::Failed(msg),
        }
    }
}

/// Recorded outbound request captured by [`EnrichReplayHarness`].
#[derive(Debug, Clone)]
pub struct RecordedRequest {
    /// Enrichment round index (0-based).
    pub round: usize,
    /// The HTTP request emitted by the plugin.
    pub request: HttpRequest,
}

/// Native fixture replay harness for testing `enrich_step` without WASM or a mock HTTP server.
pub struct EnrichReplayHarness;

impl EnrichReplayHarness {
    /// Runs `P::enrich_step` natively up to `max_rounds`, feeding each batch of
    /// requested URLs into `responder` and returning the final properties along
    /// with all recorded requests.
    pub fn run<P, F>(
        item: &MediaItem,
        max_rounds: usize,
        mut responder: F,
    ) -> Result<(Vec<Property>, Vec<RecordedRequest>), String>
    where
        P: MediaPlugin,
        F: FnMut(&HttpRequest) -> HttpResponse,
    {
        let mut state: Option<Vec<u8>> = None;
        let mut responses: Vec<HttpResponse> = Vec::new();
        let mut recorded = Vec::new();

        for round in 0..max_rounds {
            match P::enrich_step(item, state.as_deref(), &responses) {
                Step::Done(props) => return Ok((props, recorded)),
                Step::Failed(msg) => return Err(msg),
                Step::Need(need) => {
                    responses = need
                        .requests
                        .iter()
                        .map(|req| {
                            recorded.push(RecordedRequest {
                                round,
                                request: req.clone(),
                            });
                            responder(req)
                        })
                        .collect();
                    state = Some(need.state);
                }
            }
        }
        Err(format!("enrichment exceeded max_rounds ({max_rounds})"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_normalization_strips_punctuation_and_collapses_spaces() {
        assert_eq!(normalize_title("Show.Name-2024"), "show name 2024");
        assert_eq!(
            normalize_title("Marvel's Agents & Friends"),
            "marvels agents and friends"
        );
        assert_eq!(
            normalize_title("  Some__Movie:  Part 2 "),
            "some movie part 2"
        );
    }

    #[test]
    fn quality_helpers_use_schema_ranks() {
        let schema = MediaSchema {
            media_type: "test".to_owned(),
            display_name: "Test".to_owned(),
            fields: vec![],
            qualities: vec![
                crate::QualityDef {
                    label: "720p".to_owned(),
                    rank: 20,
                },
                crate::QualityDef {
                    label: "1080p".to_owned(),
                    rank: 40,
                },
            ],
        };
        assert_eq!(
            compare_quality(&schema, Some("1080p"), Some("720p")),
            Ordering::Greater
        );
        assert!(meets_cutoff(&schema, Some("1080p"), Some("720p")));
        assert!(!meets_cutoff(&schema, Some("720p"), Some("1080p")));
    }
}
