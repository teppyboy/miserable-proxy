//! Mistral Vibe authentication & credential resolution (API key, `.env`, OS keyring,
//! PKCE browser sign-in, CLI OIDC, and `/api/vibe/whoami`).

pub mod browser_sign_in;
pub mod dotenv;
pub mod keyring;
pub mod oidc;
pub mod whoami;

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::config::{ProxyConfig, DEFAULT_MISTRAL_API_ENV_KEY, VIBE_PROXY_API_ENV_KEY};
use crate::error::ProxyError;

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
#[derive(Clone)]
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

impl fmt::Debug for ResolvedCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedCredential")
            .field("kind", &self.kind)
            .field("bearer_token", &"[REDACTED]")
            .field("extra_headers", &self.extra_headers)
            .field("follow_redirects", &self.follow_redirects)
            .field("source", &self.source)
            .field("revision", &self.revision)
            .finish()
    }
}

/// Summary returned after an interactive or API-key login operation.
#[derive(Debug, Clone)]
pub struct LoginOutcome {
    pub kind: CredentialKind,
    pub storage_description: String,
    pub whoami: Option<whoami::WhoAmIResult>,
}

/// Build a rustls-backed `reqwest::Client` honoring timeout, OS trust store, and redirect policy.
pub fn build_http_client(
    timeout: Duration,
    enable_system_trust_store: bool,
    follow_redirects: bool,
) -> Result<reqwest::Client, ProxyError> {
    build_http_client_with_proxy(timeout, enable_system_trust_store, follow_redirects, None)
}

/// Build a rustls-backed `reqwest::Client` honoring timeout, OS trust store, redirect policy,
/// and an optional explicit per-account HTTP/HTTPS/SOCKS5 proxy URL.
pub fn build_http_client_with_proxy(
    timeout: Duration,
    enable_system_trust_store: bool,
    follow_redirects: bool,
    proxy_url: Option<&str>,
) -> Result<reqwest::Client, ProxyError> {
    let mut builder = reqwest::Client::builder()
        .use_rustls_tls()
        .timeout(timeout)
        .tls_built_in_webpki_certs(true)
        .tls_built_in_native_certs(enable_system_trust_store);

    if !follow_redirects {
        builder = builder.redirect(reqwest::redirect::Policy::none());
    }

    if let Some(raw_proxy) = proxy_url {
        let validated = crate::accounts::proxy::validate_proxy_url(raw_proxy)?;
        let proxy = reqwest::Proxy::all(&validated).map_err(|err| {
            ProxyError::InvalidRequest(format!(
                "Invalid proxy URL `{}`: {err}",
                crate::accounts::proxy::redact_proxy_url(&validated)
            ))
        })?;
        builder = builder.proxy(proxy);
    }

    builder
        .build()
        .map_err(|err| ProxyError::Config(format!("Failed to initialize HTTP client: {err}")))
}

