//! Configuration constants, defaults, and ~/.vibe/config.toml reading.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

/// Mistral Vibe version emulated in `User-Agent` and metadata.
pub const VIBE_VERSION: &str = "3.2.3";

/// Default Mistral API base URL (`vibe/core/config/_defaults.py`).
pub const DEFAULT_MISTRAL_API_BASE: &str = "https://api.mistral.ai/v1";

/// Default Mistral Console base URL (`vibe/core/config/_defaults.py`).
pub const DEFAULT_CONSOLE_BASE_URL: &str = "https://console.mistral.ai";

/// Default Mistral Vibe / Le Chat base URL (`vibe/core/config/_defaults.py`).
pub const DEFAULT_VIBE_BASE_URL: &str = "https://chat.mistral.ai";

/// Default Mistral API key environment variable name in upstream Mistral Vibe.
pub const DEFAULT_MISTRAL_API_ENV_KEY: &str = "MISTRAL_API_KEY";

/// Alternate env variable name supported by `miserable-proxy` (checked first alongside `MISTRAL_API_KEY`).
pub const VIBE_PROXY_API_ENV_KEY: &str = "MISTRAL_VIBE_API_KEY";

/// Default local listen host.
pub const DEFAULT_LISTEN_HOST: &str = "127.0.0.1";

/// Default local listen port.
pub const DEFAULT_LISTEN_PORT: u16 = 8787;

/// Default request timeout (matching Mistral Vibe's `DEFAULT_API_TIMEOUT = 720.0`).
pub const DEFAULT_API_TIMEOUT_SECS: u64 = 720;

/// Default stream idle timeout (matching Mistral Vibe's `DEFAULT_API_STREAM_IDLE_TIMEOUT = 300.0`).
pub const DEFAULT_STREAM_IDLE_TIMEOUT_SECS: u64 = 300;

/// Default maximum total retry elapsed time (`DEFAULT_API_RETRY_MAX_ELAPSED_TIME = 300.0`).
pub const DEFAULT_RETRY_MAX_ELAPSED_SECS: u64 = 300;

/// PEM client certificate presented to HTTPS servers that request mTLS.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct ClientCertificate {
    pub cert_file: PathBuf,
    pub key_file: Option<PathBuf>,
    pub key_password: Option<String>,
}

