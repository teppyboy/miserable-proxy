//! Mistral Vibe CLI OIDC authentication, JWT/JWKS verification, token refresh,
//! workspace/tenant discovery, origin allowlist enforcement, and RFC 7009 revocation.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use jsonwebtoken::jwk::{Jwk, JwkSet, PublicKeyUse};
use jsonwebtoken::{decode, decode_header, Algorithm, DecodingKey, Validation};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use url::{Host, Url};

use crate::auth::browser_sign_in::generate_pkce_pair;
use crate::auth::{
    credential_revision, oidc_store::OidcStore, CredentialKind, CredentialSource,
    ResolvedCredential,
};
use crate::error::{parse_upstream_error_body, ProxyError};

/// Default OIDC issuer for Mistral Vibe CLI.
pub const DEFAULT_OIDC_ISSUER: &str = "https://auth.mistral.ai";

/// Default loopback redirect URI for CLI OIDC login.
pub const DEFAULT_OIDC_REDIRECT_URI: &str = "http://127.0.0.1:8766/callback";

/// Default OIDC scope requested during CLI login.
pub const DEFAULT_OIDC_SCOPE: &str = "openid offline_access email profile";

/// Proactive token refresh lead time in seconds.
const PROACTIVE_REFRESH_MARGIN_SECS: f64 = 30.0;

/// Minimum interval between 401-triggered refreshes to avoid infinite refresh loops.
const UNAUTHORIZED_REFRESH_COOLDOWN: Duration = Duration::from_secs(120);

/// Timeout waiting for the user to complete OIDC login in the browser.
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);

/// Maximum HTTP request head size accepted by the loopback callback listener.
const MAX_CALLBACK_REQUEST_BYTES: usize = 16 * 1024;

/// Maximum pages to fetch when enumerating user workspaces.
const MAX_WORKSPACE_PAGES: usize = 20;

/// Page size used for `/v1/users/me/workspaces`.
const WORKSPACE_PAGE_LIMIT: usize = 100;

/// Tenant header for the Mistral organization ID.
pub const HEADER_EXTERNAL_ORG_ID: &str = "x-external-organization-id";

/// Tenant header for the Mistral workspace ID.
pub const HEADER_EXTERNAL_WORKSPACE_ID: &str = "x-external-workspace-id";

/// Built-in OIDC client registration matching Mistral Vibe.
#[derive(Debug, Clone, Copy)]
struct BuiltinOidcRegistration {
    issuer: &'static str,
    client_id: &'static str,
    audience: &'static str,
    web_origins: &'static [&'static str],
    regional_api_origins: &'static [&'static str],
}

const BUILTIN_REGISTRATIONS: &[BuiltinOidcRegistration] = &[
    BuiltinOidcRegistration {
        issuer: "https://auth.mistral.ai",
        client_id: "829da7e7-628f-4795-829a-8cca609c76d4",
        audience: "https://api.mistral.ai",
        web_origins: &["https://chat.mistral.ai", "https://console.mistral.ai"],
        regional_api_origins: &["https://api.eu.mistral.ai", "https://api.us.mistral.ai"],
    },
    BuiltinOidcRegistration {
        issuer: "https://auth.globalaegis.net",
        client_id: "3484b11e-2029-4a52-b289-dc826fc03c00",
        audience: "https://api.globalaegis.net",
        web_origins: &[
            "https://chat.globalaegis.net",
            "https://console.globalaegis.net",
        ],
        regional_api_origins: &["https://api.eu.globalaegis.net"],
    },
];

/// Validated OIDC configuration resolved from environment variables and built-in registrations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OidcConfig {
    pub issuer: String,
    pub client_id: String,
    pub audience: String,
    pub redirect_uri: String,
    pub scope: String,
    pub web_origins: Vec<String>,
    pub organization_id: Option<String>,
    pub workspace_id: Option<String>,
}

impl OidcConfig {
    /// Load and validate OIDC configuration from process environment variables.
    pub fn from_env() -> Result<Self, ProxyError> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// Load and validate OIDC configuration using a custom environment lookup closure.
    pub fn from_lookup<F>(mut get_env: F) -> Result<Self, ProxyError>
    where
        F: FnMut(&str) -> Option<String>,
    {
        let non_empty = |opt: Option<String>| -> Option<String> {
            opt.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
        };

        let raw_issuer = non_empty(get_env("VIBE_CLI_OIDC_ISSUER"))
            .unwrap_or_else(|| DEFAULT_OIDC_ISSUER.to_owned());
        let normalized_issuer = normalize_https_origin_or_url(&raw_issuer, "VIBE_CLI_OIDC_ISSUER")?;

        let builtin = lookup_builtin_registration(&normalized_issuer);

        let client_id = non_empty(get_env("VIBE_CLI_OIDC_CLIENT_ID"))
            .or_else(|| builtin.map(|b| b.client_id.to_owned()))
            .ok_or_else(|| {
                ProxyError::Config(format!(
                    "VIBE_CLI_OIDC_CLIENT_ID is required for custom OIDC issuer `{normalized_issuer}`"
                ))
            })?;

        let raw_audience = non_empty(get_env("VIBE_CLI_OIDC_AUDIENCE"))
            .or_else(|| builtin.map(|b| b.audience.to_owned()))
            .ok_or_else(|| {
                ProxyError::Config(format!(
                    "VIBE_CLI_OIDC_AUDIENCE is required for custom OIDC issuer `{normalized_issuer}`"
                ))
            })?;
        let audience = normalize_https_origin_or_url(&raw_audience, "VIBE_CLI_OIDC_AUDIENCE")?;

        let redirect_uri = non_empty(get_env("VIBE_CLI_OIDC_REDIRECT_URI"))
            .unwrap_or_else(|| DEFAULT_OIDC_REDIRECT_URI.to_owned());

        let scope = non_empty(get_env("VIBE_CLI_OIDC_SCOPE"))
            .unwrap_or_else(|| DEFAULT_OIDC_SCOPE.to_owned());

        let web_origins = builtin
            .filter(|b| is_primary_audience(&audience, b))
            .map(|b| b.web_origins.iter().map(|s| (*s).to_owned()).collect())
            .unwrap_or_default();

        let organization_id = non_empty(get_env("VIBE_CLI_OIDC_ORGANIZATION_ID"));
        let workspace_id = non_empty(get_env("VIBE_CLI_OIDC_WORKSPACE_ID"));

        let cfg = Self {
            issuer: normalized_issuer,
            client_id,
            audience,
            redirect_uri,
            scope,
            web_origins,
            organization_id,
            workspace_id,
        };
        cfg.validate()?;
        Ok(cfg)
    }

    /// Validate all URLs, schemes, ports, client ID, and scopes.
    pub fn validate(&self) -> Result<(), ProxyError> {
        let _ = normalize_https_origin_or_url(&self.issuer, "issuer")?;
        let _ = normalize_https_origin_or_url(&self.audience, "audience")?;
        let _ = validate_redirect_uri(&self.redirect_uri)?;

        if self.client_id.trim().is_empty() {
            return Err(ProxyError::Config(
                "OIDC client_id cannot be empty".to_owned(),
            ));
        }

        if !self.scope.split_whitespace().any(|s| s == "openid") {
            return Err(ProxyError::Config(
                "OIDC scope must include `openid`".to_owned(),
            ));
        }

        for origin in &self.web_origins {
            let _ = normalize_https_origin_or_url(origin, "web_origin")?;
        }

        Ok(())
    }

    /// Check whether `target_url` matches the OIDC destination origin allowlist
    /// (`audience` and `web_origins`, mapping `ws -> http` and `wss -> https`).
    pub fn is_destination_allowed(&self, target_url: &str) -> bool {
        let Some(target_origin) = canonical_destination_origin(target_url) else {
            return false;
        };

        let regional_api_origins = lookup_builtin_registration(&self.issuer)
            .filter(|builtin| is_primary_audience(&self.audience, builtin))
            .map_or(&[][..], |builtin| builtin.regional_api_origins);
        std::iter::once(self.audience.as_str())
            .chain(self.web_origins.iter().map(String::as_str))
            .chain(regional_api_origins.iter().copied())
            .filter_map(canonical_destination_origin)
            .any(|allowed| allowed == target_origin)
    }

    /// Return `Err(ProxyError::AuthFailed)` if `target_url` is not in the OIDC origin allowlist.
    pub fn ensure_destination_allowed(&self, target_url: &str) -> Result<(), ProxyError> {
        if self.is_destination_allowed(target_url) {
            Ok(())
        } else {
            Err(ProxyError::AuthFailed(format!(
                "OIDC credentials cannot be sent to disallowed destination `{target_url}`"
            )))
        }
    }
}

/// Selected Mistral organization/workspace tenant associated with an OIDC session.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OidcTenant {
    #[serde(default)]
    pub selection: String,
    pub organization_id: String,
    pub workspace_id: String,
}

/// Persisted OIDC token bundle compatible with Mistral Vibe's `ai.mistral.vibe.oidc`
/// (`cli-oidc:v1:tokens`) JSON schema.
#[derive(Clone, Serialize, Deserialize)]
pub struct OidcTokens {
    pub version: u32,
    pub issuer: String,
    pub client_id: String,
    pub audience: String,
    pub subject: String,
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    pub id_token: String,
    pub expires_at: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nonce: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id_token_expires_at: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant: Option<OidcTenant>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

impl fmt::Debug for OidcTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OidcTokens")
            .field("version", &self.version)
            .field("issuer", &self.issuer)
            .field("client_id", &self.client_id)
            .field("audience", &self.audience)
            .field("subject", &self.subject)
            .field("access_token", &"[REDACTED]")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("id_token", &"[REDACTED]")
            .field("expires_at", &self.expires_at)
            .field("nonce", &self.nonce.as_ref().map(|_| "[REDACTED]"))
            .field("id_token_expires_at", &self.id_token_expires_at)
            .field("tenant", &self.tenant)
            .finish()
    }
}

