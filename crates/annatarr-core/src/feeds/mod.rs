//! RSS/Atom feed and Torznab/Newznab polling and parsing.

use std::io::Cursor;

use anyhow::{Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::config::FeedConfig;
#[cfg(feature = "torznab")]
use crate::config::IndexerConfig;
use crate::db::{Database, ReleaseRow};
use crate::http::SafeHttpFetcher;
use crate::plugin::ReleaseEntry;
#[cfg(feature = "torznab")]
use crate::secrets::SecretString;

/// Normalized release entry parsed from an RSS/Atom/Torznab XML payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedFeedItem {
    /// Raw release title.
    pub title: String,
    /// Release download link (`https:` or `magnet:`).
    pub link: String,
    /// ISO 8601 published timestamp.
    pub published: String,
    /// Optional byte size.
    pub size_bytes: Option<u64>,
    /// Serialized raw JSON stored in `releases.raw_json`.
    pub raw_json: String,
}

/// Converts a database [`ReleaseRow`] into a plugin [`ReleaseEntry`].
pub fn release_row_to_entry(row: &ReleaseRow) -> ReleaseEntry {
    let size_bytes = serde_json::from_str::<serde_json::Value>(&row.raw_json)
        .ok()
        .and_then(|v| v.get("size_bytes").and_then(|s| s.as_u64()));
    ReleaseEntry {
        id: row.id as u64,
        title: row.title.clone(),
        link: row.link.clone(),
        published: row.published.clone(),
        indexer: row.indexer.clone(),
        size_bytes,
    }
}

/// Returns `true` if a release link uses an allowed scheme (`https:` or `magnet:`).
pub fn is_allowed_release_link(link: &str) -> bool {
    if link.starts_with("magnet:") {
        return true;
    }
    Url::parse(link)
        .map(|u| u.scheme() == "https" && u.host_str().is_some())
        .unwrap_or(false)
}

/// Parses RSS/Atom XML bytes using `feed-rs` and drops unsafe links.
pub fn parse_feed_bytes(indexer_name: &str, bytes: &[u8]) -> Result<Vec<ParsedFeedItem>> {
    let feed = feed_rs::parser::parse(Cursor::new(bytes))
        .with_context(|| format!("failed to parse feed XML from '{indexer_name}'"))?;
    let total_entries = feed.entries.len();

    let mut items = Vec::new();
    for entry in feed.entries {
        let Some(title) = entry.title.as_ref().map(|t| t.content.trim().to_owned()) else {
            continue;
        };
        if title.is_empty() {
            continue;
        }

        // Prefer enclosure link, then alternate/first link, then entry.id if it is a valid URI.
        let enclosure = entry
            .links
            .iter()
            .find(|l| l.rel.as_deref() == Some("enclosure"));
        let candidate_link = enclosure
            .map(|l| (l.href.clone(), l.length))
            .or_else(|| entry.links.first().map(|l| (l.href.clone(), l.length)))
            .unwrap_or_else(|| (entry.id.clone(), None));

        let link = candidate_link.0.trim().to_owned();
        if !is_allowed_release_link(&link) {
            tracing::warn!(
                indexer = %indexer_name,
                title = %title,
                "ignoring release with disallowed link scheme"
            );
            continue;
        }

        let published = entry
            .published
            .or(entry.updated)
            .map(|dt| dt.timestamp().to_string())
            .unwrap_or_else(|| Utc::now().to_rfc3339());
        let size_bytes = candidate_link.1.or_else(|| {
            entry
                .media
                .iter()
                .flat_map(|m| &m.content)
                .find_map(|c| c.size)
        });

        let raw_json = serde_json::to_string(&serde_json::json!({
            "indexer": indexer_name,
            "title": title,
            "published": published,
            "size_bytes": size_bytes,
        }))
        .unwrap_or_else(|_| "{}".to_owned());

        items.push(ParsedFeedItem {
            title,
            link,
            published,
            size_bytes,
            raw_json,
        });
    }
    tracing::debug!(
        indexer = %indexer_name,
        total_entries,
        parsed = items.len(),
        "parsed feed XML"
    );
    Ok(items)
}