impl fmt::Debug for ClientCertificate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientCertificate")
            .field("cert_file", &self.cert_file)
            .field("key_file", &self.key_file)
            .field(
                "key_password",
                &self.key_password.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

/// Runtime configuration for the proxy server and CLI commands.
#[derive(Clone)]
pub struct ProxyConfig {
    /// Upstream Mistral API base URL (e.g. `https://api.mistral.ai/v1`).
    pub api_base: String,
    /// Mistral console base URL for browser sign-in and `/api/vibe/whoami`.
    pub console_base_url: String,
    /// Mistral Vibe web URL (`https://chat.mistral.ai`).
    pub vibe_base_url: String,
    /// Optional explicit API key passed via CLI flag.
    pub explicit_api_key: Option<String>,
    /// Optional bearer token required from downstream clients (Pi) if set.
    pub proxy_api_key: Option<String>,
    /// Custom path to `.env` file (in addition to `./.env` and `$VIBE_HOME/.env`).
    pub env_file: Option<PathBuf>,
    /// Custom Mistral Vibe home directory (defaults to `$VIBE_HOME` or `~/.vibe`).
    pub vibe_home: PathBuf,
    /// Path to persisted multi-account store (`accounts.json`).
    pub accounts_file: PathBuf,
    /// Optional directory containing static Web UI assets (`web-dist`).
    pub ui_dir: Option<PathBuf>,
    /// Optional explicit path for Pi `models.json` writes via `/api/admin/pi-config/write`.
    pub pi_models_path: Option<PathBuf>,
    /// OIDC rollout default when Vibe has not saved an auth mechanism.
    pub oidc_enabled: bool,
    /// Whether `--oidc` overrides Vibe's saved auth mechanism.
    pub force_oidc: bool,
    /// Overall HTTP request timeout.
    pub timeout: Duration,
    /// Per-chunk SSE stream idle timeout (`None` disables).
    pub stream_idle_timeout: Option<Duration>,
    /// Retry wall-clock budget (`Duration::ZERO` disables retries).
    pub retry_max_elapsed: Duration,
    /// Whether to normalize non-9-char `tool_call_id`s to 9 alphanumeric chars.
    pub normalize_tool_call_ids: bool,
    /// Whether to raise a reasoning request's `max_tokens` to the model's max output tokens.
    pub min_reasoning_max_tokens: bool,
    /// Seed and resolve offline model defaults when they are not listed upstream.
    pub enable_builtin_models: bool,
    /// Optional model override applied when requests omit or match a placeholder model.
    pub default_model: Option<String>,
    /// Extra headers appended to upstream Mistral requests.
    pub extra_headers: HashMap<String, String>,
    /// Emulated Mistral Vibe User-Agent string.
    pub user_agent: String,
    /// Whether to use the OS trust store in addition to bundled Mozilla roots.
    pub enable_system_trust_store: bool,
    /// Optional Vibe mTLS client certificate.
    pub client_certificate: Option<ClientCertificate>,
    /// Optional override for `browser_auth_allow_origin_rewrite` (split-horizon console).
    pub allow_origin_rewrite: bool,
    /// When true, do not replace `api_base` from `/api/vibe/whoami`.
    pub preserve_api_base: bool,
}

impl fmt::Debug for ProxyConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxyConfig")
            .field("api_base", &self.api_base)
            .field("console_base_url", &self.console_base_url)
            .field("vibe_base_url", &self.vibe_base_url)
            .field(
                "explicit_api_key",
                &self.explicit_api_key.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "proxy_api_key",
                &self.proxy_api_key.as_ref().map(|_| "[REDACTED]"),
            )
            .field("env_file", &self.env_file)
            .field("vibe_home", &self.vibe_home)
            .field("accounts_file", &self.accounts_file)
            .field("ui_dir", &self.ui_dir)
            .field("pi_models_path", &self.pi_models_path)
            .field("oidc_enabled", &self.oidc_enabled)
            .field("force_oidc", &self.force_oidc)
            .field("timeout", &self.timeout)
            .field("stream_idle_timeout", &self.stream_idle_timeout)
            .field("retry_max_elapsed", &self.retry_max_elapsed)
            .field("normalize_tool_call_ids", &self.normalize_tool_call_ids)
            .field("min_reasoning_max_tokens", &self.min_reasoning_max_tokens)
            .field("enable_builtin_models", &self.enable_builtin_models)
            .field("default_model", &self.default_model)
            .field("user_agent", &self.user_agent)
            .field("enable_system_trust_store", &self.enable_system_trust_store)
            .field("client_certificate", &self.client_certificate)
            .field("allow_origin_rewrite", &self.allow_origin_rewrite)
            .field("preserve_api_base", &self.preserve_api_base)
            .finish()
    }
}

