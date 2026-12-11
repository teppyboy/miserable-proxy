//! Mistral Vibe authentication & credential resolution (API key, `.env`, OS keyring,
//! PKCE browser sign-in, CLI OIDC, and `/api/vibe/whoami`).

pub mod billing;
pub mod browser_sign_in;
pub mod dotenv;
pub mod keyring;
pub mod oidc;
mod oidc_store;
pub mod whoami;

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::config::{
    ClientCertificate, ProxyConfig, DEFAULT_MISTRAL_API_ENV_KEY, VIBE_PROXY_API_ENV_KEY,
};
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

/// Build a rustls-backed `reqwest::Client` honoring timeout, trust, mTLS, and redirect policy.
pub fn build_http_client(
    timeout: Duration,
    config: &ProxyConfig,
    follow_redirects: bool,
) -> Result<reqwest::Client, ProxyError> {
    build_http_client_with_proxy(timeout, config, follow_redirects, None)
}

/// Build a rustls-backed `reqwest::Client` honoring timeout, trust, mTLS, redirect policy,
/// and an optional explicit per-account HTTP/HTTPS/SOCKS5 proxy URL.
pub fn build_http_client_with_proxy(
    timeout: Duration,
    config: &ProxyConfig,
    follow_redirects: bool,
    proxy_url: Option<&str>,
) -> Result<reqwest::Client, ProxyError> {
    let mut builder = reqwest::Client::builder()
        .use_rustls_tls()
        .timeout(timeout)
        .tls_built_in_webpki_certs(true)
        .tls_built_in_native_certs(config.enable_system_trust_store);

    if let Some(certificate) = &config.client_certificate {
        match load_client_identity(certificate) {
            Ok(identity) => builder = builder.identity(identity),
            // Match Vibe: a bad optional identity is logged, and servers that do not ask for one still work.
            Err(err) => tracing::warn!(
                cert_file = %certificate.cert_file.display(),
                key_file = ?certificate.key_file,
                error = %err,
                "failed to load client certificate"
            ),
        }
    }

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

fn load_client_identity(certificate: &ClientCertificate) -> Result<reqwest::Identity, String> {
    use pkcs8::der::pem::PemLabel;

    let cert = std::fs::read(&certificate.cert_file)
        .map_err(|err| format!("failed to read client_cert: {err}"))?;
    let key = match &certificate.key_file {
        Some(path) => {
            std::fs::read(path).map_err(|err| format!("failed to read client_key: {err}"))?
        }
        None => cert.clone(),
    };
    let key = std::str::from_utf8(&key).map_err(|_| "client key is not PEM text".to_owned())?;
    let encrypted = pem_block(key, pkcs8::EncryptedPrivateKeyInfo::PEM_LABEL);
    let key = if let Some(encrypted) = encrypted {
        let password = certificate.key_password.as_deref().unwrap_or_default();
        let (_, document) = pkcs8::SecretDocument::from_pem(encrypted)
            .map_err(|err| format!("invalid encrypted client key: {err}"))?;
        let decrypted = pkcs8::EncryptedPrivateKeyInfo::try_from(document.as_bytes())
            .and_then(|key| key.decrypt(password))
            .map_err(|_| "failed to decrypt client key".to_owned())?;
        decrypted
            .to_pem(pkcs8::PrivateKeyInfo::PEM_LABEL, pkcs8::LineEnding::LF)
            .map_err(|err| format!("failed to decode decrypted client key: {err}"))?
            .to_string()
    } else {
        key.to_owned()
    };

    let mut pem = cert;
    if certificate.key_file.is_some() || encrypted.is_some() {
        pem.push(b'\n');
        pem.extend_from_slice(key.as_bytes());
    }
    reqwest::Identity::from_pem(&pem).map_err(|err| err.to_string())
}

fn pem_block<'a>(pem: &'a str, label: &str) -> Option<&'a str> {
    let begin = format!("-----BEGIN {label}-----");
    let end = format!("-----END {label}-----");
    let start = pem.find(&begin)?;
    let stop = pem[start..].find(&end)? + start + end.len();
    Some(&pem[start..stop])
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

#[derive(Clone, Copy, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum AuthMechanism {
    ApiKey,
    Oidc,
}

