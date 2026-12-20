//! Local API service, Unix socket server/client, and opt-in loopback HTTP server.

pub mod client;
#[cfg(feature = "api-http")]
pub mod http;
pub mod service;
pub mod unix;

pub use client::UnixApiClient;
pub use service::{
    ApiError, ApiResponse, ApiService, CandidateView, CreateLibraryRequest, CreateMediaRequest,
    GrabView, HealthStatus, LibraryImportResponse, LibraryScanResponse, PollRequest, PollResponse,
    UpdateMediaRequest,
};