/// Compute a non-secret SHA-256 hex digest uniquely identifying a credential revision.
pub fn credential_revision(
    kind: CredentialKind,
    bearer_token: &str,
    extra_headers: &[(String, String)],
) -> String {
    let mut hasher = Sha256::new();
    match kind {
        CredentialKind::ApiKey => hasher.update(b"api_key:"),
        CredentialKind::OidcIdToken => hasher.update(b"oidc_id_token:"),
    }
    hasher.update(bearer_token.as_bytes());
    for (k, v) in extra_headers {
        hasher.update(b"\n");
        hasher.update(k.as_bytes());
        hasher.update(b"=");
        hasher.update(v.as_bytes());
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

struct AuthManagerInner {
    config: ProxyConfig,
    http_client: reqwest::Client,
    no_redirect_http_client: reqwest::Client,
    oidc_manager: Option<oidc::OidcManager>,
}

/// Central authentication manager coordinating credential precedence, browser sign-in,
/// CLI OIDC sessions, `/api/vibe/whoami`, and logout.
#[derive(Clone)]
pub struct AuthManager {
    inner: Arc<AuthManagerInner>,
}

impl AuthManager {
    /// Construct a new `AuthManager` from `ProxyConfig`.
    pub fn new(config: ProxyConfig) -> Result<Self, ProxyError> {
        let http_client =
            build_http_client(config.timeout, config.enable_system_trust_store, true)?;
        let no_redirect_http_client =
            build_http_client(config.timeout, config.enable_system_trust_store, false)?;

        let oidc_manager = if config.oidc_enabled {
            let oidc_cfg = oidc::OidcConfig::from_env()?;
            Some(oidc::OidcManager::new(
                oidc_cfg,
                no_redirect_http_client.clone(),
                config.user_agent.clone(),
            ))
        } else {
            oidc::OidcConfig::from_env().ok().map(|oidc_cfg| {
                oidc::OidcManager::new(
                    oidc_cfg,
                    no_redirect_http_client.clone(),
                    config.user_agent.clone(),
                )
            })
        };

        Ok(Self {
            inner: Arc::new(AuthManagerInner {
                config,
                http_client,
                no_redirect_http_client,
                oidc_manager,
            }),
        })
    }

    /// Resolve a credential for an outbound request to `target_url` following Mistral Vibe
    /// precedence:
    /// 1. Forced OIDC (`config.oidc_enabled`)
    /// 2. Explicit CLI API key (`config.explicit_api_key`)
    /// 3. Process env (`MISTRAL_VIBE_API_KEY`, then `MISTRAL_API_KEY`)
    /// 4. Custom `config.env_file` (`MISTRAL_VIBE_API_KEY`, then `MISTRAL_API_KEY`)
    /// 5. `./.env` (`MISTRAL_VIBE_API_KEY`, then `MISTRAL_API_KEY`)
    /// 6. `$VIBE_HOME/.env` (`MISTRAL_VIBE_API_KEY`, then `MISTRAL_API_KEY`)
    /// 7. OS keyring (`ai.mistral.vibe`, fallback `vibe`: `MISTRAL_API_KEY`, then `MISTRAL_VIBE_API_KEY`)
    /// 8. Stored OIDC session in OS keyring (`ai.mistral.vibe.oidc`)
    pub async fn resolve(&self, target_url: &str) -> Result<ResolvedCredential, ProxyError> {
        let cwd_env = std::env::current_dir().ok().map(|d| d.join(".env"));
        self.resolve_with_overrides(
            target_url,
            |var| std::env::var(var).ok(),
            cwd_env.as_deref(),
        )
        .await
    }

    async fn resolve_with_overrides<F>(
        &self,
        target_url: &str,
        mut get_env: F,
        cwd_env_path: Option<&Path>,
    ) -> Result<ResolvedCredential, ProxyError>
    where
        F: FnMut(&str) -> Option<String>,
    {
        let cfg = &self.inner.config;

        // 1. Forced OIDC mode.
        if cfg.oidc_enabled {
            return self.resolve_oidc(target_url).await;
        }

        // 2. Explicit CLI flag (`--api-key`).
        if let Some(key) = cfg
            .explicit_api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Ok(make_api_key_credential(key, CredentialSource::CliFlag));
        }

        // 3. Process environment variables (`MISTRAL_VIBE_API_KEY`, then `MISTRAL_API_KEY`).
        for var in [VIBE_PROXY_API_ENV_KEY, DEFAULT_MISTRAL_API_ENV_KEY] {
            if let Some(key) = get_env(var)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
            {
                return Ok(make_api_key_credential(
                    &key,
                    CredentialSource::EnvVar(var.to_owned()),
                ));
            }
        }

        // 4. Custom `--env-file` if configured.
        if let Some(env_file) = cfg.env_file.as_deref() {
            if let Some((var, key)) = read_api_key_from_dotenv(env_file) {
                return Ok(make_api_key_credential(
                    &key,
                    CredentialSource::LocalDotEnv {
                        path: env_file.to_path_buf(),
                        var,
                    },
                ));
            }
        }

        // 5. `./.env` in the current working directory.
        if let Some(cwd_env) = cwd_env_path {
            let same_as_custom = cfg.env_file.as_deref().is_some_and(|p| p == cwd_env);
            if !same_as_custom {
                if let Some((var, key)) = read_api_key_from_dotenv(cwd_env) {
                    return Ok(make_api_key_credential(
                        &key,
                        CredentialSource::LocalDotEnv {
                            path: cwd_env.to_path_buf(),
                            var,
                        },
                    ));
                }
            }
        }

        // 6. `$VIBE_HOME/.env`.
        let vibe_env = cfg.vibe_env_file();
        if let Some((var, key)) = read_api_key_from_dotenv(&vibe_env) {
            return Ok(make_api_key_credential(
                &key,
                CredentialSource::VibeDotEnv {
                    path: vibe_env,
                    var,
                },
            ));
        }

        // 7. OS Keyring (`ai.mistral.vibe`, fallback `vibe`): `MISTRAL_API_KEY`, then `MISTRAL_VIBE_API_KEY`.
        for account in [DEFAULT_MISTRAL_API_ENV_KEY, VIBE_PROXY_API_ENV_KEY] {
            match keyring::get_api_key(account).await {
                Ok(Some((service, key))) => {
                    return Ok(make_api_key_credential(
                        &key,
                        CredentialSource::OsKeyring {
                            service,
                            account: account.to_owned(),
                        },
                    ));
                }
                Ok(None) => {}
                Err(err) => {
                    tracing::debug!(account, error = %err, "OS keyring lookup failed; continuing fallback");
                }
            }
        }

        // 8. Existing OIDC session in OS keyring.
        if let Ok(Some(_)) = keyring::get_oidc_tokens_json().await {
            return self.resolve_oidc(target_url).await;
        }

        // 9. Nothing found -> helpful instructions.
        Err(ProxyError::AuthRequired(
            "No Mistral credentials found. Set `MISTRAL_VIBE_API_KEY` or `MISTRAL_API_KEY`, \
             or run `miserable-proxy login` to authenticate with Mistral Vibe."
                .to_owned(),
        ))
    }

    /// Notify the auth manager of an upstream HTTP 401 for `observed_revision`.
    ///
    /// For OIDC sessions, attempts a single-flight token refresh (guarded by a 120s cooldown)
    /// and returns `Ok(true)` if the caller should retry. For static API keys, returns `Ok(false)`.
    pub async fn on_unauthorized(&self, observed_revision: &str) -> Result<bool, ProxyError> {
        if let Some(oidc_mgr) = &self.inner.oidc_manager {
            return oidc_mgr.on_unauthorized(observed_revision).await;
        }
        Ok(false)
    }

    /// Fetch `/api/vibe/whoami` (or `/api/vibe/account-context` for OIDC) for the active credential.
    pub async fn whoami(&self) -> Result<whoami::WhoAmIResult, ProxyError> {
        let cred = self.resolve(&self.inner.config.console_base_url).await?;
        let client = if cred.follow_redirects {
            &self.inner.http_client
        } else {
            &self.inner.no_redirect_http_client
        };
        whoami::fetch_whoami(
            client,
            &self.inner.config.console_base_url,
            &cred,
            &self.inner.config.user_agent,
        )
        .await
    }

    /// Run Mistral Vibe PKCE browser sign-in and persist the resulting API key to OS keyring
    /// (removing any stale `$VIBE_HOME/.env` entry on success, or falling back to `$VIBE_HOME/.env`
    /// if the OS keyring is unavailable).
    pub async fn login_browser(
        &self,
        open_browser: bool,
        on_url: impl FnOnce(&str),
    ) -> Result<LoginOutcome, ProxyError> {
        let cfg = &self.inner.config;
        let client = browser_sign_in::BrowserSignInClient::new(
            self.inner.no_redirect_http_client.clone(),
            cfg.console_base_url.clone(),
            cfg.user_agent.clone(),
            cfg.allow_origin_rewrite,
        );

        let api_key = client.authenticate(open_browser, on_url).await?;
        let storage_description = self.persist_api_key(&api_key, None).await?;
        let whoami = self
            .best_effort_whoami(&make_api_key_credential(
                &api_key,
                CredentialSource::OsKeyring {
                    service: keyring::VIBE_KEYRING_SERVICE.to_owned(),
                    account: DEFAULT_MISTRAL_API_ENV_KEY.to_owned(),
                },
            ))
            .await;

        Ok(LoginOutcome {
            kind: CredentialKind::ApiKey,
            storage_description,
            whoami,
        })
    }

    /// Store a user-provided Mistral API key in `save_to_env_file` (if given), or in the OS
    /// keyring with automatic fallback to `$VIBE_HOME/.env`.
    pub async fn login_api_key(
        &self,
        api_key: &str,
        save_to_env_file: Option<&Path>,
    ) -> Result<LoginOutcome, ProxyError> {
        let trimmed = api_key.trim();
        if trimmed.is_empty() {
            return Err(ProxyError::InvalidRequest(
                "API key cannot be empty".to_owned(),
            ));
        }

        let storage_description = self.persist_api_key(trimmed, save_to_env_file).await?;
        let whoami = self
            .best_effort_whoami(&make_api_key_credential(trimmed, CredentialSource::CliFlag))
            .await;

        Ok(LoginOutcome {
            kind: CredentialKind::ApiKey,
            storage_description,
            whoami,
        })
    }

    /// Run interactive CLI OIDC login and store the resulting session in `ai.mistral.vibe.oidc`.
    pub async fn login_oidc(
        &self,
        open_browser: bool,
        on_url: impl FnOnce(&str),
    ) -> Result<LoginOutcome, ProxyError> {
        let oidc_mgr = self.oidc_manager()?;
        let tokens = oidc_mgr.login(open_browser, on_url).await?;
        let cred = tokens.to_resolved_credential();
        let whoami = self.best_effort_whoami(&cred).await;

        Ok(LoginOutcome {
            kind: CredentialKind::OidcIdToken,
            storage_description: format!(
                "OS keyring ({} / {})",
                keyring::VIBE_OIDC_KEYRING_SERVICE,
                keyring::VIBE_OIDC_TOKENS_ACCOUNT
            ),
            whoami,
        })
    }

    /// Revoke any stored OIDC session and remove persisted API keys from OS keyring and
    /// `$VIBE_HOME/.env`.
    pub async fn logout(&self) -> Result<(), ProxyError> {
        if let Some(oidc_mgr) = &self.inner.oidc_manager {
            if let Err(err) = oidc_mgr.logout().await {
                tracing::warn!(error = %err, "OIDC logout encountered an error");
            }
        } else {
            let _ = keyring::delete_oidc_tokens_json().await;
        }

        for account in [DEFAULT_MISTRAL_API_ENV_KEY, VIBE_PROXY_API_ENV_KEY] {
            if let Err(err) = keyring::delete_api_key(account).await {
                tracing::warn!(account, error = %err, "Failed to delete API key from OS keyring");
            }
        }

        let vibe_env = self.inner.config.vibe_env_file();
        for var in [DEFAULT_MISTRAL_API_ENV_KEY, VIBE_PROXY_API_ENV_KEY] {
            let _ = dotenv::remove_dotenv_var(&vibe_env, var)?;
        }

        Ok(())
    }

    fn oidc_manager(&self) -> Result<&oidc::OidcManager, ProxyError> {
        self.inner.oidc_manager.as_ref().ok_or_else(|| {
            ProxyError::Config(
                "OIDC configuration is invalid or incomplete; check VIBE_CLI_OIDC_* environment variables".to_owned(),
            )
        })
    }

    async fn resolve_oidc(&self, target_url: &str) -> Result<ResolvedCredential, ProxyError> {
        let oidc_mgr = self.oidc_manager()?;
        oidc_mgr.resolve(target_url).await
    }

    async fn persist_api_key(
        &self,
        api_key: &str,
        save_to_env_file: Option<&Path>,
    ) -> Result<String, ProxyError> {
        if let Some(path) = save_to_env_file {
            dotenv::upsert_dotenv_var(path, DEFAULT_MISTRAL_API_ENV_KEY, api_key)?;
            return Ok(format!(
                "{} ({DEFAULT_MISTRAL_API_ENV_KEY})",
                path.display()
            ));
        }

        let vibe_env = self.inner.config.vibe_env_file();
        match keyring::set_api_key(DEFAULT_MISTRAL_API_ENV_KEY, api_key).await {
            Ok(()) => {
                // Remove stale key from `$VIBE_HOME/.env` when keyring storage succeeds.
                if let Err(err) = dotenv::remove_dotenv_var(&vibe_env, DEFAULT_MISTRAL_API_ENV_KEY)
                {
                    tracing::debug!(error = %err, "Could not clean stale $VIBE_HOME/.env entry");
                }
                Ok(format!(
                    "OS keyring ({} / {DEFAULT_MISTRAL_API_ENV_KEY})",
                    keyring::VIBE_KEYRING_SERVICE
                ))
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    path = %vibe_env.display(),
                    "OS keyring unavailable; falling back to $VIBE_HOME/.env"
                );
                dotenv::upsert_dotenv_var(&vibe_env, DEFAULT_MISTRAL_API_ENV_KEY, api_key)?;
                Ok(format!(
                    "{} ({DEFAULT_MISTRAL_API_ENV_KEY})",
                    vibe_env.display()
                ))
            }
        }
    }

    async fn best_effort_whoami(&self, cred: &ResolvedCredential) -> Option<whoami::WhoAmIResult> {
        let client = if cred.follow_redirects {
            &self.inner.http_client
        } else {
            &self.inner.no_redirect_http_client
        };
        match whoami::fetch_whoami(
            client,
            &self.inner.config.console_base_url,
            cred,
            &self.inner.config.user_agent,
        )
        .await
        {
            Ok(info) => Some(info),
            Err(err) => {
                tracing::debug!(error = %err, "Best-effort whoami lookup failed after login");
                None
            }
        }
    }
}