impl ProxyConfig {
    /// Build a `ProxyConfig` using defaults, `$VIBE_HOME/config.toml` (if present), and env vars.
    pub fn load_default() -> Self {
        let vibe_home = resolve_vibe_home();
        let vibe_toml = load_vibe_config_toml(&vibe_home);

        let mut api_base = DEFAULT_MISTRAL_API_BASE.to_owned();
        let mut console_base_url = DEFAULT_CONSOLE_BASE_URL.to_owned();
        let mut vibe_base_url = DEFAULT_VIBE_BASE_URL.to_owned();
        let mut extra_headers = HashMap::new();
        let mut allow_origin_rewrite = false;
        let mut preserve_api_base = false;
        let mut enable_system_trust_store = false;
        let mut enable_builtin_models = true;
        let mut client_cert = None;
        let mut client_key = None;
        let mut client_key_passphrase = None;

        if let Some(cfg) = vibe_toml {
            if let Some(url) = cfg.console_base_url.filter(|s| !s.trim().is_empty()) {
                console_base_url = url;
            }
            if let Some(url) = cfg.vibe_base_url.filter(|s| !s.trim().is_empty()) {
                vibe_base_url = url;
            }
            if let Some(flag) = cfg.enable_system_trust_store {
                enable_system_trust_store = flag;
            }
            enable_builtin_models = cfg.enable_builtin_models.unwrap_or(true);
            client_cert = cfg.client_cert;
            client_key = cfg.client_key;
            client_key_passphrase = cfg.client_key_passphrase;
            if let Some(provider) = cfg
                .providers
                .into_iter()
                .find(|p| p.name == "mistral" || p.backend.as_deref() == Some("mistral"))
            {
                extra_headers = provider.resolved_headers(|name| std::env::var(name).ok());
                if let Some(base) = provider.api_base.filter(|s| !s.trim().is_empty()) {
                    api_base = base;
                }
                if let Some(burl) = provider
                    .browser_auth_base_url
                    .filter(|s| !s.trim().is_empty())
                {
                    console_base_url = burl;
                }
                if let Some(flag) = provider.browser_auth_allow_origin_rewrite {
                    allow_origin_rewrite = flag;
                }
                if let Some(flag) = provider.preserve_api_base {
                    preserve_api_base = flag;
                }
            }
        }

        if let Ok(env_base) = std::env::var("MISERABLE_PROXY_UPSTREAM") {
            if !env_base.trim().is_empty() {
                api_base = env_base;
            }
        }
        if let Ok(env_console) = std::env::var("MISERABLE_PROXY_CONSOLE_URL")
            .or_else(|_| std::env::var("VIBE_CUSTOM_CONSOLE_URL"))
        {
            if !env_console.trim().is_empty() {
                console_base_url = env_console;
            }
        }

        override_from_env(&mut client_cert, "VIBE_CLIENT_CERT");
        override_from_env(&mut client_key, "VIBE_CLIENT_KEY");
        override_from_env(&mut client_key_passphrase, "VIBE_CLIENT_KEY_PASSPHRASE");
        let client_certificate =
            client_certificate_config(client_cert, client_key, client_key_passphrase);

        let oidc_enabled = oidc_rollout_enabled(
            &std::env::var("VIBE_CLI_OIDC_ENABLED").unwrap_or_default(),
            cfg!(windows),
        );

        let accounts_file = default_accounts_file_path(&vibe_home);
        let ui_dir = std::env::var_os("MISERABLE_PROXY_UI_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);

        Self {
            api_base: api_base.trim_end_matches('/').to_owned(),
            console_base_url: console_base_url.trim_end_matches('/').to_owned(),
            vibe_base_url: vibe_base_url.trim_end_matches('/').to_owned(),
            explicit_api_key: None,
            proxy_api_key: std::env::var("MISERABLE_PROXY_API_KEY")
                .ok()
                .filter(|s| !s.trim().is_empty()),
            env_file: None,
            vibe_home,
            accounts_file,
            ui_dir,
            pi_models_path: None,
            oidc_enabled,
            force_oidc: false,
            timeout: Duration::from_secs(DEFAULT_API_TIMEOUT_SECS),
            stream_idle_timeout: Some(Duration::from_secs(DEFAULT_STREAM_IDLE_TIMEOUT_SECS)),
            retry_max_elapsed: Duration::from_secs(DEFAULT_RETRY_MAX_ELAPSED_SECS),
            normalize_tool_call_ids: true,
            min_reasoning_max_tokens: true,
            enable_builtin_models,
            default_model: None,
            extra_headers,
            user_agent: mistral_vibe_user_agent(),
            enable_system_trust_store,
            client_certificate,
            allow_origin_rewrite,
            preserve_api_base,
        }
    }

    /// Return the Mistral server origin without trailing `/v1` suffix (matching `_server_url_from_api_base`).
    pub fn server_origin(&self) -> String {
        server_origin_from_api_base(&self.api_base)
    }

    /// Return `{console_base_url}/api` for browser sign-in API calls.
    pub fn browser_auth_api_base_url(&self) -> String {
        format!("{}/api", self.console_base_url.trim_end_matches('/'))
    }

    /// Return the path to `$VIBE_HOME/.env`.
    pub fn vibe_env_file(&self) -> PathBuf {
        self.vibe_home.join(".env")
    }
}

/// Format Mistral Vibe's native Mistral backend User-Agent (`mistral-client-python/Mistral-Vibe/{version}`).
pub fn mistral_vibe_user_agent() -> String {
    format!("mistral-client-python/Mistral-Vibe/{VIBE_VERSION}")
}

fn oidc_rollout_enabled(value: &str, windows: bool) -> bool {
    match value.trim().to_ascii_lowercase().as_str() {
        "" => !windows,
        "0" | "false" | "no" | "off" => false,
        _ => true,
    }
}

fn override_from_env(value: &mut Option<String>, name: &str) {
    if let Some(env) = std::env::var_os(name) {
        *value = Some(env.to_string_lossy().into_owned());
    }
}

fn expand_home(path: &str) -> PathBuf {
    if path == "~" {
        return home_dir().unwrap_or_else(|| PathBuf::from(path));
    }
    if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        if let Some(home) = home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(path)
}

fn client_certificate_config(
    cert: Option<String>,
    key: Option<String>,
    passphrase: Option<String>,
) -> Option<ClientCertificate> {
    let cert = cert.filter(|v| !v.is_empty());
    let key = key.filter(|v| !v.is_empty());
    let passphrase = passphrase.filter(|v| !v.is_empty());
    let Some(cert) = cert else {
        if key.is_some() || passphrase.is_some() {
            tracing::warn!("client_key or client_key_passphrase is set without client_cert, so no client certificate is presented. Set client_cert too.");
        }
        return None;
    };
    for (name, path) in [
        ("client_cert", Some(cert.as_str())),
        ("client_key", key.as_deref()),
    ] {
        if path.is_some_and(|path| !expand_home(path).is_absolute()) {
            tracing::warn!("{name} is a relative path, which resolves against the folder the proxy was started from, not the config file. Use an absolute path.");
        }
    }
    Some(ClientCertificate {
        cert_file: expand_home(&cert),
        key_file: key.as_deref().map(expand_home),
        key_password: passphrase,
    })
}

/// Strip a trailing `/vN...` segment from an `api_base` URL, returning the server origin.
pub fn server_origin_from_api_base(api_base: &str) -> String {
    let trimmed = api_base.trim_end_matches('/');
    if let Ok(mut parsed) = url::Url::parse(trimmed) {
        let path = parsed.path().to_owned();
        if let Some(idx) = path.find("/v") {
            let rest = &path[idx + 2..];
            if rest.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                let prefix = &path[..idx];
                parsed.set_path(prefix);
                return parsed.as_str().trim_end_matches('/').to_owned();
            }
        }
    }
    trimmed.to_owned()
}