#[derive(serde::Deserialize)]
struct SavedAuthMechanism {
    mechanism: AuthMechanism,
}

fn auth_mechanism_path(config: &ProxyConfig) -> PathBuf {
    config.vibe_home.join("auth_mechanism.json")
}

fn saved_auth_mechanism(config: &ProxyConfig) -> Option<AuthMechanism> {
    let raw = std::fs::read_to_string(auth_mechanism_path(config)).ok()?;
    serde_json::from_str::<SavedAuthMechanism>(&raw)
        .ok()
        .map(|saved| saved.mechanism)
}

fn api_key_override(
    config: &ProxyConfig,
    get_env: &mut impl FnMut(&str) -> Option<String>,
) -> bool {
    config
        .explicit_api_key
        .as_deref()
        .is_some_and(|key| !key.trim().is_empty())
        || api_key_mode_requested(get_env)
        || [VIBE_PROXY_API_ENV_KEY, DEFAULT_MISTRAL_API_ENV_KEY]
            .into_iter()
            .any(|name| get_env(name).is_some_and(|key| !key.trim().is_empty()))
}

fn api_key_mode_requested(get_env: &mut impl FnMut(&str) -> Option<String>) -> bool {
    get_env("VIBE_AUTH_MECHANISM").is_some_and(|value| value.trim().eq_ignore_ascii_case("api_key"))
}