impl OidcTokens {
    /// Returns `true` if either `access_token` or `id_token` expires within 30 seconds.
    pub fn is_expiring_soon(&self, now_secs: f64) -> bool {
        if self.expires_at <= now_secs + PROACTIVE_REFRESH_MARGIN_SECS {
            return true;
        }
        if let Some(id_exp) = self.id_token_expires_at {
            if id_exp <= now_secs + PROACTIVE_REFRESH_MARGIN_SECS {
                return true;
            }
        }
        false
    }

    /// Build tenant headers (`x-external-organization-id`, `x-external-workspace-id`) if present.
    pub fn tenant_headers(&self) -> Vec<(String, String)> {
        match &self.tenant {
            Some(t) => vec![
                (HEADER_EXTERNAL_ORG_ID.to_owned(), t.organization_id.clone()),
                (
                    HEADER_EXTERNAL_WORKSPACE_ID.to_owned(),
                    t.workspace_id.clone(),
                ),
            ],
            None => Vec::new(),
        }
    }

    /// Convert into a `ResolvedCredential` ready for outbound Mistral requests.
    pub fn to_resolved_credential(&self) -> ResolvedCredential {
        let extra_headers = self.tenant_headers();
        let revision =
            credential_revision(CredentialKind::OidcIdToken, &self.id_token, &extra_headers);
        ResolvedCredential {
            kind: CredentialKind::OidcIdToken,
            bearer_token: self.id_token.clone(),
            extra_headers,
            follow_redirects: false,
            source: CredentialSource::OidcSession,
            revision,
        }
    }
}

/// Subset of OpenID Connect Discovery metadata used by CLI OIDC.
#[derive(Debug, Clone, Deserialize)]
pub struct OidcDiscoveryDocument {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub jwks_uri: String,
    #[serde(default)]
    pub revocation_endpoint: Option<String>,
    #[serde(default)]
    pub device_authorization_endpoint: Option<String>,
}

#[derive(Deserialize)]
struct TokenEndpointResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
}

#[derive(Deserialize)]
struct DeviceAuthorization {
    device_code: String,
    user_code: String,
    verification_uri: String,
    verification_uri_complete: Option<String>,
    expires_in: u64,
    interval: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct IdTokenClaims {
    sub: String,
    #[allow(dead_code)]
    iss: String,
    exp: u64,
    #[serde(default)]
    nonce: Option<String>,
    #[serde(default)]
    azp: Option<String>,
    #[serde(default)]
    aud: serde_json::Value,
}

#[derive(Debug, Deserialize)]
struct WorkspaceRecord {
    #[serde(default, alias = "workspace_id", alias = "external_id")]
    id: Option<String>,
    #[serde(default)]
    organization_id: Option<String>,
    #[serde(default)]
    is_default: Option<bool>,
    #[serde(default)]
    organization: Option<OrganizationRef>,
}

#[derive(Debug, Deserialize)]
struct OrganizationRef {
    #[serde(default)]
    id: Option<String>,
}

struct OidcState {
    tokens: Option<OidcTokens>,
    discovery: Option<OidcDiscoveryDocument>,
    jwks: Option<JwkSet>,
    last_unauthorized_refresh: Option<(Instant, String)>,
}

/// Stateful OIDC session manager handling discovery, login, refresh, tenant discovery, and logout.
pub struct OidcManager {
    config: OidcConfig,
    http: reqwest::Client,
    user_agent: String,
    state: Mutex<OidcState>,
    store: OidcStore,
}

impl OidcManager {
    /// Create a new `OidcManager` using a no-redirect `reqwest::Client`.
    pub fn new(config: OidcConfig, http: reqwest::Client, user_agent: impl Into<String>) -> Self {
        Self {
            config,
            http,
            user_agent: user_agent.into(),
            store: OidcStore::default(),
            state: Mutex::new(OidcState {
                tokens: None,
                discovery: None,
                jwks: None,
                last_unauthorized_refresh: None,
            }),
        }
    }

    pub(super) fn with_store(
        mut self,
        home: &std::path::Path,
        setting: Option<String>,
    ) -> Result<Self, ProxyError> {
        self.store = OidcStore::new(home, setting)?;
        Ok(self)
    }

    pub(super) fn uses_memory_store(&self) -> bool {
        self.store.is_memory()
    }

    async fn save_tokens(&self, tokens: &OidcTokens) -> Result<String, ProxyError> {
        let raw = serde_json::to_string(tokens)
            .map_err(|_| ProxyError::Internal("Failed to serialize OIDC tokens".to_owned()))?;
        self.store.save(raw).await
    }

    pub(super) async fn load_tokens(&self) -> Result<Option<OidcTokens>, ProxyError> {
        let Some(raw) = self.store.read().await? else {
            return Ok(None);
        };
        decode_stored_tokens(&raw, &self.config)
    }

    /// Borrow the active OIDC configuration.
    pub fn config(&self) -> &OidcConfig {
        &self.config
    }

    /// Run interactive CLI OIDC login via local loopback callback server + PKCE + JWKS verification.
    pub async fn login(
        &self,
        open_browser: bool,
        on_url: impl FnOnce(&str),
    ) -> Result<OidcTokens, ProxyError> {
        self.login_browser(open_browser, on_url)
            .await
            .map(|(tokens, _)| tokens)
    }

    pub(super) async fn login_browser(
        &self,
        open_browser: bool,
        on_url: impl FnOnce(&str),
    ) -> Result<(OidcTokens, String), ProxyError> {
        let (bind_addr, expected_path) = parse_loopback_redirect(&self.config.redirect_uri)?;
        let discovery = self.fetch_discovery().await?;

        let (code_verifier, code_challenge) = generate_pkce_pair()?;
        let state = random_url_safe_token(32)?;
        let nonce = random_url_safe_token(32)?;

        let mut auth_url = Url::parse(&discovery.authorization_endpoint).map_err(|err| {
            ProxyError::AuthFailed(format!("Invalid authorization_endpoint: {err}"))
        })?;
        auth_url
            .query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &self.config.client_id)
            .append_pair("redirect_uri", &self.config.redirect_uri)
            .append_pair("scope", &self.config.scope)
            .append_pair("audience", &self.config.audience)
            .append_pair("state", &state)
            .append_pair("nonce", &nonce)
            .append_pair("code_challenge", &code_challenge)
            .append_pair("code_challenge_method", "S256");

        let listener = TcpListener::bind(bind_addr).await.map_err(|err| {
            ProxyError::AuthFailed(format!(
                "Failed to bind OIDC loopback callback server on {bind_addr}: {err}"
            ))
        })?;

        on_url(auth_url.as_str());

        if open_browser {
            if let Err(err) = open::that_detached(auth_url.as_str()) {
                tracing::debug!(error = %err, "Could not launch browser for OIDC login");
            }
        }

        let code = wait_for_callback_code(listener, &expected_path, &state).await?;

        let token_resp = self
            .exchange_authorization_code(&discovery.token_endpoint, &code, &code_verifier)
            .await?;

        self.finish_login(&discovery, token_resp, Some(nonce)).await
    }

    pub(super) async fn login_device(
        &self,
        open_browser: bool,
        on_code: impl FnOnce(&str, &str),
    ) -> Result<(OidcTokens, String), ProxyError> {
        let discovery = self.fetch_discovery().await?;
        let endpoint = discovery
            .device_authorization_endpoint
            .as_deref()
            .ok_or_else(|| {
                ProxyError::AuthFailed(
                    "OIDC issuer does not offer device sign-in; use --oidc-flow browser".to_owned(),
                )
            })?;
        normalize_https_origin_or_url(endpoint, "device_authorization_endpoint")?;
        let resp = self
            .http
            .post(endpoint)
            .header(reqwest::header::USER_AGENT, &self.user_agent)
            .form(&[
                ("client_id", self.config.client_id.as_str()),
                ("scope", self.config.scope.as_str()),
                ("audience", self.config.audience.as_str()),
            ])
            .send()
            .await
            .map_err(|_| {
                ProxyError::UpstreamTransport("OIDC device authorization request failed".to_owned())
            })?;
        if !resp.status().is_success() {
            return Err(ProxyError::AuthFailed(format!(
                "OIDC device authorization returned HTTP {}; try --oidc-flow browser",
                resp.status().as_u16()
            )));
        }
        let device: DeviceAuthorization = resp.json().await.map_err(|_| {
            ProxyError::AuthFailed("Invalid OIDC device authorization response".to_owned())
        })?;
        let verification = device.verification_url()?;
        if device.device_code.trim().is_empty() || device.expires_in == 0 {
            return Err(ProxyError::AuthFailed(
                "Invalid OIDC device authorization response".to_owned(),
            ));
        }
        on_code(&device.verification_uri, &device.user_code);
        if open_browser {
            let _ = open::that_detached(verification.as_str());
        }
        let token_resp = self
            .poll_device_token(&discovery.token_endpoint, &device)
            .await?;
        self.finish_login(&discovery, token_resp, None).await
    }