/// Resolve `$VIBE_HOME` (defaulting to `~/.vibe`), matching `vibe/utils/vibe_home.py`.
pub fn resolve_vibe_home() -> PathBuf {
    if let Some(dir) = std::env::var_os("VIBE_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".vibe")
}

/// Resolve the default persisted accounts file path:
/// 1. `$MISERABLE_PROXY_ACCOUNTS_FILE` if set and non-empty
/// 2. `$MISERABLE_PROXY_HOME/accounts.json` if set and non-empty
/// 3. `$VIBE_HOME/miserable-proxy/accounts.json`
pub fn default_accounts_file_path(vibe_home: &Path) -> PathBuf {
    if let Some(file) = std::env::var_os("MISERABLE_PROXY_ACCOUNTS_FILE").filter(|v| !v.is_empty())
    {
        return PathBuf::from(file);
    }
    if let Some(home) = std::env::var_os("MISERABLE_PROXY_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home).join("accounts.json");
    }
    vibe_home.join("miserable-proxy").join("accounts.json")
}

/// Resolve the current user's home directory across Windows, macOS, and Linux.
pub fn home_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }
    #[cfg(not(target_os = "windows"))]
    {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }
}

#[derive(Debug, Default, Deserialize)]
struct VibeConfigToml {
    #[serde(default)]
    console_base_url: Option<String>,
    #[serde(default)]
    vibe_base_url: Option<String>,
    #[serde(default)]
    enable_system_trust_store: Option<bool>,
    #[serde(default)]
    enable_builtin_models: Option<bool>,
    #[serde(default)]
    client_cert: Option<String>,
    #[serde(default)]
    client_key: Option<String>,
    #[serde(default)]
    client_key_passphrase: Option<String>,
    #[serde(default)]
    providers: Vec<VibeProviderToml>,
}

#[derive(Debug, Default, Deserialize)]
struct VibeProviderToml {
    #[serde(default)]
    name: String,
    #[serde(default)]
    api_base: Option<String>,
    #[serde(default)]
    backend: Option<String>,
    #[serde(default)]
    browser_auth_base_url: Option<String>,
    #[serde(default)]
    browser_auth_allow_origin_rewrite: Option<bool>,
    #[serde(default)]
    preserve_api_base: Option<bool>,
    #[serde(default)]
    extra_headers: HashMap<String, String>,
    #[serde(default)]
    env_http_headers: HashMap<String, String>,
}