fn uses_oidc(config: &ProxyConfig, saved: Option<AuthMechanism>) -> bool {
    config.force_oidc
        || (!api_key_override(config, &mut |name| std::env::var(name).ok())
            && saved.map_or(config.oidc_enabled, |mode| {
                matches!(mode, AuthMechanism::Oidc)
            }))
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
        let http_client = build_http_client(config.timeout, &config, true)?;
        let no_redirect_http_client = build_http_client(config.timeout, &config, false)?;

        let oidc_config = match oidc::OidcConfig::from_env() {
            Ok(config) => Some(config),
            Err(err) if uses_oidc(&config, saved_auth_mechanism(&config)) => return Err(err),
            Err(_) => None,
        };
        let oidc_manager = oidc_config
            .map(|oidc_cfg| {
                oidc::OidcManager::new(
                    oidc_cfg,
                    no_redirect_http_client.clone(),
                    config.user_agent.clone(),
                )
                .with_store(&config.vibe_home, std::env::var("VIBE_TOKEN_STORE").ok())
            })
            .transpose()?;

        Ok(Self {
            inner: Arc::new(AuthManagerInner {
                config,
                http_client,
                no_redirect_http_client,
                oidc_manager,
            }),
        })
    }

    /// Whether the CLI's default login should use OIDC.
    pub fn uses_oidc(&self) -> bool {
        let cfg = &self.inner.config;
        uses_oidc(cfg, saved_auth_mechanism(cfg))
    }

    /// Resolve a credential for an outbound request to `target_url` in this order:
    /// 1. Explicit `--oidc`, or saved OIDC unless an API key was supplied by CLI/environment
    ///    or `VIBE_AUTH_MECHANISM=api_key` was set (the proxy is unattended)
    /// 2. Explicit CLI API key (`config.explicit_api_key`)
    /// 3. Process env (`MISTRAL_VIBE_API_KEY`, then `MISTRAL_API_KEY`)
    /// 4. Custom `config.env_file` (`MISTRAL_VIBE_API_KEY`, then `MISTRAL_API_KEY`)
    /// 5. `./.env` (`MISTRAL_VIBE_API_KEY`, then `MISTRAL_API_KEY`)
    /// 6. `$VIBE_HOME/.env` (`MISTRAL_VIBE_API_KEY`, then `MISTRAL_API_KEY`)
    /// 7. OS keyring (`ai.mistral.vibe`, fallback `vibe`: `MISTRAL_API_KEY`, then `MISTRAL_VIBE_API_KEY`)
    /// 8. An OIDC session when no mode is saved and API-key mode was not forced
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

        let saved = saved_auth_mechanism(cfg);
        if cfg.force_oidc
            || (matches!(saved, Some(AuthMechanism::Oidc)) && !api_key_override(cfg, &mut get_env))
        {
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

        // Do not let the rollout take precedence over existing API keys in files or keyring.
        if saved.is_none() && !api_key_mode_requested(&mut get_env) {
            if let Some(oidc) = &self.inner.oidc_manager {
                match oidc.load_tokens().await {
                    Ok(Some(_)) => return oidc.resolve(target_url).await,
                    Ok(None) => {}
                    Err(err) => {
                        tracing::debug!(%err, "No usable OIDC session in automatic credential lookup")
                    }
                }
            }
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
        self.save_auth_mechanism(AuthMechanism::ApiKey);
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
        if save_to_env_file.is_none() {
            self.save_auth_mechanism(AuthMechanism::ApiKey);
        }
        let whoami = self
            .best_effort_whoami(&make_api_key_credential(trimmed, CredentialSource::CliFlag))
            .await;

        Ok(LoginOutcome {
            kind: CredentialKind::ApiKey,
            storage_description,
            whoami,
        })
    }

    /// Run browser OIDC login and save the session in the active Vibe token store.
    pub async fn login_oidc(
        &self,
        open_browser: bool,
        on_url: impl FnOnce(&str),
    ) -> Result<LoginOutcome, ProxyError> {
        let (tokens, storage_description) = self
            .oidc_manager()?
            .login_browser(open_browser, on_url)
            .await?;
        self.oidc_login_outcome(tokens, storage_description).await
    }

    /// Run OIDC device-code login without needing a loopback callback.
    pub async fn login_oidc_device(
        &self,
        open_browser: bool,
        on_code: impl FnOnce(&str, &str),
    ) -> Result<LoginOutcome, ProxyError> {
        let (tokens, storage_description) = self
            .oidc_manager()?
            .login_device(open_browser, on_code)
            .await?;
        self.oidc_login_outcome(tokens, storage_description).await
    }

    async fn oidc_login_outcome(
        &self,
        tokens: oidc::OidcTokens,
        storage_description: String,
    ) -> Result<LoginOutcome, ProxyError> {
        if !self.oidc_manager()?.uses_memory_store() {
            self.save_auth_mechanism(AuthMechanism::Oidc);
        }
        let cred = tokens.to_resolved_credential();
        let whoami = self.best_effort_whoami(&cred).await;

        Ok(LoginOutcome {
            kind: CredentialKind::OidcIdToken,
            storage_description,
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

        let path = auth_mechanism_path(&self.inner.config);
        if let Some(err) = std::fs::remove_file(&path)
            .err()
            .filter(|err| err.kind() != std::io::ErrorKind::NotFound)
        {
            tracing::warn!(%err, path = %path.display(), "Could not clear saved Vibe auth mechanism");
        }
        Ok(())
    }

    fn save_auth_mechanism(&self, mechanism: AuthMechanism) {
        let path = auth_mechanism_path(&self.inner.config);
        let payload = match mechanism {
            AuthMechanism::ApiKey => {
                "{\"version\":1,\"mechanism\":\"api_key\",\"source\":\"explicit\"}\n"
            }
            AuthMechanism::Oidc => {
                "{\"version\":1,\"mechanism\":\"oidc\",\"source\":\"explicit\",\"ignore_shell_api_key\":true}\n"
            }
        };
        if let Err(err) = dotenv::write_private_file(&path, payload) {
            tracing::warn!(%err, "Could not save Vibe auth mechanism");
        }
    }

    fn oidc_manager(&self) -> Result<&oidc::OidcManager, ProxyError> {
        self.inner.oidc_manager.as_ref().ok_or_else(|| {
            ProxyError::Config(
                "OIDC configuration is invalid or incomplete; check VIBE_CLI_OIDC_* environment variables".to_owned(),
            )
        })
    }

    pub(crate) async fn resolve_oidc(
        &self,
        target_url: &str,
    ) -> Result<ResolvedCredential, ProxyError> {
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

pub(crate) fn make_api_key_credential(
    api_key: &str,
    source: CredentialSource,
) -> ResolvedCredential {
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
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    #[test]
    fn client_identity_loads_vibe_pem_layouts() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mtls");
        let cert = dir.join("client-cert.pem");
        let identity = |key_file: Option<PathBuf>, key_password: Option<&str>| {
            load_client_identity(&ClientCertificate {
                cert_file: cert.clone(),
                key_file,
                key_password: key_password.map(str::to_owned),
            })
        };
        let build = |identity| {
            reqwest::Client::builder()
                .use_rustls_tls()
                .identity(identity)
                .build()
                .unwrap();
        };

        build(identity(Some(dir.join("client-key.pem")), None).unwrap());
        build(
            identity(
                Some(dir.join("client-key.enc.pem")),
                Some("test-passphrase"),
            )
            .unwrap(),
        );
        assert!(identity(Some(dir.join("client-key.enc.pem")), Some("wrong")).is_err());

        let combined = tempfile::NamedTempFile::new().unwrap();
        let pem = [
            std::fs::read(&cert).unwrap(),
            std::fs::read(dir.join("client-key.pem")).unwrap(),
        ]
        .concat();
        std::fs::write(combined.path(), pem).unwrap();
        build(
            load_client_identity(&ClientCertificate {
                cert_file: combined.path().to_owned(),
                key_file: None,
                key_password: None,
            })
            .unwrap(),
        );
    }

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
    async fn saved_api_key_mechanism_beats_oidc_rollout() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("auth_mechanism.json"),
            r#"{"version":1,"mechanism":"api_key","source":"explicit"}"#,
        )
        .unwrap();
        let mut cfg = test_config(dir.path().to_owned());
        cfg.oidc_enabled = true;
        let mgr = AuthManager::new(cfg).unwrap();
        let resolved = mgr
            .resolve_with_overrides(
                "https://api.mistral.ai/v1/chat/completions",
                |key| (key == "MISTRAL_API_KEY").then(|| "env-key".to_owned()),
                None,
            )
            .await
            .unwrap();
        assert_eq!(resolved.kind, CredentialKind::ApiKey);
        assert_eq!(resolved.bearer_token, "env-key");
    }

    #[tokio::test]
    async fn unattended_api_key_overrides_saved_oidc() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("auth_mechanism.json"),
            r#"{"mechanism":"oidc","source":"explicit","ignore_shell_api_key":true}"#,
        )
        .unwrap();
        let resolve = async |flag: Option<&str>, env: &[(&str, &str)]| {
            let mut cfg = test_config(dir.path().to_owned());
            cfg.explicit_api_key = flag.map(str::to_owned);
            AuthManager::new(cfg)
                .unwrap()
                .resolve_with_overrides(
                    "https://api.mistral.ai/v1/models",
                    |key| {
                        env.iter()
                            .find(|(k, _)| *k == key)
                            .map(|(_, v)| (*v).to_owned())
                    },
                    None,
                )
                .await
                .unwrap()
        };
        assert_eq!(
            resolve(None, &[("MISTRAL_API_KEY", "shell-key")])
                .await
                .bearer_token,
            "shell-key"
        );
        assert_eq!(
            resolve(Some("cli-key"), &[("MISTRAL_API_KEY", "shell-key")])
                .await
                .bearer_token,
            "cli-key"
        );
        dotenv::upsert_dotenv_var(&dir.path().join(".env"), "MISTRAL_API_KEY", "file-key").unwrap();
        assert_eq!(
            resolve(None, &[("VIBE_AUTH_MECHANISM", "api_key")])
                .await
                .bearer_token,
            "file-key"
        );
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
        let outcome = mgr
            .login_api_key("sk-test-fallback", None)
            .await
            .expect("login");
        assert_eq!(outcome.kind, CredentialKind::ApiKey);
        assert!(outcome.storage_description.contains(".env"));
        assert_eq!(
            dotenv::read_dotenv_var(&vibe_home.join(".env"), "MISTRAL_API_KEY").as_deref(),
            Some("sk-test-fallback")
        );

        let mechanism_file = vibe_home.join("auth_mechanism.json");
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&mechanism_file).unwrap()).unwrap();
        assert_eq!(
            saved,
            serde_json::json!({"version": 1, "mechanism": "api_key", "source": "explicit"})
        );
        mgr.logout().await.expect("logout");
        assert!(!mechanism_file.exists());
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