    async fn poll_device_token(
        &self,
        endpoint: &str,
        device: &DeviceAuthorization,
    ) -> Result<TokenEndpointResponse, ProxyError> {
        let mut interval = Duration::from_secs(device.interval.unwrap_or(5).max(1));
        let expires = Duration::from_secs(device.expires_in.min(1800));
        let poll = async {
            let mut wait = interval;
            let mut consecutive_errors = 0;
            loop {
                tokio::time::sleep(wait.min(expires)).await;
                let response = self
                    .http
                    .post(endpoint)
                    .header(reqwest::header::USER_AGENT, &self.user_agent)
                    .form(&[
                        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                        ("client_id", self.config.client_id.as_str()),
                        ("device_code", device.device_code.as_str()),
                    ])
                    .timeout(Duration::from_secs(30))
                    .send()
                    .await;
                let resp = match response {
                    Ok(resp) if !resp.status().is_server_error() => resp,
                    Ok(_) | Err(_) => {
                        consecutive_errors += 1;
                        if consecutive_errors >= 4 {
                            return Err(ProxyError::UpstreamTransport("OIDC device sign-in failed after repeated connection or server errors".to_owned()));
                        }
                        wait = wait.saturating_mul(2);
                        continue;
                    }
                };
                consecutive_errors = 0;
                match resp.status() {
                    reqwest::StatusCode::OK => {
                        return resp.json().await.map_err(|_| {
                            ProxyError::AuthFailed("Invalid OIDC device token response".to_owned())
                        })
                    }
                    reqwest::StatusCode::TOO_MANY_REQUESTS => {
                        interval = interval.saturating_add(Duration::from_secs(5));
                        wait = crate::upstream::parse_retry_after(resp.headers())
                            .map_or(interval, |delay| interval.max(delay));
                        continue;
                    }
                    reqwest::StatusCode::BAD_REQUEST => {
                        let error = resp.json::<serde_json::Value>().await.ok();
                        match error
                            .as_ref()
                            .and_then(|v| v.get("error"))
                            .and_then(serde_json::Value::as_str)
                        {
                            Some("authorization_pending") => {}
                            Some("slow_down") => {
                                interval = interval.saturating_add(Duration::from_secs(5))
                            }
                            Some("access_denied") => {
                                return Err(ProxyError::AuthFailed(
                                    "OIDC device sign-in was denied".to_owned(),
                                ))
                            }
                            Some("expired_token") => {
                                return Err(ProxyError::AuthFailed(
                                    "OIDC device code expired; retry sign-in".to_owned(),
                                ))
                            }
                            _ => {
                                return Err(ProxyError::AuthFailed(
                                    "OIDC device sign-in was rejected".to_owned(),
                                ))
                            }
                        }
                    }
                    status => {
                        return Err(ProxyError::AuthFailed(format!(
                            "OIDC device token endpoint returned HTTP {}",
                            status.as_u16()
                        )))
                    }
                }
                wait = interval;
            }
        };
        tokio::time::timeout(expires, poll).await.map_err(|_| {
            ProxyError::AuthFailed("OIDC device code expired; retry sign-in".to_owned())
        })?
    }

    async fn finish_login(
        &self,
        discovery: &OidcDiscoveryDocument,
        token_resp: TokenEndpointResponse,
        nonce: Option<String>,
    ) -> Result<(OidcTokens, String), ProxyError> {
        let id_token = token_resp
            .id_token
            .filter(|t| !t.trim().is_empty())
            .ok_or_else(|| {
                ProxyError::AuthFailed("OIDC token response omitted id_token".to_owned())
            })?;

        let (subject, id_token_exp) = self
            .verify_id_token(discovery, &id_token, nonce.as_deref())
            .await?;

        let now = unix_now_secs();
        let expires_at = now + token_resp.expires_in.unwrap_or(3600) as f64;

        let mut tokens = OidcTokens {
            version: 1,
            issuer: self.config.issuer.clone(),
            client_id: self.config.client_id.clone(),
            audience: self.config.audience.clone(),
            subject,
            access_token: token_resp.access_token,
            refresh_token: token_resp.refresh_token,
            id_token,
            expires_at,
            nonce,
            id_token_expires_at: Some(id_token_exp as f64),
            tenant: None,
            session_id: Some(uuid::Uuid::new_v4().to_string()),
        };

        let tenant = self.discover_tenant(&tokens).await?;
        tokens.tenant = Some(tenant);

        let storage = self.save_tokens(&tokens).await?;

        let mut guard = self.state.lock().await;
        guard.tokens = Some(tokens.clone());
        guard.last_unauthorized_refresh = None;
        Ok((tokens, storage))
    }

    /// Resolve a valid OIDC credential for `target_url`, refreshing proactively if expiring
    /// within 30 seconds and enforcing the destination origin allowlist.
    pub async fn resolve(&self, target_url: &str) -> Result<ResolvedCredential, ProxyError> {
        self.config.ensure_destination_allowed(target_url)?;

        let mut guard = self.state.lock().await;
        let mut tokens = match guard.tokens.clone() {
            Some(t) => t,
            None => self.load_tokens().await?.ok_or_else(|| {
                ProxyError::AuthRequired(
                    "No OIDC session found. Run `miserable-proxy login --oidc` to sign in."
                        .to_owned(),
                )
            })?,
        };

        let now = unix_now_secs();
        if tokens.is_expiring_soon(now) {
            tokens = self.refresh_tokens_locked(&mut guard, &tokens).await?;
        } else if self.tenant_needs_refresh(&tokens) {
            let tenant = self.discover_tenant(&tokens).await?;
            tokens.tenant = Some(tenant);
            let _ = self.save_tokens(&tokens).await;
        }

        guard.tokens = Some(tokens.clone());
        Ok(tokens.to_resolved_credential())
    }

    /// Handle an upstream HTTP 401 response by refreshing tokens once (with 120s loop protection).
    ///
    /// Returns `Ok(true)` if the caller should retry with fresh credentials, or `Ok(false)` if
    /// refresh cannot/should not be performed.
    pub async fn on_unauthorized(&self, observed_revision: &str) -> Result<bool, ProxyError> {
        let mut guard = self.state.lock().await;

        let current = match guard.tokens.clone() {
            Some(t) => t,
            None => match self.load_tokens().await? {
                Some(t) => t,
                None => return Ok(false),
            },
        };

        // Another concurrent task already refreshed past the observed revision.
        if current.to_resolved_credential().revision != observed_revision {
            guard.tokens = Some(current);
            return Ok(true);
        }

        // Enforce 120s cooldown to prevent infinite 401 refresh loops.
        if let Some((last_at, last_rev)) = &guard.last_unauthorized_refresh {
            if last_at.elapsed() < UNAUTHORIZED_REFRESH_COOLDOWN || last_rev == observed_revision {
                tracing::debug!(
                    elapsed_secs = last_at.elapsed().as_secs(),
                    "Skipping OIDC refresh due to 120s 401 refresh-loop guard"
                );
                return Ok(false);
            }
        }

        if current
            .refresh_token
            .as_deref()
            .is_none_or(|rt| rt.trim().is_empty())
        {
            return Ok(false);
        }

        let refreshed = self.refresh_tokens_locked(&mut guard, &current).await?;
        let new_revision = refreshed.to_resolved_credential().revision;
        guard.tokens = Some(refreshed);
        guard.last_unauthorized_refresh = Some((Instant::now(), new_revision));
        Ok(true)
    }

    /// Best-effort RFC 7009 token revocation followed by removing stored OIDC tokens.
    pub async fn logout(&self) -> Result<(), ProxyError> {
        let stored = {
            let mut guard = self.state.lock().await;
            let cached = guard.tokens.take();
            guard.last_unauthorized_refresh = None;
            cached
        };

        let mut sessions: Vec<_> = stored.into_iter().collect();
        for raw in self.store.stored_for_logout().await {
            if let Ok(Some(tokens)) = decode_stored_tokens(&raw, &self.config) {
                sessions.push(tokens);
            }
        }
        let endpoint = if sessions.is_empty() {
            None
        } else {
            self.fetch_discovery()
                .await
                .ok()
                .and_then(|doc| doc.revocation_endpoint)
        };
        if let Some(endpoint) = endpoint {
            let mut seen = std::collections::HashSet::new();
            for tokens in &sessions {
                let (token, hint) = match tokens.refresh_token.as_deref() {
                    Some(rt) if !rt.trim().is_empty() => (rt, "refresh_token"),
                    _ => (tokens.access_token.as_str(), "access_token"),
                };
                if !seen.insert(token) {
                    continue;
                }
                if let Err(err) = self
                    .revoke_token(&endpoint, token, hint, &tokens.client_id)
                    .await
                {
                    tracing::warn!(error = %err, "RFC 7009 OIDC token revocation failed");
                }
            }
        }

        self.store.clear().await
    }

    async fn fetch_discovery(&self) -> Result<OidcDiscoveryDocument, ProxyError> {
        {
            let guard = self.state.lock().await;
            if let Some(doc) = guard.discovery.clone() {
                return Ok(doc);
            }
        }

        let url = format!("{}/.well-known/openid-configuration", self.config.issuer);
        let resp = self
            .http
            .get(&url)
            .header(reqwest::header::USER_AGENT, &self.user_agent)
            .send()
            .await
            .map_err(|err| {
                ProxyError::UpstreamTransport(format!("Failed to fetch OIDC discovery: {err}"))
            })?;

        let status = resp.status();
        let body = resp.text().await.map_err(|err| {
            ProxyError::UpstreamTransport(format!("Failed to read OIDC discovery response: {err}"))
        })?;

        if !status.is_success() {
            let (msg, _, _) = parse_upstream_error_body(&body);
            return Err(ProxyError::AuthFailed(format!(
                "OIDC discovery failed (HTTP {}): {msg}",
                status.as_u16()
            )));
        }

        let doc: OidcDiscoveryDocument = serde_json::from_str(&body)
            .map_err(|err| ProxyError::AuthFailed(format!("Invalid OIDC discovery JSON: {err}")))?;

        validate_discovery_document(&doc, &self.config.issuer)?;

        let mut guard = self.state.lock().await;
        guard.discovery = Some(doc.clone());
        Ok(doc)
    }