impl VibeProviderToml {
    fn resolved_headers(
        &self,
        mut get_env: impl FnMut(&str) -> Option<String>,
    ) -> HashMap<String, String> {
        let mut headers = self.extra_headers.clone();
        for (name, var) in &self.env_http_headers {
            let valid_var = var
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
                && var.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
            if !valid_var || reqwest::header::HeaderName::from_bytes(name.as_bytes()).is_err() {
                tracing::warn!(header = %name, "Ignoring invalid env_http_headers mapping");
                continue;
            }
            let Some(value) = get_env(var) else { continue };
            let value = value.trim_matches([' ', '\t']);
            if value.is_empty() {
                continue;
            }
            if !value
                .bytes()
                .all(|b| b.is_ascii_graphic() || matches!(b, b' ' | b'\t'))
            {
                tracing::warn!(header = %name, "Ignoring invalid env_http_headers value");
                continue;
            }
            headers.retain(|key, _| !key.eq_ignore_ascii_case(name));
            headers.insert(name.clone(), value.to_owned());
        }
        headers
    }
}

fn load_vibe_config_toml(vibe_home: &Path) -> Option<VibeConfigToml> {
    let mut paths: Vec<_> = std::fs::read_dir(vibe_home.join("config.d"))
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension().is_some_and(|ext| ext == "toml")
                && path
                    .file_name()
                    .is_some_and(|name| !name.to_string_lossy().starts_with('.'))
                && path.is_file()
        })
        .collect();
    paths.sort_unstable();
    paths.push(vibe_home.join("config.toml"));

    let mut config = toml::Table::new();
    for path in paths {
        let Ok(raw) = std::fs::read(&path) else {
            continue;
        };
        let Some(layer) = decode_vibe_toml(&raw).and_then(|raw| raw.parse::<toml::Table>().ok())
        else {
            tracing::warn!(path = %path.display(), "Ignoring unreadable Vibe TOML");
            continue;
        };
        merge_vibe_config(&mut config, layer);
    }
    config.try_into().ok()
}

fn merge_vibe_config(target: &mut toml::Table, layer: toml::Table) {
    use toml::Value;
    for (key, value) in layer {
        match (target.get_mut(&key), value) {
            (Some(Value::Array(existing)), Value::Array(update)) if key == "providers" => {
                for provider in update {
                    let name = provider.get("name").and_then(Value::as_str);
                    let current = existing
                        .iter_mut()
                        .find(|p| name.is_some() && p.get("name").and_then(Value::as_str) == name);
                    if let Some(current) = current {
                        *current = provider;
                    } else {
                        existing.push(provider);
                    }
                }
            }
            (_, value) => {
                target.insert(key, value);
            }
        }
    }
}

fn decode_vibe_toml(raw: &[u8]) -> Option<std::borrow::Cow<'_, str>> {
    // UTF-32LE shares its first two BOM bytes with UTF-16LE.
    match raw {
        [0xff, 0xfe, 0, 0, rest @ ..] => decode_utf32(rest, u32::from_le_bytes).map(Into::into),
        [0, 0, 0xfe, 0xff, rest @ ..] => decode_utf32(rest, u32::from_be_bytes).map(Into::into),
        [0xff, 0xfe, rest @ ..] => String::from_utf16le(rest).ok().map(Into::into),
        [0xfe, 0xff, rest @ ..] => String::from_utf16be(rest).ok().map(Into::into),
        _ => std::str::from_utf8(raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(raw))
            .ok()
            .map(Into::into),
    }
}

