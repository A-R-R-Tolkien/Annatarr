//! `annatarr-core` provides the headless media monitoring engine, configuration,
//! persistence, safe HTTP fetcher, WASM plugin runtime, download client
//! abstractions, filesystem watcher, and local API server.

pub mod api;
pub mod catalog;
pub mod clients;
pub mod config;
pub mod daemon;
pub mod db;
pub mod duration;
pub mod enrich;
pub mod entities;
pub mod feeds;
pub mod grab;
pub mod http;
pub mod importer;
pub mod indexers;
pub mod intent;
pub mod library_scan;
pub mod metadata;
pub mod movies;
pub mod pipeline;
pub mod plugin;
pub mod secrets;
#[cfg(feature = "fs-watch")]
pub mod watcher;
