//! Persistent multi-account store schema, atomic file I/O, and secret-redacted Debug impls.

use std::fmt;
use std::io::Write;
use std::path::Path;
use std::str::FromStr;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use url::Url;
use uuid::Uuid;

use crate::accounts::proxy::{mask_api_key, redact_proxy_url, validate_proxy_url};
use crate::error::ProxyError;

/// Current on-disk schema version for `accounts.json`.
pub const ACCOUNT_STORE_VERSION: u32 = 1;

fn default_store_version() -> u32 {
    ACCOUNT_STORE_VERSION
}

fn default_enabled() -> bool {
    true
}

fn default_priority() -> u32 {
    100
}

fn default_weight() -> u32 {
    1
}

fn default_source() -> String {
    "store".to_owned()
}

fn default_created_at() -> String {
    Utc::now().to_rfc3339()
}

/// Strategy used to order healthy enabled accounts for each request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutingStrategy {
    /// Rotate through healthy accounts (respecting account weights).
    #[default]
    RoundRobin,
    /// Always prefer lowest `priority` number, failing over on errors/cooldown.
    PriorityFailover,
    /// Prefer the account with the fewest total requests served so far.
    LeastUsed,
}

impl RoutingStrategy {
    /// Canonical snake_case representation.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::RoundRobin => "round_robin",
            Self::PriorityFailover => "priority_failover",
            Self::LeastUsed => "least_used",
        }
    }
}

impl fmt::Display for RoutingStrategy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RoutingStrategy {
    type Err = ProxyError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "round_robin" | "round-robin" | "rr" => Ok(Self::RoundRobin),
            "priority_failover" | "priority-failover" | "priority" | "failover" => {
                Ok(Self::PriorityFailover)
            }
            "least_used" | "least-used" | "least" => Ok(Self::LeastUsed),
            other => Err(ProxyError::InvalidRequest(format!(
                "Invalid routing strategy `{other}` (expected round_robin, priority_failover, or least_used)"
            ))),
        }
    }
}

/// Credential mechanism attached to an account record.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AccountAuth {
    /// Static or browser-sign-in provisioned Mistral API key.
    ApiKey { api_key: String },
    /// Existing CLI OIDC session managed by `AuthManager`.
    OidcSession,
}

impl AccountAuth {
    /// Canonical kind string (`"api_key"` or `"oidc_session"`).
    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::ApiKey { .. } => "api_key",
            Self::OidcSession => "oidc_session",
        }
    }

    /// Masked non-secret preview safe for logs, CLI output, and REST responses.
    pub fn key_preview(&self) -> String {
        match self {
            Self::ApiKey { api_key } => mask_api_key(api_key),
            Self::OidcSession => "oidc-session".to_owned(),
        }
    }
}

impl fmt::Debug for AccountAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ApiKey { .. } => f
                .debug_struct("ApiKey")
                .field("api_key", &"[REDACTED]")
                .finish(),
            Self::OidcSession => f.write_str("OidcSession"),
        }
    }
}

/// Single persisted or ephemeral account entry in the pool.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountRecord {
    pub id: String,
    pub label: String,
    pub auth: AccountAuth,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default = "default_priority")]
    pub priority: u32,
    #[serde(default = "default_weight")]
    pub weight: u32,
    #[serde(default)]
    pub proxy_url: Option<String>,
    #[serde(default)]
    pub api_base: Option<String>,
    #[serde(default)]
    pub console_base_url: Option<String>,
    #[serde(default = "default_source")]
    pub source: String,
    #[serde(default)]
    pub plan: Option<String>,
    #[serde(default)]
    pub workspace_name: Option<String>,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default = "default_created_at")]
    pub created_at: String,
}

impl AccountRecord {
    /// Normalize clamped fields (e.g. ensure `weight >= 1`).
    pub fn normalize(&mut self) {
        if self.weight == 0 {
            self.weight = 1;
        }
        if self.source.trim().is_empty() {
            self.source = "store".to_owned();
        }
        if self.created_at.trim().is_empty() {
            self.created_at = Utc::now().to_rfc3339();
        }
    }

    /// Whether this record should be persisted to `accounts.json`.
    pub fn is_persisted(&self) -> bool {
        self.source == "store"
    }
}