    async fn fetch_jwks(&self, jwks_uri: &str, force_refresh: bool) -> Result<JwkSet, ProxyError> {
        if !force_refresh {
            let guard = self.state.lock().await;
            if let Some(jwks) = guard.jwks.clone() {
                return Ok(jwks);
            }
        }

        let resp = self
            .http
            .get(jwks_uri)
            .header(reqwest::header::USER_AGENT, &self.user_agent)
            .send()
            .await
            .map_err(|err| {
                ProxyError::UpstreamTransport(format!("Failed to fetch OIDC JWKS: {err}"))
            })?;

        let status = resp.status();
        let body = resp.text().await.map_err(|err| {
            ProxyError::UpstreamTransport(format!("Failed to read OIDC JWKS response: {err}"))
        })?;

        if !status.is_success() {
            let (msg, _, _) = parse_upstream_error_body(&body);
            return Err(ProxyError::AuthFailed(format!(
                "Failed to fetch OIDC JWKS (HTTP {}): {msg}",
                status.as_u16()
            )));
        }

        let jwks: JwkSet = serde_json::from_str(&body)
            .map_err(|err| ProxyError::AuthFailed(format!("Invalid OIDC JWKS JSON: {err}")))?;

        let mut guard = self.state.lock().await;
        guard.jwks = Some(jwks.clone());
        Ok(jwks)
    }

    async fn verify_id_token(
        &self,
        discovery: &OidcDiscoveryDocument,
        id_token: &str,
        expected_nonce: Option<&str>,
    ) -> Result<(String, u64), ProxyError> {
        let header = decode_header(id_token).map_err(|err| {
            ProxyError::AuthFailed(format!("Invalid OIDC ID token header: {err}"))
        })?;

        if !is_allowed_jwt_algorithm(header.alg) {
            return Err(ProxyError::AuthFailed(format!(
                "Unsupported OIDC ID token signing algorithm `{:?}`",
                header.alg
            )));
        }

        let jwks = self.fetch_jwks(&discovery.jwks_uri, false).await?;
        let jwk = match select_jwk(&jwks, header.kid.as_deref()) {
            Some(k) => k.clone(),
            None => {
                // Retry once after refreshing JWKS in case keys rotated.
                let fresh_jwks = self.fetch_jwks(&discovery.jwks_uri, true).await?;
                select_jwk(&fresh_jwks, header.kid.as_deref())
                    .cloned()
                    .ok_or_else(|| {
                        ProxyError::AuthFailed(
                            "No matching signing key found in OIDC JWKS for ID token".to_owned(),
                        )
                    })?
            }
        };

        verify_id_token_with_jwk(
            id_token,
            &jwk,
            header.alg,
            &discovery.issuer,
            &self.config.client_id,
            expected_nonce,
        )
    }

    async fn exchange_authorization_code(
        &self,
        token_endpoint: &str,
        code: &str,
        code_verifier: &str,
    ) -> Result<TokenEndpointResponse, ProxyError> {
        let form = [
            ("grant_type", "authorization_code"),
            ("client_id", self.config.client_id.as_str()),
            ("code", code),
            ("redirect_uri", self.config.redirect_uri.as_str()),
            ("code_verifier", code_verifier),
        ];

        self.post_token_endpoint(token_endpoint, &form).await
    }

    async fn refresh_tokens_locked(
        &self,
        guard: &mut OidcState,
        current: &OidcTokens,
    ) -> Result<OidcTokens, ProxyError> {
        let refresh_token = current
            .refresh_token
            .as_deref()
            .filter(|rt| !rt.trim().is_empty())
            .ok_or_else(|| {
                ProxyError::AuthRequired(
                    "OIDC session expired and no refresh token is available. Run `miserable-proxy login --oidc`."
                        .to_owned(),
                )
            })?;

        let discovery = match guard.discovery.clone() {
            Some(doc) => doc,
            None => {
                let url = format!("{}/.well-known/openid-configuration", self.config.issuer);
                let resp = self
                    .http
                    .get(&url)
                    .header(reqwest::header::USER_AGENT, &self.user_agent)
                    .send()
                    .await
                    .map_err(|err| {
                        ProxyError::UpstreamTransport(format!(
                            "Failed to fetch OIDC discovery for refresh: {err}"
                        ))
                    })?;
                let status = resp.status();
                let body = resp.text().await.map_err(|err| {
                    ProxyError::UpstreamTransport(format!(
                        "Failed to read OIDC discovery response: {err}"
                    ))
                })?;
                if !status.is_success() {
                    let (msg, _, _) = parse_upstream_error_body(&body);
                    return Err(ProxyError::AuthFailed(format!(
                        "OIDC discovery failed (HTTP {}): {msg}",
                        status.as_u16()
                    )));
                }
                let doc: OidcDiscoveryDocument = serde_json::from_str(&body).map_err(|err| {
                    ProxyError::AuthFailed(format!("Invalid OIDC discovery JSON: {err}"))
                })?;
                validate_discovery_document(&doc, &self.config.issuer)?;
                guard.discovery = Some(doc.clone());
                doc
            }
        };

        let form = [
            ("grant_type", "refresh_token"),
            ("client_id", self.config.client_id.as_str()),
            ("refresh_token", refresh_token),
            ("scope", self.config.scope.as_str()),
            ("audience", self.config.audience.as_str()),
        ];

        let token_resp = self
            .post_token_endpoint(&discovery.token_endpoint, &form)
            .await?;

        let id_token = token_resp
            .id_token
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| current.id_token.clone());

        let (subject, id_token_exp) = self
            .verify_id_token_with_cached_jwks(guard, &discovery, &id_token)
            .await?;

        if !current.subject.is_empty() && subject != current.subject {
            return Err(ProxyError::AuthFailed(
                "Refreshed OIDC ID token subject does not match active session".to_owned(),
            ));
        }

        let now = unix_now_secs();
        let expires_at = now + token_resp.expires_in.unwrap_or(3600) as f64;

        let mut updated = OidcTokens {
            version: 1,
            issuer: self.config.issuer.clone(),
            client_id: self.config.client_id.clone(),
            audience: self.config.audience.clone(),
            subject,
            access_token: token_resp.access_token,
            refresh_token: token_resp
                .refresh_token
                .or_else(|| current.refresh_token.clone()),
            id_token,
            expires_at,
            nonce: current.nonce.clone(),
            id_token_expires_at: Some(id_token_exp as f64),
            tenant: current.tenant.clone(),
            session_id: current.session_id.clone(),
        };

        if self.tenant_needs_refresh(&updated) {
            updated.tenant = Some(self.discover_tenant(&updated).await?);
        }