fn decode_utf32(raw: &[u8], read: fn([u8; 4]) -> u32) -> Option<String> {
    let (units, remainder) = raw.as_chunks::<4>();
    if !remainder.is_empty() {
        return None;
    }
    units
        .iter()
        .map(|&unit| char::from_u32(read(unit)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_vibe_config_with_unicode_byte_order_marks() {
        let dir = tempfile::tempdir().unwrap();
        let toml = r#"vibe_base_url = "https://example.com/🦀""#;
        let utf16_le = toml.encode_utf16().flat_map(u16::to_le_bytes);
        let utf16_be = toml.encode_utf16().flat_map(u16::to_be_bytes);
        let utf32_le = toml.chars().flat_map(|ch| u32::from(ch).to_le_bytes());
        let utf32_be = toml.chars().flat_map(|ch| u32::from(ch).to_be_bytes());
        for bytes in [
            toml.as_bytes().to_vec(),
            [0xef, 0xbb, 0xbf].into_iter().chain(toml.bytes()).collect(),
            [0xff, 0xfe].into_iter().chain(utf16_le).collect(),
            [0xfe, 0xff].into_iter().chain(utf16_be).collect(),
            [0xff, 0xfe, 0, 0].into_iter().chain(utf32_le).collect(),
            [0, 0, 0xfe, 0xff].into_iter().chain(utf32_be).collect(),
        ] {
            std::fs::write(dir.path().join("config.toml"), &bytes).unwrap();
            let cfg = load_vibe_config_toml(dir.path()).expect("valid Vibe config");
            assert_eq!(cfg.vibe_base_url.as_deref(), Some("https://example.com/🦀"));
        }
    }

    #[test]
    fn provider_headers_use_valid_env_values_over_case_insensitive_static_matches() {
        let provider: VibeProviderToml = toml::from_str(
            "extra_headers = { X-Tenant = 'static', x-optional = 'fallback' }\n             env_http_headers = { x-tenant = 'TENANT', x-optional = 'MISSING', x-bad = 'BAD', 'bad name' = 'TENANT' }",
        )
        .unwrap();
        let headers = provider.resolved_headers(|name| match name {
            "TENANT" => Some("\t project\t9 \t".to_owned()),
            "BAD" => Some("injected\nheader".to_owned()),
            _ => None,
        });
        assert_eq!(
            headers,
            HashMap::from([
                ("x-tenant".to_owned(), "project\t9".to_owned()),
                ("x-optional".to_owned(), "fallback".to_owned()),
            ])
        );
    }

    #[test]
    fn merges_user_config_fragments_in_order_before_main_config() {
        let dir = tempfile::tempdir().unwrap();
        let fragments = dir.path().join("config.d");
        std::fs::create_dir(&fragments).unwrap();
        std::fs::write(
            fragments.join("20-second.toml"),
            "enable_builtin_models = false",
        )
        .unwrap();
        std::fs::write(fragments.join("10-first.toml"), "enable_builtin_models = true\n[[providers]]\nname = 'mistral'\napi_base = 'https://api.eu.mistral.ai/v1'\nextra_headers = { x-region = 'eu' }").unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "[[providers]]\nname = 'mistral'\nextra_headers = { x-project = 'main' }",
        )
        .unwrap();
        let cfg = load_vibe_config_toml(dir.path()).unwrap();
        assert_eq!(cfg.enable_builtin_models, Some(false));
        assert_eq!(cfg.providers.len(), 1);
        assert!(cfg.providers[0].api_base.is_none());
        assert!(!cfg.providers[0].extra_headers.contains_key("x-region"));
        assert_eq!(
            cfg.providers[0]
                .extra_headers
                .get("x-project")
                .map(String::as_str),
            Some("main")
        );
    }

    #[test]
    fn oidc_rollout_defaults_off_only_on_windows() {
        for (value, windows, other) in [
            ("", false, true),
            ("  ", false, true),
            ("1", true, true),
            (" OFF ", false, false),
            ("no", false, false),
            ("false", false, false),
            ("0", false, false),
        ] {
            assert_eq!(oidc_rollout_enabled(value, true), windows);
            assert_eq!(oidc_rollout_enabled(value, false), other);
        }
    }

    #[test]
    fn server_origin_strips_version_prefix() {
        assert_eq!(
            server_origin_from_api_base("https://api.mistral.ai/v1"),
            "https://api.mistral.ai"
        );
        assert_eq!(
            server_origin_from_api_base("https://api.eu.mistral.ai/v1/"),
            "https://api.eu.mistral.ai"
        );
        assert_eq!(
            server_origin_from_api_base("http://127.0.0.1:8080/proxy/v1"),
            "http://127.0.0.1:8080/proxy"
        );
        assert_eq!(
            server_origin_from_api_base("https://api.mistral.ai"),
            "https://api.mistral.ai"
        );
    }

    #[test]
    fn client_certificate_expands_home_and_redacts_passphrase() {
        let Some(home) = home_dir() else { return };
        let cert = client_certificate_config(
            Some("~/certs/client.pem".to_owned()),
            Some("~/certs/client.key".to_owned()),
            Some("secret".to_owned()),
        )
        .unwrap();
        assert_eq!(cert.cert_file, home.join("certs/client.pem"));
        assert_eq!(cert.key_file, Some(home.join("certs/client.key")));
        assert!(!format!("{cert:?}").contains("secret"));
        assert!(client_certificate_config(None, Some("key".to_owned()), None).is_none());
    }

    #[test]
    fn user_agent_matches_mistral_vibe() {
        assert_eq!(
            mistral_vibe_user_agent(),
            "mistral-client-python/Mistral-Vibe/3.2.3"
        );
    }
}