impl fmt::Debug for AccountRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_proxy = self.proxy_url.as_deref().map(redact_proxy_url);
        f.debug_struct("AccountRecord")
            .field("id", &self.id)
            .field("label", &self.label)
            .field("auth", &self.auth)
            .field("enabled", &self.enabled)
            .field("priority", &self.priority)
            .field("weight", &self.weight)
            .field("proxy_url", &redacted_proxy)
            .field("api_base", &self.api_base)
            .field("console_base_url", &self.console_base_url)
            .field("source", &self.source)
            .field("plan", &self.plan)
            .field("workspace_name", &self.workspace_name)
            .field("email", &self.email)
            .field("created_at", &self.created_at)
            .finish()
    }
}

/// Root JSON document stored in `accounts.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountStoreFile {
    #[serde(default = "default_store_version")]
    pub version: u32,
    #[serde(default)]
    pub routing_strategy: RoutingStrategy,
    #[serde(default)]
    pub accounts: Vec<AccountRecord>,
}

impl Default for AccountStoreFile {
    fn default() -> Self {
        Self {
            version: ACCOUNT_STORE_VERSION,
            routing_strategy: RoutingStrategy::default(),
            accounts: Vec::new(),
        }
    }
}

/// Generate a short unique account ID (`acc_<8-hex-uuid>`).
pub fn generate_account_id() -> String {
    let hex = Uuid::new_v4().simple().to_string();
    format!("acc_{}", &hex[..8])
}

/// Validate an optional HTTP(S) base URL (such as per-account `api_base` or `console_base_url`).
pub fn validate_http_base_url(raw: &str, field_name: &str) -> Result<String, ProxyError> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(ProxyError::InvalidRequest(format!(
            "`{field_name}` cannot be empty"
        )));
    }
    let parsed = Url::parse(trimmed).map_err(|err| {
        ProxyError::InvalidRequest(format!("Invalid `{field_name}` URL: {err}"))
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ProxyError::InvalidRequest(format!(
            "`{field_name}` must use http or https scheme"
        )));
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(ProxyError::InvalidRequest(format!(
            "`{field_name}` must include a non-empty host"
        )));
    }
    Ok(trimmed.to_owned())
}

/// Parse a comma-separated list of `key` or `key@proxy_url` entries from environment variables
/// (`MISERABLE_PROXY_ACCOUNTS` or `MISTRAL_VIBE_API_KEYS`).
pub fn parse_env_account_list(raw: &str) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    for entry in raw.split(',') {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((key_part, proxy_part)) = split_key_and_proxy(trimmed) {
            let key = key_part.trim();
            if key.is_empty() {
                continue;
            }
            match validate_proxy_url(proxy_part) {
                Ok(valid_proxy) => out.push((key.to_owned(), Some(valid_proxy))),
                Err(_) => {
                    tracing::warn!("skipping invalid proxy URL in env account seed entry");
                }
            }
        } else {
            out.push((trimmed.to_owned(), None));
        }
    }
    out
}

fn split_key_and_proxy(entry: &str) -> Option<(&str, &str)> {
    // Find the first `@` followed by a supported proxy scheme so passwords inside
    // `key@socks5h://user:pass@host:1080` are preserved intact.
    for (idx, ch) in entry.char_indices() {
        if ch == '@' {
            let rest = &entry[idx + 1..];
            let lower = rest.to_ascii_lowercase();
            if lower.starts_with("http://")
                || lower.starts_with("https://")
                || lower.starts_with("socks5://")
                || lower.starts_with("socks5h://")
            {
                return Some((&entry[..idx], rest));
            }
        }
    }
    None
}