/// Polls a single RSS/Atom feed through [`SafeHttpFetcher`] and stores new releases.
#[tracing::instrument(skip_all, fields(feed = %feed.name))]
pub async fn poll_feed(
    db: &Database,
    fetcher: &SafeHttpFetcher,
    feed: &FeedConfig,
) -> Result<Vec<ReleaseRow>> {
    let redacted_url = fetcher.redact_url(&feed.url);
    match fetcher.fetch_feed(&feed.name, &feed.url).await {
        Ok(bytes) => match parse_feed_bytes(&feed.name, &bytes) {
            Ok(items) => {
                let parsed_count = items.len();
                let inserted = store_parsed_items(db, &feed.name, items).await?;
                let new_releases = inserted.len();
                db.record_feed_poll(&redacted_url, "ok", None, new_releases as i64)
                    .await?;
                if new_releases > 0 {
                    tracing::info!(parsed_count, new_releases, "polled feed with new releases");
                } else {
                    tracing::debug!(parsed_count, new_releases, "polled feed with no new releases");
                }
                Ok(inserted)
            }
            Err(err) => {
                let msg = err.to_string();
                let _ = db
                    .record_feed_poll(&redacted_url, "error", Some(&msg), 0)
                    .await;
                Err(err)
            }
        },
        Err(err) => {
            let msg = err.to_string();
            let _ = db
                .record_feed_poll(&redacted_url, "error", Some(&msg), 0)
                .await;
            Err(err)
        }
    }
}

/// Stores parsed items into `releases`, returning only newly inserted rows.
pub async fn store_parsed_items(
    db: &Database,
    indexer_name: &str,
    items: Vec<ParsedFeedItem>,
) -> Result<Vec<ReleaseRow>> {
    let mut inserted = Vec::new();
    for item in items {
        if let Some(id) = db
            .insert_release_if_new(
                indexer_name,
                &item.title,
                &item.link,
                &item.published,
                &item.raw_json,
            )
            .await?
            && let Some(row) = db.get_release(id).await?
        {
            inserted.push(row);
        }
    }
    Ok(inserted)
}

/// Torznab and Newznab XML capability discovery (`?t=caps`) and feed polling.
#[cfg(feature = "torznab")]
pub mod torznab {
    use quick_xml::Reader;
    use quick_xml::events::Event;

    use super::*;

