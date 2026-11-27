//! Mistral Vibe authentication & credential resolution (API key, `.env`, OS keyring,
//! PKCE browser sign-in, CLI OIDC, and `/api/vibe/whoami`).

use std::path::PathBuf;

/// Type of resolved Mistral credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialKind {
    /// Static or browser-provisioned Mistral API key.
    ApiKey,
    /// OIDC ID token minted via `auth.mistral.ai` (requires tenant headers and no redirects).
    OidcIdToken,
}

/// Origin of a resolved credential for status reporting and diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialSource {
    /// Explicitly supplied via CLI flag (`--api-key`).
    CliFlag,
    /// Process environment variable.
    EnvVar(String),
    /// Local `.env` file in the current directory or `--env-file`.
    LocalDotEnv { path: PathBuf, var: String },
    /// Mistral Vibe's `$VIBE_HOME/.env` file.
    VibeDotEnv { path: PathBuf, var: String },
    /// Operating system keyring entry (`ai.mistral.vibe`).
    OsKeyring { service: String, account: String },
    /// OIDC token session stored in the OS keyring (`ai.mistral.vibe.oidc`).
    OidcSession,
}

/// Resolved credential ready to attach to an outbound Mistral HTTP request.
#[derive(Debug, Clone)]
pub struct ResolvedCredential {
    /// Credential type (`ApiKey` or `OidcIdToken`).
    pub kind: CredentialKind,
    /// Bearer token value (never log this).
    pub bearer_token: String,
    /// Additional headers required by this credential (e.g. OIDC tenant headers).
    pub extra_headers: Vec<(String, String)>,
    /// Whether HTTP redirects may be followed (`false` for OIDC user tokens).
    pub follow_redirects: bool,
    /// Where this credential was resolved from.
    pub source: CredentialSource,
    /// Non-secret SHA-256 hex digest identifying this credential revision.
    pub revision: String,
}