/// Load `accounts.json` from `path`, returning `Ok(None)` if the file does not exist.
pub fn load_store(path: &Path) -> Result<Option<AccountStoreFile>, ProxyError> {
    if !path.exists() {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(path).map_err(|err| {
        ProxyError::Config(format!(
            "Failed to read accounts store `{}`: {err}",
            path.display()
        ))
    })?;
    let mut store: AccountStoreFile = serde_json::from_str(&raw).map_err(|err| {
        ProxyError::Config(format!(
            "Failed to parse accounts store `{}`: {err}",
            path.display()
        ))
    })?;
    for acc in &mut store.accounts {
        acc.normalize();
    }
    Ok(Some(store))
}

/// Atomically persist `store` to `path` (temp file in same directory + `sync_all` + rename).
///
/// On Unix platforms, parent directories are created with `0700` permissions and the store file
/// is created with `0600` permissions before writing any secret material.
pub fn save_store_atomic(path: &Path, store: &AccountStoreFile) -> Result<(), ProxyError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    std::fs::create_dir_all(parent).map_err(|err| {
        ProxyError::Config(format!(
            "Failed to create accounts directory `{}`: {err}",
            parent.display()
        ))
    })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
    }

    let mut rendered = serde_json::to_string_pretty(store).map_err(|err| {
        ProxyError::Config(format!("Failed to serialize accounts store: {err}"))
    })?;
    rendered.push('\n');

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("accounts.json");
    let tmp_path = parent.join(format!(".{file_name}.{}.tmp", Uuid::new_v4()));

    let write_res = (|| -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        file.write_all(rendered.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(ProxyError::Config(format!(
            "Failed to write temporary accounts file `{}`: {err}",
            tmp_path.display()
        )));
    }

    if let Err(err) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(ProxyError::Config(format!(
            "Failed to atomically replace accounts store `{}`: {err}",
            path.display()
        )));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_impl_redacts_api_key_and_proxy_password() {
        let record = AccountRecord {
            id: "acc_12345678".to_owned(),
            label: "Primary".to_owned(),
            auth: AccountAuth::ApiKey {
                api_key: "sk-super-secret-value-9999".to_owned(),
            },
            enabled: true,
            priority: 10,
            weight: 2,
            proxy_url: Some("socks5h://proxyuser:proxypass99@127.0.0.1:1080".to_owned()),
            api_base: None,
            console_base_url: None,
            source: "store".to_owned(),
            plan: Some("Pro".to_owned()),
            workspace_name: None,
            email: None,
            created_at: "2026-01-01T00:00:00Z".to_owned(),
        };

        let dbg = format!("{record:?}");
        assert!(!dbg.contains("sk-super-secret-value-9999"));
        assert!(!dbg.contains("proxypass99"));
        assert!(dbg.contains("[REDACTED]"));
        assert!(dbg.contains("socks5h://proxyuser:***@127.0.0.1:1080"));
    }

    #[test]
    fn atomic_save_and_load_roundtrip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nested").join("accounts.json");

        assert!(load_store(&path).expect("load missing").is_none());

        let store = AccountStoreFile {
            version: ACCOUNT_STORE_VERSION,
            routing_strategy: RoutingStrategy::PriorityFailover,
            accounts: vec![AccountRecord {
                id: generate_account_id(),
                label: "EU Account".to_owned(),
                auth: AccountAuth::ApiKey {
                    api_key: "sk-test-eu-key-123456".to_owned(),
                },
                enabled: true,
                priority: 50,
                weight: 0, // should normalize to 1 on load
                proxy_url: Some("http://127.0.0.1:8080".to_owned()),
                api_base: Some("https://api.eu.mistral.ai/v1".to_owned()),
                console_base_url: None,
                source: "store".to_owned(),
                plan: Some("Team".to_owned()),
                workspace_name: Some("EU WS".to_owned()),
                email: Some("dev@example.com".to_owned()),
                created_at: Utc::now().to_rfc3339(),
            }],
        };

        save_store_atomic(&path, &store).expect("save");
        let loaded = load_store(&path).expect("load").expect("some");
        assert_eq!(loaded.version, ACCOUNT_STORE_VERSION);
        assert_eq!(loaded.routing_strategy, RoutingStrategy::PriorityFailover);
        assert_eq!(loaded.accounts.len(), 1);
        assert_eq!(loaded.accounts[0].label, "EU Account");
        assert_eq!(loaded.accounts[0].weight, 1);
        assert_eq!(
            loaded.accounts[0].proxy_url.as_deref(),
            Some("http://127.0.0.1:8080")
        );
    }

    #[test]
    fn parses_env_account_list_with_authenticated_proxy() {
        let parsed = parse_env_account_list(
            "key_one, key_two@socks5h://alice:s3cr3t@127.0.0.1:1080, key_three@http://127.0.0.1:8080",
        );
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0], ("key_one".to_owned(), None));
        assert_eq!(
            parsed[1],
            (
                "key_two".to_owned(),
                Some("socks5h://alice:s3cr3t@127.0.0.1:1080".to_owned())
            )
        );
        assert_eq!(
            parsed[2],
            ("key_three".to_owned(), Some("http://127.0.0.1:8080".to_owned()))
        );
    }
}