    /// Parsed Torznab/Newznab category descriptor.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct TorznabCategory {
        /// Category numeric ID.
        pub id: String,
        /// Category display name.
        pub name: String,
    }

    /// Cached capabilities discovered from `?t=caps`.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct TorznabCaps {
        /// Server title if reported.
        pub title: Option<String>,
        /// Whether generic search (`t=search`) is supported.
        pub search_available: bool,
        /// Whether TV search (`t=tvsearch`) is supported.
        pub tv_search_available: bool,
        /// Whether movie search (`t=movie`) is supported.
        pub movie_search_available: bool,
        /// Advertised categories.
        pub categories: Vec<TorznabCategory>,
    }

    /// Parses a Torznab/Newznab `?t=caps` XML response.
    pub fn parse_torznab_caps(xml: &[u8]) -> Result<TorznabCaps> {
        let mut reader = Reader::from_reader(xml);
        reader.config_mut().trim_text(true);
        let mut buf = Vec::new();

        let mut caps = TorznabCaps {
            title: None,
            search_available: false,
            tv_search_available: false,
            movie_search_available: false,
            categories: Vec::new(),
        };

        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(ref e)) | Ok(Event::Empty(ref e)) => {
                    let name = String::from_utf8_lossy(e.name().as_ref()).to_string();
                    match name.as_str() {
                        "server" => {
                            for attr in e.attributes().flatten() {
                                if attr.key.as_ref() == b"title" {
                                    caps.title =
                                        Some(String::from_utf8_lossy(&attr.value).into_owned());
                                }
                            }
                        }
                        "search" => {
                            caps.search_available = attr_yes(e);
                        }
                        "tv-search" => {
                            caps.tv_search_available = attr_yes(e);
                        }
                        "movie-search" => {
                            caps.movie_search_available = attr_yes(e);
                        }
                        "category" => {
                            let mut id = None;
                            let mut cat_name = None;
                            for attr in e.attributes().flatten() {
                                match attr.key.as_ref() {
                                    b"id" => {
                                        id =
                                            Some(String::from_utf8_lossy(&attr.value).into_owned());
                                    }
                                    b"name" => {
                                        cat_name =
                                            Some(String::from_utf8_lossy(&attr.value).into_owned());
                                    }
                                    _ => {}
                                }
                            }
                            if let (Some(id), Some(name)) = (id, cat_name) {
                                caps.categories.push(TorznabCategory { id, name });
                            }
                        }
                        _ => {}
                    }
                }
                Ok(Event::Eof) => break,
                Err(err) => return Err(anyhow::anyhow!("invalid Torznab caps XML: {err}")),
                _ => {}
            }
            buf.clear();
        }
        Ok(caps)
    }

    /// Parses a Torznab/Newznab `<error code="..." description="..."/>` XML payload.
    /// Returns `Some((code, description))` if the root XML element is `<error>`.
    pub fn parse_torznab_error(xml: &[u8]) -> Option<(String, String)> {
        let mut reader = Reader::from_reader(xml);
        reader.config_mut().trim_text(true);
        let mut buf = Vec::new();

        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(ref e)) | Ok(Event::Empty(ref e)) => {
                    if !e.name().as_ref().eq_ignore_ascii_case(b"error") {
                        return None;
                    }
                    let mut code = String::new();
                    let mut description = String::new();
                    for attr in e.attributes().flatten() {
                        let val = attr
                            .unescape_value()
                            .map(|s| s.into_owned())
                            .unwrap_or_else(|_| String::from_utf8_lossy(&attr.value).into_owned());
                        match attr.key.as_ref() {
                            b"code" => code = val,
                            b"description" => description = val,
                            _ => {}
                        }
                    }
                    return Some((code, description));
                }
                Ok(Event::Eof) | Err(_) => return None,
                _ => {}
            }
            buf.clear();
        }
    }

    fn attr_yes(e: &quick_xml::events::BytesStart<'_>) -> bool {
        e.attributes().flatten().any(|a| {
            a.key.as_ref() == b"available"
                && String::from_utf8_lossy(&a.value).eq_ignore_ascii_case("yes")
        })
    }

    /// Builds a Torznab/Newznab query URL with `t=<mode>` and optional `apikey`.
    pub fn build_torznab_url(
        base_url: &str,
        t_param: &str,
        api_key: Option<&SecretString>,
    ) -> Result<String> {
        let mut url = Url::parse(base_url).context("invalid indexer URL")?;
        {
            let mut qp = url.query_pairs_mut();
            qp.append_pair("t", t_param);
            if let Some(key) = api_key {
                qp.append_pair("apikey", key.expose());
            }
        }
        Ok(url.to_string())
    }

    /// Ensures `?t=caps` is cached in `indexer_caps`, fetching it if missing.
    pub async fn ensure_indexer_caps(
        db: &Database,
        fetcher: &SafeHttpFetcher,
        indexer: &IndexerConfig,
        api_key: Option<&SecretString>,
    ) -> Result<TorznabCaps> {
        if let Some(key) = api_key {
            fetcher.register_secret(key);
        }
        if let Some(cached) = db.get_indexer_caps(&indexer.name).await?
            && let Ok(caps) = serde_json::from_str::<TorznabCaps>(&cached.caps_json)
        {
            tracing::debug!(
                indexer = %indexer.name,
                cached = true,
                categories = caps.categories.len(),
                "resolved Torznab capabilities"
            );
            return Ok(caps);
        }

        let caps_url = build_torznab_url(&indexer.url, "caps", api_key)?;
        let bytes = fetcher.fetch_feed(&indexer.name, &caps_url).await?;
        let caps = parse_torznab_caps(&bytes)?;
        let caps_json = serde_json::to_string(&caps)?;
        let redacted = fetcher.redact_url(&indexer.url);
        db.upsert_indexer_caps(&indexer.name, &redacted, &caps_json)
            .await?;
        tracing::debug!(
            indexer = %indexer.name,
            cached = false,
            categories = caps.categories.len(),
            "resolved Torznab capabilities"
        );
        Ok(caps)
    }

    /// Polls a Torznab/Newznab indexer (`t=search`), ensuring caps are cached first.
    #[tracing::instrument(skip_all, fields(indexer = %indexer.name))]
    pub async fn poll_indexer(
        db: &Database,
        fetcher: &SafeHttpFetcher,
        indexer: &IndexerConfig,
        api_key: Option<&SecretString>,
    ) -> Result<Vec<ReleaseRow>> {
        if let Some(key) = api_key {
            fetcher.register_secret(key);
        }
        let _caps = ensure_indexer_caps(db, fetcher, indexer, api_key).await?;
        let search_url = build_torznab_url(&indexer.url, "search", api_key)?;
        let redacted = fetcher.redact_url(&search_url);

        match fetcher.fetch_feed(&indexer.name, &search_url).await {
            Ok(bytes) => {
                let items = parse_feed_bytes(&indexer.name, &bytes)?;
                let parsed_count = items.len();
                let inserted = store_parsed_items(db, &indexer.name, items).await?;
                let new_releases = inserted.len();
                db.record_feed_poll(&redacted, "ok", None, new_releases as i64)
                    .await?;
                if new_releases > 0 {
                    tracing::info!(
                        parsed_count,
                        new_releases,
                        "polled indexer with new releases"
                    );
                } else {
                    tracing::debug!(
                        parsed_count,
                        new_releases,
                        "polled indexer with no new releases"
                    );
                }
                Ok(inserted)
            }
            Err(err) => {
                let msg = err.to_string();
                let _ = db.record_feed_poll(&redacted, "error", Some(&msg), 0).await;
                Err(err)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rss_fixture_and_rejects_http_links() {
        let xml = include_bytes!("../../../../tests/fixtures/rss_sample.xml");
        let items = parse_feed_bytes("sample-rss", xml).expect("parse sample RSS");
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].title, "Show.Name.S01E02.1080p.WEB-DL.x264");
        assert!(items[0].link.starts_with("https://"));
        assert_eq!(items[0].size_bytes, Some(1_450_000_000));

        assert_eq!(items[1].title, "Magnet.Show.S01E04.720p.WEB-DL");
        assert!(items[1].link.starts_with("magnet:"));
    }

    #[cfg(feature = "torznab")]
    #[test]
    fn parses_torznab_caps_and_search_fixtures() {
        let caps_xml = include_bytes!("../../../../tests/fixtures/torznab_caps.xml");
        let caps = torznab::parse_torznab_caps(caps_xml).expect("parse torznab caps");
        assert_eq!(caps.title.as_deref(), Some("Example Torznab"));
        assert!(caps.search_available);
        assert!(caps.tv_search_available);
        assert!(caps.movie_search_available);
        assert_eq!(caps.categories.len(), 2);
        assert_eq!(caps.categories[1].name, "TV");

        let search_xml = include_bytes!("../../../../tests/fixtures/torznab_search.xml");
        let items = parse_feed_bytes("example-torznab", search_xml).expect("parse torznab search");
        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0].title,
            "Dune.2021.2160p.UHD.BluRay.REMUX.HEVC-FraMeSToR"
        );
    }

    #[cfg(feature = "torznab")]
    #[test]
    fn parses_torznab_error_payloads() {
        let self_closing = br#"<error code="100" description="Incorrect user credentials"/>"#;
        assert_eq!(
            torznab::parse_torznab_error(self_closing),
            Some(("100".into(), "Incorrect user credentials".into()))
        );

        let with_decl = br#"<?xml version="1.0" encoding="UTF-8"?>
<error code="500" description="Request limit reached"></error>"#;
        assert_eq!(
            torznab::parse_torznab_error(with_decl),
            Some(("500".into(), "Request limit reached".into()))
        );

        let caps_xml = include_bytes!("../../../../tests/fixtures/torznab_caps.xml");
        assert_eq!(torznab::parse_torznab_error(caps_xml), None);

        let search_xml = include_bytes!("../../../../tests/fixtures/torznab_search.xml");
        assert_eq!(torznab::parse_torznab_error(search_xml), None);
    }
}