pub(crate) fn make_api_key_credential(api_key: &str, source: CredentialSource) -> ResolvedCredential {
    let revision = credential_revision(CredentialKind::ApiKey, api_key, &[]);
    ResolvedCredential {
        kind: CredentialKind::ApiKey,
        bearer_token: api_key.to_owned(),
        extra_headers: Vec::new(),
        follow_redirects: true,
        source,
        revision,
    }
}

fn read_api_key_from_dotenv(path: &Path) -> Option<(String, String)> {
    for var in [VIBE_PROXY_API_ENV_KEY, DEFAULT_MISTRAL_API_ENV_KEY] {
        if let Some(val) = dotenv::read_dotenv_var(path, var) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some((var.to_owned(), trimmed.to_owned()));
            }
        }
    }
    None
}

#[cfg(test)]
pub(crate) async fn test_env_lock() -> tokio::sync::MutexGuard<'static, ()> {
    use std::sync::OnceLock;
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(())).lock().await
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn test_config(vibe_home: PathBuf) -> ProxyConfig {
        let mut cfg = ProxyConfig::load_default();
        cfg.vibe_home = vibe_home;
        cfg.oidc_enabled = false;
        cfg.explicit_api_key = None;
        cfg.env_file = None;
        cfg
    }

    #[test]
    fn resolved_credential_debug_redacts_bearer_token() {
        let cred = make_api_key_credential("sk-super-secret-token", CredentialSource::CliFlag);
        let dbg = format!("{cred:?}");
        assert!(!dbg.contains("sk-super-secret-token"));
        assert!(dbg.contains("[REDACTED]"));
        assert_eq!(cred.revision.len(), 64);
    }

    #[tokio::test]
    async fn credential_resolution_precedence_matches_spec() {
        let _guard = test_env_lock().await;
        let prev_kr = std::env::var_os("VIBE_TEST_DISABLE_KEYRING");
        std::env::set_var("VIBE_TEST_DISABLE_KEYRING", "1");

        let dir = tempfile::tempdir().expect("tempdir");
        let vibe_home = dir.path().join("vibe_home");
        let cwd_env = dir.path().join("cwd.env");
        let custom_env = dir.path().join("custom.env");

        dotenv::upsert_dotenv_var(&vibe_home.join(".env"), "MISTRAL_API_KEY", "vibe-home-key")
            .expect("write vibe env");
        dotenv::upsert_dotenv_var(&cwd_env, "MISTRAL_API_KEY", "cwd-key").expect("write cwd env");
        dotenv::upsert_dotenv_var(&custom_env, "MISTRAL_VIBE_API_KEY", "custom-vibe-key")
            .expect("write custom env");

        // 1. CLI flag beats everything.
        let mut cfg = test_config(vibe_home.clone());
        cfg.explicit_api_key = Some("cli-flag-key".to_owned());
        cfg.env_file = Some(custom_env.clone());
        let mgr = AuthManager::new(cfg).expect("mgr");
        let env_map = HashMap::from([
            ("MISTRAL_VIBE_API_KEY", "env-vibe-key"),
            ("MISTRAL_API_KEY", "env-mistral-key"),
        ]);
        let resolved = mgr
            .resolve_with_overrides(
                "https://api.mistral.ai/v1/chat/completions",
                |k| env_map.get(k).map(|v| (*v).to_owned()),
                Some(&cwd_env),
            )
            .await
            .expect("cli");
        assert_eq!(resolved.bearer_token, "cli-flag-key");
        assert_eq!(resolved.source, CredentialSource::CliFlag);

        // 2. Process env MISTRAL_VIBE_API_KEY beats MISTRAL_API_KEY and .env files.
        let mut cfg = test_config(vibe_home.clone());
        cfg.env_file = Some(custom_env.clone());
        let mgr = AuthManager::new(cfg).expect("mgr");
        let resolved = mgr
            .resolve_with_overrides(
                "https://api.mistral.ai/v1/chat/completions",
                |k| env_map.get(k).map(|v| (*v).to_owned()),
                Some(&cwd_env),
            )
            .await
            .expect("env vibe");
        assert_eq!(resolved.bearer_token, "env-vibe-key");
        assert_eq!(
            resolved.source,
            CredentialSource::EnvVar("MISTRAL_VIBE_API_KEY".to_owned())
        );

        // 3. Process env MISTRAL_API_KEY when MISTRAL_VIBE_API_KEY absent.
        let env_mistral_only = HashMap::from([("MISTRAL_API_KEY", "env-mistral-key")]);
        let resolved = mgr
            .resolve_with_overrides(
                "https://api.mistral.ai/v1/chat/completions",
                |k| env_mistral_only.get(k).map(|v| (*v).to_owned()),
                Some(&cwd_env),
            )
            .await
            .expect("env mistral");
        assert_eq!(resolved.bearer_token, "env-mistral-key");
        assert_eq!(
            resolved.source,
            CredentialSource::EnvVar("MISTRAL_API_KEY".to_owned())
        );

        // 4. Custom config.env_file beats ./.env and $VIBE_HOME/.env.
        let empty_env: HashMap<&str, &str> = HashMap::new();
        let resolved = mgr
            .resolve_with_overrides(
                "https://api.mistral.ai/v1/chat/completions",
                |k| empty_env.get(k).map(|v| (*v).to_owned()),
                Some(&cwd_env),
            )
            .await
            .expect("custom env");
        assert_eq!(resolved.bearer_token, "custom-vibe-key");
        assert_eq!(
            resolved.source,
            CredentialSource::LocalDotEnv {
                path: custom_env.clone(),
                var: "MISTRAL_VIBE_API_KEY".to_owned(),
            }
        );

        // 5. ./.env beats $VIBE_HOME/.env when no custom env_file.
        let mgr_no_custom = AuthManager::new(test_config(vibe_home.clone())).expect("mgr");
        let resolved = mgr_no_custom
            .resolve_with_overrides(
                "https://api.mistral.ai/v1/chat/completions",
                |k| empty_env.get(k).map(|v| (*v).to_owned()),
                Some(&cwd_env),
            )
            .await
            .expect("cwd env");
        assert_eq!(resolved.bearer_token, "cwd-key");
        assert_eq!(
            resolved.source,
            CredentialSource::LocalDotEnv {
                path: cwd_env.clone(),
                var: "MISTRAL_API_KEY".to_owned(),
            }
        );

        // 6. $VIBE_HOME/.env used when ./.env absent.
        let resolved = mgr_no_custom
            .resolve_with_overrides(
                "https://api.mistral.ai/v1/chat/completions",
                |k| empty_env.get(k).map(|v| (*v).to_owned()),
                None,
            )
            .await
            .expect("vibe home env");
        assert_eq!(resolved.bearer_token, "vibe-home-key");
        assert_eq!(
            resolved.source,
            CredentialSource::VibeDotEnv {
                path: vibe_home.join(".env"),
                var: "MISTRAL_API_KEY".to_owned(),
            }
        );

        // 7. Missing everywhere returns AuthRequired with helpful message.
        let empty_home = dir.path().join("empty_home");
        let mgr_empty = AuthManager::new(test_config(empty_home)).expect("mgr");
        let err = mgr_empty
            .resolve_with_overrides(
                "https://api.mistral.ai/v1/chat/completions",
                |k| empty_env.get(k).map(|v| (*v).to_owned()),
                None,
            )
            .await
            .expect_err("auth required");
        match err {
            ProxyError::AuthRequired(msg) => {
                assert!(msg.contains("MISTRAL_VIBE_API_KEY"));
                assert!(msg.contains("MISTRAL_API_KEY"));
                assert!(msg.contains("miserable-proxy login"));
            }
            other => panic!("expected AuthRequired, got {other:?}"),
        }

        match prev_kr {
            Some(v) => std::env::set_var("VIBE_TEST_DISABLE_KEYRING", v),
            None => std::env::remove_var("VIBE_TEST_DISABLE_KEYRING"),
        }
    }

    #[tokio::test]
    async fn login_api_key_falls_back_to_vibe_dotenv_when_keyring_disabled_and_logout_cleans_it() {
        let _guard = test_env_lock().await;
        let prev_kr = std::env::var_os("VIBE_TEST_DISABLE_KEYRING");
        std::env::set_var("VIBE_TEST_DISABLE_KEYRING", "1");

        let dir = tempfile::tempdir().expect("tempdir");
        let vibe_home = dir.path().join("vibe_home");
        let mut cfg = test_config(vibe_home.clone());
        // Point console_base_url to an unroutable local port so best-effort whoami fails fast.
        cfg.console_base_url = "http://127.0.0.1:1".to_owned();
        cfg.timeout = Duration::from_millis(200);

        let mgr = AuthManager::new(cfg).expect("mgr");
        let outcome = mgr.login_api_key("sk-test-fallback", None).await.expect("login");
        assert_eq!(outcome.kind, CredentialKind::ApiKey);
        assert!(outcome.storage_description.contains(".env"));
        assert_eq!(
            dotenv::read_dotenv_var(&vibe_home.join(".env"), "MISTRAL_API_KEY").as_deref(),
            Some("sk-test-fallback")
        );

        mgr.logout().await.expect("logout");
        assert_eq!(
            dotenv::read_dotenv_var(&vibe_home.join(".env"), "MISTRAL_API_KEY"),
            None
        );

        match prev_kr {
            Some(v) => std::env::set_var("VIBE_TEST_DISABLE_KEYRING", v),
            None => std::env::remove_var("VIBE_TEST_DISABLE_KEYRING"),
        }
    }
}
