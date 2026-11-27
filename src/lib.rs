//! `miserable-proxy` — Rust partial reimplementation of Mistral Vibe exposing an
//! OpenAI-compatible HTTP endpoint for Pi coding agent.

pub mod accounts;
pub mod auth;
pub mod catalog;
pub mod config;
pub mod error;
pub mod protocol;
pub mod server;
pub mod upstream;
