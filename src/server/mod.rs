//! OpenAI-compatible HTTP proxy server and Pi configuration helpers.

pub mod pi_config;
pub mod router;
pub mod routes;

pub use router::{build_router, serve};
