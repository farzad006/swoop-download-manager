//! Segmented, resumable HTTP(S) download engine.

mod download;
mod error;
mod limiter;
mod probe;
mod segments;

pub use download::{
    DEFAULT_USER_AGENT, DownloadHandle, Options, Outcome, Place, Progress, Request, Status, client_for, header_map,
    ipv4_client_for, start, start_with_cancel, unique_path, with_second_try,
};
pub use error::{Error, Result};
pub use limiter::RateLimiter;
pub use probe::{Probe, filename_from_url, probe, sanitize_file_name};
pub use segments::Segment;
/// The HTTP client `client_for` returns, for callers that fetch with it.
pub use reqwest::{Client, header::HeaderMap};
pub use tokio_util::sync::CancellationToken;