        self.save_tokens(&updated).await?;
        Ok(updated)
    }

    async fn verify_id_token_with_cached_jwks(
        &self,
        guard: &mut OidcState,
        discovery: &OidcDiscoveryDocument,
        id_token: &str,
    ) -> Result<(String, u64), ProxyError> {
        let header = decode_header(id_token).map_err(|err| {
            ProxyError::AuthFailed(format!("Invalid refreshed OIDC ID token header: {err}"))
        })?;
        if !is_allowed_jwt_algorithm(header.alg) {
            return Err(ProxyError::AuthFailed(format!(
                "Unsupported OIDC ID token signing algorithm `{:?}`",
                header.alg
            )));
        }

        let jwk = match guard
            .jwks
            .as_ref()
            .and_then(|set| select_jwk(set, header.kid.as_deref()))
            .cloned()
        {
            Some(k) => k,
            None => {
                let resp = self
                    .http
                    .get(&discovery.jwks_uri)
                    .header(reqwest::header::USER_AGENT, &self.user_agent)
                    .send()
                    .await
                    .map_err(|err| {
                        ProxyError::UpstreamTransport(format!("Failed to fetch OIDC JWKS: {err}"))
                    })?;
                let status = resp.status();
                let body = resp.text().await.map_err(|err| {
                    ProxyError::UpstreamTransport(format!("Failed to read OIDC JWKS: {err}"))
                })?;
                if !status.is_success() {
                    let (msg, _, _) = parse_upstream_error_body(&body);
                    return Err(ProxyError::AuthFailed(format!(
                        "Failed to fetch OIDC JWKS (HTTP {}): {msg}",
                        status.as_u16()
                    )));
                }
                let set: JwkSet = serde_json::from_str(&body).map_err(|err| {
                    ProxyError::AuthFailed(format!("Invalid OIDC JWKS JSON: {err}"))
                })?;
                let found = select_jwk(&set, header.kid.as_deref()).cloned();
                guard.jwks = Some(set);
                found.ok_or_else(|| {
                    ProxyError::AuthFailed(
                        "No matching signing key found in OIDC JWKS for refreshed ID token"
                            .to_owned(),
                    )
                })?
            }
        };

        verify_id_token_with_jwk(
            id_token,
            &jwk,
            header.alg,
            &discovery.issuer,
            &self.config.client_id,
            None,
        )
    }

    async fn post_token_endpoint(
        &self,
        token_endpoint: &str,
        form: &[(&str, &str)],
    ) -> Result<TokenEndpointResponse, ProxyError> {
        let resp = self
            .http
            .post(token_endpoint)
            .header(reqwest::header::USER_AGENT, &self.user_agent)
            .form(form)
            .send()
            .await
            .map_err(|err| {
                ProxyError::UpstreamTransport(format!("OIDC token request failed: {err}"))
            })?;

        let status = resp.status();
        let body = resp.text().await.map_err(|err| {
            ProxyError::UpstreamTransport(format!("Failed to read OIDC token response: {err}"))
        })?;

        if !status.is_success() {
            let (msg, _, _) = parse_upstream_error_body(&body);
            return Err(ProxyError::AuthFailed(format!(
                "OIDC token endpoint rejected request (HTTP {}): {msg}",
                status.as_u16()
            )));
        }

        serde_json::from_str::<TokenEndpointResponse>(&body).map_err(|err| {
            ProxyError::AuthFailed(format!("Invalid OIDC token endpoint response: {err}"))
        })
    }

    async fn revoke_token(
        &self,
        revocation_endpoint: &str,
        token: &str,
        token_type_hint: &str,
        client_id: &str,
    ) -> Result<(), ProxyError> {
        let resp = self
            .http
            .post(revocation_endpoint)
            .header(reqwest::header::USER_AGENT, &self.user_agent)
            .form(&[
                ("token", token),
                ("token_type_hint", token_type_hint),
                ("client_id", client_id),
            ])
            .send()
            .await
            .map_err(|err| {
                ProxyError::UpstreamTransport(format!("OIDC revocation request failed: {err}"))
            })?;

        if !resp.status().is_success() {
            return Err(ProxyError::AuthFailed(format!(
                "OIDC revocation returned HTTP {}",
                resp.status().as_u16()
            )));
        }

        Ok(())
    }

    fn tenant_needs_refresh(&self, tokens: &OidcTokens) -> bool {
        tokens.tenant.as_ref().is_none_or(|tenant| {
            tenant.selection != self.config.workspace_id.as_deref().unwrap_or_default()
                || self
                    .config
                    .organization_id
                    .as_ref()
                    .is_some_and(|id| *id != tenant.organization_id)
        })
    }

    /// Discover the active organization & workspace via `GET {audience}/v1/users/me/workspaces`.
    async fn discover_tenant(&self, tokens: &OidcTokens) -> Result<OidcTenant, ProxyError> {
        if let (Some(org_id), Some(ws_id)) = (
            self.config.organization_id.as_ref(),
            self.config.workspace_id.as_ref(),
        ) {
            return Ok(OidcTenant {
                selection: ws_id.clone(),
                organization_id: org_id.clone(),
                workspace_id: ws_id.clone(),
            });
        }

        let bearer = if !tokens.id_token.trim().is_empty() {
            tokens.id_token.as_str()
        } else {
            tokens.access_token.as_str()
        };

        let mut all_workspaces = Vec::new();
        let mut offset = 0usize;

        for _ in 0..MAX_WORKSPACE_PAGES {
            let url = format!(
                "{}/v1/users/me/workspaces?limit={WORKSPACE_PAGE_LIMIT}&offset={offset}",
                self.config.audience
            );
            let resp = self
                .http
                .get(&url)
                .bearer_auth(bearer)
                .header(reqwest::header::USER_AGENT, &self.user_agent)
                .send()
                .await
                .map_err(|err| {
                    ProxyError::UpstreamTransport(format!(
                        "Failed to discover OIDC workspaces: {err}"
                    ))
                })?;

            let status = resp.status();
            let body = resp.text().await.map_err(|err| {
                ProxyError::UpstreamTransport(format!(
                    "Failed to read OIDC workspaces response: {err}"
                ))
            })?;

            if !status.is_success() {
                let (msg, _, _) = parse_upstream_error_body(&body);
                return Err(ProxyError::AuthFailed(format!(
                    "Failed to list user workspaces (HTTP {}): {msg}",
                    status.as_u16()
                )));
            }

            let page = parse_workspaces_page(&body)?;
            let count = page.len();
            all_workspaces.extend(page);

            if count < WORKSPACE_PAGE_LIMIT {
                break;
            }
            offset += count;
        }

        select_tenant(
            &all_workspaces,
            self.config.organization_id.as_deref(),
            self.config.workspace_id.as_deref(),
        )
    }
}

fn lookup_builtin_registration(issuer: &str) -> Option<BuiltinOidcRegistration> {
    let normalized = issuer.trim_end_matches('/').to_ascii_lowercase();
    BUILTIN_REGISTRATIONS
        .iter()
        .copied()
        .find(|reg| reg.issuer.to_ascii_lowercase() == normalized)
}

fn normalize_https_origin_or_url(raw: &str, field_name: &str) -> Result<String, ProxyError> {
    let parsed = Url::parse(raw.trim()).map_err(|err| {
        ProxyError::Config(format!("Invalid OIDC {field_name} URL `{raw}`: {err}"))
    })?;
    if parsed.scheme() != "https" {
        return Err(ProxyError::Config(format!(
            "OIDC {field_name} must use https:// (got `{raw}`)"
        )));
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(ProxyError::Config(format!(
            "OIDC {field_name} must include a host (got `{raw}`)"
        )));
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(ProxyError::Config(format!(
            "OIDC {field_name} must not contain userinfo, query, or fragment (got `{raw}`)"
        )));
    }
    Ok(parsed.as_str().trim_end_matches('/').to_owned())
}

impl DeviceAuthorization {
    fn verification_url(&self) -> Result<Url, ProxyError> {
        let invalid = || {
            ProxyError::AuthFailed("Invalid OIDC device verification URL or user code".to_owned())
        };
        let parse = |raw: &str| {
            let url = Url::parse(raw).map_err(|_| invalid())?;
            if raw.chars().any(|c| c.is_control() || c.is_whitespace())
                || url.scheme() != "https"
                || url.host_str().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
                || url.fragment().is_some()
            {
                return Err(invalid());
            }
            Ok(url)
        };
        if self.user_code.trim().is_empty()
            || self.user_code.len() > 128
            || self.user_code.chars().any(char::is_control)
        {
            return Err(invalid());
        }
        let base = parse(&self.verification_uri)?;
        match &self.verification_uri_complete {
            Some(raw) => {
                let url = parse(raw)?;
                if url.origin() != base.origin() {
                    return Err(invalid());
                }
                Ok(url)
            }
            None => Ok(base),
        }
    }
}

fn validate_redirect_uri(raw: &str) -> Result<Url, ProxyError> {
    let parsed = Url::parse(raw.trim())
        .map_err(|err| ProxyError::Config(format!("Invalid OIDC redirect_uri `{raw}`: {err}")))?;

    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(ProxyError::Config(format!(
            "OIDC redirect_uri must not contain userinfo, query, or fragment: `{raw}`"
        )));
    }

    match parsed.scheme() {
        "https" => {
            if parsed.host_str().is_none_or(str::is_empty) {
                return Err(ProxyError::Config(format!(
                    "OIDC redirect_uri must have a host: `{raw}`"
                )));
            }
            Ok(parsed)
        }
        "http" => {
            let is_loopback_ip = matches!(
                parsed.host(),
                Some(Host::Ipv4(ip)) if ip == Ipv4Addr::LOCALHOST
            ) || matches!(
                parsed.host(),
                Some(Host::Ipv6(ip)) if ip == Ipv6Addr::LOCALHOST
            );

            if !is_loopback_ip {
                return Err(ProxyError::Config(format!(
                    "HTTP OIDC redirect_uri is only allowed on loopback 127.0.0.1 or [::1]: `{raw}`"
                )));
            }

            match parsed.port() {
                Some(port) if port != 0 => Ok(parsed),
                _ => Err(ProxyError::Config(format!(
                    "HTTP loopback OIDC redirect_uri must specify an explicit non-zero port: `{raw}`"
                ))),
            }
        }
        other => Err(ProxyError::Config(format!(
            "Unsupported OIDC redirect_uri scheme `{other}`"
        ))),
    }
}

fn parse_loopback_redirect(redirect_uri: &str) -> Result<(SocketAddr, String), ProxyError> {
    let parsed = validate_redirect_uri(redirect_uri)?;
    let ip = match parsed.host() {
        Some(Host::Ipv4(v4)) if v4 == Ipv4Addr::LOCALHOST => IpAddr::V4(v4),
        Some(Host::Ipv6(v6)) if v6 == Ipv6Addr::LOCALHOST => IpAddr::V6(v6),
        _ => {
            return Err(ProxyError::Config(format!(
                "Interactive CLI OIDC login requires a loopback redirect_uri (127.0.0.1 or [::1]), got `{redirect_uri}`"
            )));
        }
    };
    let port = parsed.port().filter(|&p| p != 0).ok_or_else(|| {
        ProxyError::Config(format!(
            "Loopback redirect_uri must specify a fixed port: `{redirect_uri}`"
        ))
    })?;
    let path = parsed.path().to_owned();
    Ok((SocketAddr::new(ip, port), path))
}

fn is_primary_audience(audience: &str, builtin: &BuiltinOidcRegistration) -> bool {
    Url::parse(audience).ok().is_some_and(|url| {
        url.path() == "/"
            && canonical_destination_origin(audience)
                == canonical_destination_origin(builtin.audience)
    })
}

fn canonical_destination_origin(raw: &str) -> Option<(String, String, u16)> {
    let parsed = Url::parse(raw.trim()).ok()?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    let mapped_scheme = match parsed.scheme().to_ascii_lowercase().as_str() {
        "ws" => "http",
        "wss" => "https",
        "http" => "http",
        "https" => "https",
        _ => return None,
    };
    let default_port = if mapped_scheme == "https" { 443 } else { 80 };
    let port = parsed.port().unwrap_or(default_port);
    Some((mapped_scheme.to_owned(), host, port))
}

