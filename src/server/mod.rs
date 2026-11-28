//! OpenAI-compatible HTTP proxy server, Admin Management API, and Pi configuration helpers.

pub mod admin;
pub mod embedded_ui;
pub mod pi_config;
pub mod router;
pub mod routes;

pub use router::{build_router, serve};
