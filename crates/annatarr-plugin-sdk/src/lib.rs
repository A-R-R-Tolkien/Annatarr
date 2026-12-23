//! Zero-host-dependency SDK for authoring `annatarr` WASM plugins.
//!
//! Plugin crates depend on `annatarr-plugin-sdk`, implement [`MediaPlugin`], and
//! invoke [`export_plugin!`] to generate Component Model exports targeting
//! `wit/world.wit` (`annatarr:plugin@0.2.0`).

pub mod helpers;
#[cfg(feature = "release-parser")]
pub mod release;

/// Generated WIT bindings for `annatarr:plugin@0.2.0`.
pub mod bindings {
    wit_bindgen::generate!({
        path: "../../wit",
        world: "configurable-media-plugin",
        pub_export_macro: true,
        export_macro_name: "wit_export",
        default_bindings_module: "::annatarr_plugin_sdk::bindings",
        additional_derives: [Clone, PartialEq],
    });
}

pub use bindings::annatarr::plugin::types::{
    Action, FieldDef, FileInfo, MatchDecision, MatchResult, MediaItem, MediaSchema, ParsedRelease,
    PropValue, Property, QualityDef, ReleaseEntry, Verdict,
};
pub use bindings::exports::annatarr::plugin::enrich::{
    FetchError, HttpRequest, HttpResponse, NeedMore, Step,
};
pub use helpers::{
    EnrichReplayHarness, EnrichStageOutcome, EnrichState, PropertyBuilder, RecordedRequest,
    best_existing_quality, compare_quality, get_flag, get_int, get_real, get_strings, get_text,
    meets_cutoff, normalize_title, quality_rank,
};

/// Logs a message to the `annatarr` host runtime.
///
/// On `wasm32` targets this calls the imported `annatarr:plugin/host::log`
/// function. On native test targets it is a safe no-op so unit tests do not
/// require WASM link imports.
pub fn log(level: &str, message: &str) {
    #[cfg(target_arch = "wasm32")]
    {
        bindings::annatarr::plugin::host::log(level, message);
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = (level, message);
    }
}

thread_local! {
    static SETTINGS: std::cell::RefCell<Vec<(String,String)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Read a declared non-secret preference for the current invocation.
pub fn setting(name: &str) -> Option<String> {
    SETTINGS.with(|values| {
        values
            .borrow()
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, v)| v.clone())
    })
}

#[doc(hidden)]
pub fn configure(values: Vec<(String, String)>) {
    SETTINGS.with(|v| *v.borrow_mut() = values);
}

/// Core trait implemented by every `annatarr` WASM plugin.
///
/// Plugins are pure and stateless: all calls receive complete inputs and return
/// data structures without performing IO. Multi-step enrichment state is
/// carried explicitly in the opaque byte slice returned inside [`NeedMore`].
pub trait MediaPlugin {
    /// Returns the plugin's media schema, field definitions, and ranked qualities.
    fn describe() -> MediaSchema;

    /// Ordered scalar field names identifying descendants of the root item.
    fn describe_hierarchy() -> Vec<String> {
        Vec::new()
    }

    /// Declarative layout, or an empty object for host defaults.
    fn describe_ui() -> String {
        "{}".into()
    }
    /// Plugin preference schema.
    fn describe_settings() -> String {
        "[]".into()
    }

    /// Parses a raw release title into structured metadata and properties.
    fn parse_release(title: &str) -> ParsedRelease;

    /// Matches a candidate release against monitored items of this plugin's type.
    fn match_release(release: &ReleaseEntry, library: &[MediaItem]) -> MatchResult;

    /// Evaluates whether a matched release should be skipped, grabbed, upgraded, or reviewed.
    fn evaluate(
        release: &ReleaseEntry,
        parsed: &ParsedRelease,
        item: &MediaItem,
        existing: &[FileInfo],
    ) -> Verdict;

    /// Executes one step of the sans-IO metadata enrichment state machine.
    ///
    /// Plugins without enrichment inherit the default implementation returning `Step::Done([])`.
    fn enrich_step(_item: &MediaItem, _state: Option<&[u8]>, _responses: &[HttpResponse]) -> Step {
        Step::Done(Vec::new())
    }
}

/// Exports a [`MediaPlugin`] implementation as a Component Model plugin on `wasm32`.
#[macro_export]
macro_rules! export_plugin {
    ($plugin:ty) => {
        struct __AnnatarrPluginExport;

        impl $crate::bindings::Guest for __AnnatarrPluginExport {
            fn describe() -> $crate::MediaSchema {
                <$plugin as $crate::MediaPlugin>::describe()
            }

            fn describe_hierarchy() -> Vec<String> {
                <$plugin as $crate::MediaPlugin>::describe_hierarchy()
            }

            fn describe_ui() -> String { <$plugin as $crate::MediaPlugin>::describe_ui() }
            fn describe_settings() -> String { <$plugin as $crate::MediaPlugin>::describe_settings() }
            fn configure(values: Vec<(String,String)>) { $crate::configure(values); }

            fn parse_release(title: String) -> $crate::ParsedRelease {
                <$plugin as $crate::MediaPlugin>::parse_release(&title)
            }

            fn match_release(
                release: $crate::ReleaseEntry,
                library: Vec<$crate::MediaItem>,
            ) -> $crate::MatchResult {
                <$plugin as $crate::MediaPlugin>::match_release(&release, &library)
            }

            fn evaluate(
                release: $crate::ReleaseEntry,
                parsed: $crate::ParsedRelease,
                item: $crate::MediaItem,
                existing: Vec<$crate::FileInfo>,
            ) -> $crate::Verdict {
                <$plugin as $crate::MediaPlugin>::evaluate(&release, &parsed, &item, &existing)
            }
        }

        impl $crate::bindings::exports::annatarr::plugin::enrich::Guest
            for __AnnatarrPluginExport
        {
            fn enrich_step(
                item: $crate::MediaItem,
                state: Option<Vec<u8>>,
                responses: Vec<$crate::HttpResponse>,
            ) -> $crate::Step {
                <$plugin as $crate::MediaPlugin>::enrich_step(
                    &item,
                    state.as_deref(),
                    &responses,
                )
            }
        }

        #[cfg(target_arch = "wasm32")]
        $crate::bindings::wit_export!(__AnnatarrPluginExport with_types_in $crate::bindings);
    };
}

/// Standalone providers implement discovery::Guest and call discovery::export_discovery!.
pub mod discovery {
    wit_bindgen::generate!({
        path: "../../wit",
        world: "discovery-plugin",
        pub_export_macro: true,
        export_macro_name: "export_discovery",
        default_bindings_module: "::annatarr_plugin_sdk::discovery",
    });
    pub use annatarr::plugin::enrich::HttpRequest;
}

/// Standalone sidecar providers implement sidecar::Guest and call sidecar::export_sidecar!.
pub mod sidecar {
    wit_bindgen::generate!({
        path: "../../wit",
        world: "configurable-sidecar-plugin",
        pub_export_macro: true,
        export_macro_name: "export_sidecar",
        default_bindings_module: "::annatarr_plugin_sdk::sidecar",
        additional_derives: [Clone, PartialEq],
    });
    pub use annatarr::plugin::enrich::FetchError;
    pub use annatarr::plugin::types::{PropValue, Property};
}