fn validate_discovery_document(
    doc: &OidcDiscoveryDocument,
    expected_issuer: &str,
) -> Result<(), ProxyError> {
    let doc_issuer = normalize_https_origin_or_url(&doc.issuer, "discovery.issuer")?;
    if doc_issuer != expected_issuer {
        return Err(ProxyError::AuthFailed(format!(
            "OIDC discovery issuer mismatch: expected `{expected_issuer}`, got `{doc_issuer}`"
        )));
    }
    let _ = normalize_https_origin_or_url(
        &doc.authorization_endpoint,
        "discovery.authorization_endpoint",
    )?;
    let _ = normalize_https_origin_or_url(&doc.token_endpoint, "discovery.token_endpoint")?;
    let _ = normalize_https_origin_or_url(&doc.jwks_uri, "discovery.jwks_uri")?;
    if let Some(rev) = doc.revocation_endpoint.as_deref() {
        let _ = normalize_https_origin_or_url(rev, "discovery.revocation_endpoint")?;
    }
    Ok(())
}

fn is_allowed_jwt_algorithm(alg: Algorithm) -> bool {
    matches!(
        alg,
        Algorithm::RS256
            | Algorithm::RS384
            | Algorithm::RS512
            | Algorithm::ES256
            | Algorithm::ES384
    )
}

fn select_jwk<'a>(jwks: &'a JwkSet, kid: Option<&str>) -> Option<&'a Jwk> {
    let is_signing_key = |jwk: &&Jwk| -> bool {
        jwk.common
            .public_key_use
            .as_ref()
            .is_none_or(|u| *u == PublicKeyUse::Signature)
    };

    if let Some(kid) = kid {
        return jwks
            .keys
            .iter()
            .filter(is_signing_key)
            .find(|jwk| jwk.common.key_id.as_deref() == Some(kid));
    }

    let mut sig_keys = jwks.keys.iter().filter(is_signing_key);
    let first = sig_keys.next()?;
    if sig_keys.next().is_some() {
        return None;
    }
    Some(first)
}

fn verify_id_token_with_jwk(
    id_token: &str,
    jwk: &Jwk,
    alg: Algorithm,
    expected_issuer: &str,
    expected_client_id: &str,
    expected_nonce: Option<&str>,
) -> Result<(String, u64), ProxyError> {
    let key = DecodingKey::from_jwk(jwk).map_err(|err| {
        ProxyError::AuthFailed(format!(
            "Failed to construct JWT decoding key from JWK: {err}"
        ))
    })?;

    let mut validation = Validation::new(alg);
    validation.set_issuer(&[expected_issuer]);
    validation.set_audience(&[expected_client_id]);
    validation.validate_exp = true;
    validation.leeway = 60;

    let token_data = decode::<IdTokenClaims>(id_token, &key, &validation).map_err(|err| {
        ProxyError::AuthFailed(format!("OIDC ID token verification failed: {err}"))
    })?;

    let claims = token_data.claims;
    if claims.sub.trim().is_empty() {
        return Err(ProxyError::AuthFailed(
            "OIDC ID token `sub` claim is empty".to_owned(),
        ));
    }

    // Per OIDC Core 1.0 §3.1.3.7: if `aud` has multiple audiences or `azp` is present, verify `azp`.
    if let Some(aud_arr) = claims.aud.as_array() {
        if aud_arr.len() > 1 && claims.azp.as_deref() != Some(expected_client_id) {
            return Err(ProxyError::AuthFailed(
                "OIDC ID token `azp` claim does not match client_id".to_owned(),
            ));
        }
    }
    if let Some(azp) = claims.azp.as_deref() {
        if azp != expected_client_id {
            return Err(ProxyError::AuthFailed(
                "OIDC ID token `azp` claim does not match client_id".to_owned(),
            ));
        }
    }

    if let Some(expected) = expected_nonce {
        let actual = claims.nonce.as_deref().ok_or_else(|| {
            ProxyError::AuthFailed("OIDC ID token is missing expected `nonce` claim".to_owned())
        })?;
        if !constant_time_eq(actual, expected) {
            return Err(ProxyError::AuthFailed(
                "OIDC ID token `nonce` mismatch".to_owned(),
            ));
        }
    }

    Ok((claims.sub, claims.exp))
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

fn random_url_safe_token(num_bytes: usize) -> Result<String, ProxyError> {
    let mut buf = vec![0u8; num_bytes];
    getrandom::fill(&mut buf)
        .map_err(|err| ProxyError::Internal(format!("Failed to generate random bytes: {err}")))?;
    Ok(URL_SAFE_NO_PAD.encode(buf))
}

fn unix_now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn decode_stored_tokens(raw: &str, config: &OidcConfig) -> Result<Option<OidcTokens>, ProxyError> {
    let tokens: OidcTokens = serde_json::from_str(raw)
        .map_err(|_| ProxyError::AuthFailed("Stored OIDC tokens are invalid".to_owned()))?;

    if tokens.version != 1 {
        return Err(ProxyError::AuthFailed(format!(
            "Unsupported OIDC token schema version {}",
            tokens.version
        )));
    }
    if tokens.issuer.trim_end_matches('/') != config.issuer
        || tokens.client_id != config.client_id
        || tokens.audience.trim_end_matches('/') != config.audience
    {
        tracing::debug!(
            stored_issuer = %tokens.issuer,
            expected_issuer = %config.issuer,
            "Ignoring stored OIDC tokens for different issuer/client/audience"
        );
        return Ok(None);
    }

    Ok(Some(tokens))
}

fn parse_workspaces_page(raw_body: &str) -> Result<Vec<WorkspaceRecord>, ProxyError> {
    let value: serde_json::Value = serde_json::from_str(raw_body).map_err(|err| {
        ProxyError::AuthFailed(format!("Invalid workspaces response JSON: {err}"))
    })?;

    let list_val = if value.is_array() {
        value
    } else if let Some(data) = value.get("data").filter(|v| v.is_array()) {
        data.clone()
    } else if let Some(items) = value.get("items").filter(|v| v.is_array()) {
        items.clone()
    } else if let Some(workspaces) = value.get("workspaces").filter(|v| v.is_array()) {
        workspaces.clone()
    } else {
        return Err(ProxyError::AuthFailed(
            "Unexpected workspaces response shape".to_owned(),
        ));
    };

    serde_json::from_value(list_val)
        .map_err(|err| ProxyError::AuthFailed(format!("Failed to parse workspace entries: {err}")))
}

fn select_tenant(
    records: &[WorkspaceRecord],
    preferred_org: Option<&str>,
    preferred_ws: Option<&str>,
) -> Result<OidcTenant, ProxyError> {
    let candidates: Vec<OidcTenant> = records
        .iter()
        .filter_map(|rec| {
            let ws_id = rec.id.as_deref().map(str::trim).filter(|s| !s.is_empty())?;
            let org_id = rec
                .organization_id
                .as_deref()
                .or_else(|| rec.organization.as_ref().and_then(|o| o.id.as_deref()))
                .map(str::trim)
                .filter(|s| !s.is_empty())?;
            Some((
                rec.is_default.unwrap_or(false),
                OidcTenant {
                    selection: preferred_ws.unwrap_or_default().to_owned(),
                    organization_id: org_id.to_owned(),
                    workspace_id: ws_id.to_owned(),
                },
            ))
        })
        .filter(|(_, t)| {
            preferred_org.is_none_or(|o| t.organization_id == o)
                && preferred_ws.is_none_or(|w| t.workspace_id == w)
        })
        .fold(Vec::new(), |mut acc, item| {
            if item.0 {
                acc.insert(0, item.1);
            } else {
                acc.push(item.1);
            }
            acc
        });

    candidates.into_iter().next().ok_or_else(|| {
        ProxyError::AuthFailed(
            "No eligible Mistral workspace found for this OIDC account. Set VIBE_CLI_OIDC_ORGANIZATION_ID and VIBE_CLI_OIDC_WORKSPACE_ID if needed.".to_owned(),
        )
    })
}

async fn wait_for_callback_code(
    listener: TcpListener,
    expected_path: &str,
    expected_state: &str,
) -> Result<String, ProxyError> {
    let deadline = Instant::now() + CALLBACK_TIMEOUT;

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ProxyError::AuthFailed(
                "Timed out waiting for OIDC login callback".to_owned(),
            ));
        }

        let accept_res = tokio::time::timeout(remaining, listener.accept()).await;
        let (mut stream, _) = match accept_res {
            Ok(Ok(conn)) => conn,
            Ok(Err(err)) => {
                return Err(ProxyError::AuthFailed(format!(
                    "OIDC callback listener accept error: {err}"
                )));
            }
            Err(_) => {
                return Err(ProxyError::AuthFailed(
                    "Timed out waiting for OIDC login callback".to_owned(),
                ));
            }
        };

        let request_head = read_http_request_head(&mut stream).await;
        let Ok(head) = request_head else {
            let _ = write_csp_html(
                &mut stream,
                400,
                "Bad Request",
                "<h1>Bad Request</h1><p>Malformed callback request.</p>",
            )
            .await;
            continue;
        };

        let Some(target) = parse_request_target(&head) else {
            let _ = write_csp_html(
                &mut stream,
                400,
                "Bad Request",
                "<h1>Bad Request</h1><p>Unsupported HTTP method or request line.</p>",
            )
            .await;
            continue;
        };

        let (path, query) = match target.split_once('?') {
            Some((p, q)) => (p, q),
            None => (target, ""),
        };

        if path != expected_path {
            let _ = write_csp_html(
                &mut stream,
                404,
                "Not Found",
                "<h1>Not Found</h1><p>Waiting for OIDC callback.</p>",
            )
            .await;
            continue;
        }

        let mut code: Option<String> = None;
        let mut state: Option<String> = None;
        let mut error: Option<String> = None;
        let mut error_description: Option<String> = None;

        for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
            match k.as_ref() {
                "code" => code = Some(v.into_owned()),
                "state" => state = Some(v.into_owned()),
                "error" => error = Some(v.into_owned()),
                "error_description" => error_description = Some(v.into_owned()),
                _ => {}
            }
        }

        if let Some(err_code) = error {
            let desc = error_description.unwrap_or_default();
            let _ = write_csp_html(
                &mut stream,
                400,
                "Bad Request",
                "<h1>Authentication Failed</h1><p>You may close this tab and return to your terminal.</p>",
            )
            .await;
            return Err(ProxyError::AuthFailed(if desc.is_empty() {
                format!("OIDC authorization error: {err_code}")
            } else {
                format!("OIDC authorization error ({err_code}): {desc}")
            }));
        }

        let received_state = state.unwrap_or_default();
        if !constant_time_eq(&received_state, expected_state) {
            let _ = write_csp_html(
                &mut stream,
                400,
                "Bad Request",
                "<h1>Invalid State</h1><p>OIDC state verification failed. Please retry from your terminal.</p>",
            )
            .await;
            return Err(ProxyError::AuthFailed(
                "OIDC callback state mismatch".to_owned(),
            ));
        }

        let Some(auth_code) = code.filter(|c| !c.trim().is_empty()) else {
            let _ = write_csp_html(
                &mut stream,
                400,
                "Bad Request",
                "<h1>Missing Code</h1><p>Authorization code was not provided.</p>",
            )
            .await;
            return Err(ProxyError::AuthFailed(
                "OIDC callback did not contain an authorization code".to_owned(),
            ));
        };

        let _ = write_csp_html(
            &mut stream,
            200,
            "OK",
            "<h1>Signed in to Mistral Vibe</h1><p>Authentication succeeded. You may close this browser tab and return to your terminal.</p>",
        )
        .await;

        return Ok(auth_code);
    }
}

async fn read_http_request_head(stream: &mut tokio::net::TcpStream) -> Result<String, ProxyError> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];

    loop {
        let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk))
            .await
            .map_err(|_| ProxyError::AuthFailed("Callback request read timed out".to_owned()))?
            .map_err(|err| ProxyError::AuthFailed(format!("Callback read failed: {err}")))?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        if buf.len() >= MAX_CALLBACK_REQUEST_BYTES {
            return Err(ProxyError::AuthFailed(
                "OIDC callback HTTP header exceeded size limit".to_owned(),
            ));
        }
    }

    String::from_utf8(buf)
        .map_err(|_| ProxyError::AuthFailed("Non-UTF-8 OIDC callback request".to_owned()))
}

fn parse_request_target(head: &str) -> Option<&str> {
    let first_line = head.lines().next()?;
    let mut parts = first_line.split_whitespace();
    let method = parts.next()?;
    if method != "GET" {
        return None;
    }
    parts.next()
}

async fn write_csp_html(
    stream: &mut tokio::net::TcpStream,
    status_code: u16,
    reason: &str,
    body_inner: &str,
) -> Result<(), std::io::Error> {
    let html = format!(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <title>Mistral Vibe Authentication</title>\
         <style>body{{font-family:system-ui,sans-serif;max-width:34rem;margin:4rem auto;padding:0 1rem;color:#111;}}</style>\
         </head><body>{body_inner}</body></html>"
    );
    let response = format!(
        "HTTP/1.1 {status_code} {reason}\r\n\
         Content-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Referrer-Policy: no-referrer\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n\
         {html}",
        html.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.shutdown().await
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[test]
    fn default_and_globalaegis_registrations_resolve_expected_defaults() {
        let empty: HashMap<&str, &str> = HashMap::new();
        let cfg = OidcConfig::from_lookup(|k| empty.get(k).map(|v| (*v).to_owned()))
            .expect("default oidc config");
        assert_eq!(cfg.issuer, "https://auth.mistral.ai");
        assert_eq!(cfg.client_id, "829da7e7-628f-4795-829a-8cca609c76d4");
        assert_eq!(cfg.audience, "https://api.mistral.ai");
        assert_eq!(cfg.redirect_uri, "http://127.0.0.1:8766/callback");
        assert_eq!(cfg.scope, "openid offline_access email profile");
        assert_eq!(
            cfg.web_origins,
            vec!["https://chat.mistral.ai", "https://console.mistral.ai"]
        );

        let ga = HashMap::from([("VIBE_CLI_OIDC_ISSUER", "https://auth.globalaegis.net/")]);
        let ga_cfg =
            OidcConfig::from_lookup(|k| ga.get(k).map(|v| (*v).to_owned())).expect("globalaegis");
        assert_eq!(ga_cfg.issuer, "https://auth.globalaegis.net");
        assert_eq!(ga_cfg.client_id, "3484b11e-2029-4a52-b289-dc826fc03c00");
        assert_eq!(ga_cfg.audience, "https://api.globalaegis.net");
        assert_eq!(
            ga_cfg.web_origins,
            vec![
                "https://chat.globalaegis.net",
                "https://console.globalaegis.net"
            ]
        );
    }

    #[test]
    fn oidc_config_rejects_insecure_issuer_audience_and_non_loopback_http_redirect() {
        let bad_issuer = HashMap::from([("VIBE_CLI_OIDC_ISSUER", "http://auth.mistral.ai")]);
        assert!(OidcConfig::from_lookup(|k| bad_issuer.get(k).map(|v| (*v).to_owned())).is_err());

        let bad_redirect_host = HashMap::from([(
            "VIBE_CLI_OIDC_REDIRECT_URI",
            "http://localhost:8766/callback",
        )]);
        assert!(
            OidcConfig::from_lookup(|k| bad_redirect_host.get(k).map(|v| (*v).to_owned())).is_err()
        );

        let bad_redirect_no_port =
            HashMap::from([("VIBE_CLI_OIDC_REDIRECT_URI", "http://127.0.0.1/callback")]);
        assert!(
            OidcConfig::from_lookup(|k| bad_redirect_no_port.get(k).map(|v| (*v).to_owned()))
                .is_err()
        );

        let ipv6_loopback =
            HashMap::from([("VIBE_CLI_OIDC_REDIRECT_URI", "http://[::1]:8766/callback")]);
        assert!(OidcConfig::from_lookup(|k| ipv6_loopback.get(k).map(|v| (*v).to_owned())).is_ok());

        let bad_scope = HashMap::from([("VIBE_CLI_OIDC_SCOPE", "email profile")]);
        assert!(OidcConfig::from_lookup(|k| bad_scope.get(k).map(|v| (*v).to_owned())).is_err());
    }

    #[test]
    fn destination_origin_allowlist_maps_ws_and_blocks_foreign_hosts() {
        let empty: HashMap<&str, &str> = HashMap::new();
        let cfg = OidcConfig::from_lookup(|k| empty.get(k).map(|v| (*v).to_owned())).expect("cfg");

        assert!(cfg.is_destination_allowed("https://api.mistral.ai/v1/chat/completions"));
        assert!(cfg.is_destination_allowed("https://api.mistral.ai:443/v1/models"));
        assert!(cfg.is_destination_allowed("wss://api.mistral.ai/v1/realtime"));
        assert!(cfg.is_destination_allowed("https://console.mistral.ai/api/vibe/account-context"));
        assert!(cfg.is_destination_allowed("https://chat.mistral.ai/api/foo"));

        assert!(!cfg.is_destination_allowed("http://api.mistral.ai/v1/chat/completions"));
        assert!(!cfg.is_destination_allowed("ws://api.mistral.ai/v1/realtime"));
        assert!(!cfg.is_destination_allowed("https://api.mistral.ai:8443/v1/models"));
        assert!(!cfg.is_destination_allowed("https://evil.mistral.ai/v1/chat/completions"));
        assert!(!cfg.is_destination_allowed("https://user:pass@api.mistral.ai/v1/models"));
    }

    #[test]
    fn regional_destinations_require_the_matching_issuer_and_primary_audience() {
        let cfg = OidcConfig::from_lookup(|_| None).unwrap();
        assert_eq!(cfg.audience, "https://api.mistral.ai");
        assert!(cfg.is_destination_allowed("https://api.eu.mistral.ai/v1/models"));
        assert!(cfg.is_destination_allowed("https://api.us.mistral.ai:443/v1/chat/completions"));
        assert!(!cfg.is_destination_allowed("https://api.eu.mistral.ai:444/v1/models"));
        assert!(!cfg.is_destination_allowed("https://api.eu.globalaegis.net/v1/models"));

        let cfg = OidcConfig::from_lookup(|key| {
            (key == "VIBE_CLI_OIDC_ISSUER").then(|| "https://auth.globalaegis.net".into())
        })
        .unwrap();
        assert!(cfg.is_destination_allowed("https://api.eu.globalaegis.net/v1/models"));
        assert!(!cfg.is_destination_allowed("https://api.eu.mistral.ai/v1/models"));

        let cfg = OidcConfig::from_lookup(|key| {
            (key == "VIBE_CLI_OIDC_AUDIENCE").then(|| "https://example.com".into())
        })
        .unwrap();
        assert!(cfg.is_destination_allowed("https://example.com/v1/models"));
        assert!(!cfg.is_destination_allowed("https://api.eu.mistral.ai/v1/models"));
        assert!(!cfg.is_destination_allowed("https://console.mistral.ai/api/vibe/account-context"));
    }

    #[test]
    fn oidc_tokens_debug_redacts_secrets_and_checks_expiry() {
        let tokens = OidcTokens {
            version: 1,
            issuer: "https://auth.mistral.ai".to_owned(),
            client_id: "cid".to_owned(),
            audience: "https://api.mistral.ai".to_owned(),
            subject: "sub-1".to_owned(),
            access_token: "super-secret-access".to_owned(),
            refresh_token: Some("super-secret-refresh".to_owned()),
            id_token: "super-secret-id".to_owned(),
            expires_at: 2000.0,
            nonce: Some("super-secret-nonce".to_owned()),
            id_token_expires_at: Some(1950.0),
            tenant: Some(OidcTenant {
                selection: String::new(),
                organization_id: "org-1".to_owned(),
                workspace_id: "ws-1".to_owned(),
            }),
            session_id: None,
        };

        let dbg = format!("{tokens:?}");
        assert!(!dbg.contains("super-secret-access"));
        assert!(!dbg.contains("super-secret-refresh"));
        assert!(!dbg.contains("super-secret-id"));
        assert!(!dbg.contains("super-secret-nonce"));

        assert!(!tokens.is_expiring_soon(1900.0));
        assert!(tokens.is_expiring_soon(1921.0)); // within 30s of id_token_expires_at (1950)

        let cred = tokens.to_resolved_credential();
        assert_eq!(cred.kind, CredentialKind::OidcIdToken);
        assert!(!cred.follow_redirects);
        assert_eq!(
            cred.extra_headers,
            vec![
                (HEADER_EXTERNAL_ORG_ID.to_owned(), "org-1".to_owned()),
                (HEADER_EXTERNAL_WORKSPACE_ID.to_owned(), "ws-1".to_owned()),
            ]
        );
    }

    #[tokio::test]
    async fn resolves_vibe_file_store_credentials_without_using_the_keyring() {
        let home = tempfile::tempdir().unwrap();
        let cfg = OidcConfig::from_lookup(|_| None).unwrap();
        let fixture = serde_json::json!({
            "version": 1, "issuer": cfg.issuer, "client_id": cfg.client_id, "audience": cfg.audience,
            "subject": "test-user", "access_token": "test-access", "refresh_token": null,
            "id_token": "test-id", "expires_at": unix_now_secs() + 3600.0, "session_id": "vibe-session",
            "tenant": { "selection": "", "organization_id": "org", "workspace_id": "ws" }
        });
        let path = home.path().join("oidc_tokens.json");
        crate::auth::dotenv::write_private_file(
            &path,
            &serde_json::json!({
                "version": 1, "entries": { "cli-oidc:v1:tokens": fixture.to_string() }
            })
            .to_string(),
        )
        .unwrap();
        let manager = OidcManager::new(cfg, reqwest::Client::new(), "test")
            .with_store(home.path(), Some("file".to_owned()))
            .unwrap();
        let resolved = manager
            .resolve("https://api.eu.mistral.ai/v1/models")
            .await
            .unwrap();
        assert_eq!(resolved.bearer_token, "test-id");
        assert_eq!(resolved.extra_headers[1].1, "ws");
        let stored = manager.load_tokens().await.unwrap().unwrap();
        manager.save_tokens(&stored).await.unwrap();
        let disk: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let disk_token: serde_json::Value =
            serde_json::from_str(disk["entries"]["cli-oidc:v1:tokens"].as_str().unwrap()).unwrap();
        assert_eq!(disk_token["session_id"], "vibe-session");
        assert_eq!(disk_token["tenant"], fixture["tenant"]);
        manager.store.clear_file().unwrap();
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn device_token_poll_retries_pending_and_slows_down() {
        use axum::{
            extract::State, http::StatusCode, response::IntoResponse, routing::post, Form, Json,
            Router,
        };
        let calls = std::sync::Arc::new(Mutex::new(Vec::new()));
        let app = Router::new().route("/token", post(
            |State(calls): State<std::sync::Arc<Mutex<Vec<tokio::time::Instant>>>>, Form(form): Form<HashMap<String, String>>| async move {
                assert_eq!(form["grant_type"], "urn:ietf:params:oauth:grant-type:device_code");
                assert_eq!(form["device_code"], "fixture-device-code");
                let mut calls = calls.lock().await;
                calls.push(tokio::time::Instant::now());
                match calls.len() {
                    1 => (StatusCode::BAD_REQUEST, Json(serde_json::json!({"error":"authorization_pending"}))).into_response(),
                    2 => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                    3 => (StatusCode::BAD_REQUEST, Json(serde_json::json!({"error":"slow_down"}))).into_response(),
                    _ => Json(serde_json::json!({"access_token":"fixture-access", "id_token":"fixture-id"})).into_response(),
                }
            }
        )).with_state(calls.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/token", listener.local_addr().unwrap());
        let server = tokio::spawn(async { axum::serve(listener, app).await.unwrap() });
        let manager = OidcManager::new(
            OidcConfig::from_lookup(|_| None).unwrap(),
            reqwest::Client::new(),
            "test",
        );
        let mut device = DeviceAuthorization {
            device_code: "fixture-device-code".into(),
            user_code: "ABCD-EFGH".into(),
            verification_uri: "https://auth.mistral.ai/device".into(),
            verification_uri_complete: Some("https://auth.mistral.ai/device?code=ABCD-EFGH".into()),
            expires_in: 60,
            interval: Some(1),
        };
        assert!(device.verification_url().is_ok());
        device.verification_uri_complete = Some("https://other.example/device".into());
        assert!(device.verification_url().is_err());
        tokio::time::pause();
        let token = manager.poll_device_token(&endpoint, &device).await.unwrap();
        assert_eq!(token.id_token.as_deref(), Some("fixture-id"));
        let calls = calls.lock().await;
        assert_eq!(calls.len(), 4);
        assert!(calls[1] - calls[0] >= Duration::from_secs(1));
        assert!(calls[2] - calls[1] >= Duration::from_secs(2));
        assert!(calls[3] - calls[2] >= Duration::from_secs(6));
        server.abort();
    }

    #[tokio::test]
    async fn loopback_callback_server_accepts_valid_state_and_sets_csp() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();

        let server = tokio::spawn(async move {
            wait_for_callback_code(listener, "/callback", "expected_state_123").await
        });

        let client = reqwest::Client::new();
        let resp = client
            .get(format!(
                "http://127.0.0.1:{port}/callback?code=auth_code_xyz&state=expected_state_123"
            ))
            .send()
            .await
            .expect("send");

        assert_eq!(resp.status(), 200);
        let csp = resp
            .headers()
            .get("content-security-policy")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(csp.contains("default-src 'none'"));

        let code = server.await.expect("join").expect("callback code");
        assert_eq!(code, "auth_code_xyz");
    }

    #[tokio::test]
    async fn loopback_callback_server_rejects_state_mismatch() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();

        let server = tokio::spawn(async move {
            wait_for_callback_code(listener, "/callback", "expected_state_123").await
        });

        let client = reqwest::Client::new();
        let resp = client
            .get(format!(
                "http://127.0.0.1:{port}/callback?code=auth_code_xyz&state=wrong_state"
            ))
            .send()
            .await
            .expect("send");

        assert_eq!(resp.status(), 400);
        assert!(server.await.expect("join").is_err());
    }

    #[test]
    fn workspace_selection_prefers_default_and_honors_overrides() {
        let page = parse_workspaces_page(
            r#"{
                "data": [
                    {"id": "ws-1", "organization_id": "org-a", "name": "First", "is_default": false},
                    {"id": "ws-2", "organization": {"id": "org-b", "name": "Org B"}, "name": "Default WS", "is_default": true}
                ]
            }"#,
        )
        .expect("parse");

        let default_tenant = select_tenant(&page, None, None).expect("default");
        assert_eq!(default_tenant.organization_id, "org-b");
        assert_eq!(default_tenant.workspace_id, "ws-2");

        let filtered = select_tenant(&page, Some("org-a"), None).expect("filtered");
        assert_eq!(filtered.organization_id, "org-a");
        assert_eq!(filtered.workspace_id, "ws-1");

        assert!(select_tenant(&page, Some("org-missing"), None).is_err());
    }

    #[test]
    fn oidc_tokens_json_roundtrips_mistral_vibe_schema() {
        let raw = r#"{
            "version": 1,
            "issuer": "https://auth.mistral.ai",
            "client_id": "829da7e7-628f-4795-829a-8cca609c76d4",
            "audience": "https://api.mistral.ai",
            "subject": "user-123",
            "access_token": "at-secret",
            "refresh_token": "rt-secret",
            "id_token": "idt-secret",
            "expires_at": 1760000000.5,
            "nonce": "nonce-abc",
            "id_token_expires_at": 1760003600,
            "tenant": {
                "organization_id": "org-1",
                "workspace_id": "ws-1"
            }
        }"#;

        let parsed: OidcTokens = serde_json::from_str(raw).expect("deserialize");
        assert_eq!(parsed.version, 1);
        assert_eq!(parsed.subject, "user-123");
        assert_eq!(parsed.id_token_expires_at, Some(1_760_003_600.0));
        assert_eq!(
            parsed.tenant.as_ref().map(|t| t.workspace_id.as_str()),
            Some("ws-1")
        );
    }
}
