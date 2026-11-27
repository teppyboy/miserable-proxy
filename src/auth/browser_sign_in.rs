//! Mistral Vibe PKCE browser sign-in flow (`POST /api/vibe/sign-in`, poll, exchange).

use std::time::Duration;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use chrono::{DateTime, Utc};
use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::Url;

use crate::error::{parse_upstream_error_body, ProxyError};

/// Default polling interval matching Mistral Vibe's browser sign-in flow.
const POLL_INTERVAL: Duration = Duration::from_secs(3);

/// Maximum number of consecutive transient poll errors tolerated before failing.
const MAX_CONSECUTIVE_POLL_FAILURES: usize = 3;

/// Error code returned by Mistral Console when the user's workspace is ineligible for Vibe.
const INELIGIBLE_WORKSPACE_ERROR_CODE: i64 = 9004;

/// RFC 3986 unreserved characters preserved when encoding a single URL path segment.
const PATH_SEGMENT_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// Generate a PKCE `(code_verifier, code_challenge)` pair using 64 OS-random bytes
/// encoded with base64url (no padding) and `S256` challenge derivation.
pub fn generate_pkce_pair() -> Result<(String, String), ProxyError> {
    let mut bytes = [0u8; 64];
    getrandom::fill(&mut bytes)
        .map_err(|err| ProxyError::Internal(format!("Failed to generate PKCE entropy: {err}")))?;

    let code_verifier = URL_SAFE_NO_PAD.encode(bytes);
    let code_challenge = derive_s256_challenge(&code_verifier);
    Ok((code_verifier, code_challenge))
}

/// Derive an RFC 7636 `S256` `code_challenge` from a `code_verifier`.
pub fn derive_s256_challenge(code_verifier: &str) -> String {
    let digest = Sha256::digest(code_verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

/// Validate a sign-in or poll URL returned by the Mistral Console backend.
///
/// Enforces:
/// - `http` or `https` scheme with a non-empty host
/// - No `..` path traversal segments (raw or percent-encoded)
/// - No userinfo on the returned URL (and strips any userinfo on origin rewrite)
/// - Normalized path containment under `expected_base.path`
/// - Exact `(scheme, host, effective_port)` match against `expected_base`, unless
///   `allow_origin_rewrite` is `true`, in which case the origin is rewritten to
///   `expected_base`'s origin (without userinfo).
pub fn validate_sign_in_url(
    returned: &str,
    expected_base: &str,
    allow_origin_rewrite: bool,
) -> Result<String, ProxyError> {
    if contains_dot_dot_segment(returned) {
        return Err(ProxyError::AuthFailed(
            "Sign-in URL rejected: path traversal (`..`) is not allowed".to_owned(),
        ));
    }

    let expected = Url::parse(expected_base).map_err(|err| {
        ProxyError::Config(format!("Invalid expected sign-in base URL `{expected_base}`: {err}"))
    })?;
    let expected_host = expected
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| {
            ProxyError::Config(format!(
                "Expected sign-in base URL `{expected_base}` has no host"
            ))
        })?;
    if !matches!(expected.scheme(), "http" | "https") {
        return Err(ProxyError::Config(format!(
            "Expected sign-in base URL must use http or https: `{expected_base}`"
        )));
    }

    let mut parsed = Url::parse(returned).map_err(|err| {
        ProxyError::AuthFailed(format!("Backend returned invalid sign-in URL: {err}"))
    })?;

    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ProxyError::AuthFailed(format!(
            "Sign-in URL rejected: unsupported scheme `{}`",
            parsed.scheme()
        )));
    }

    let returned_host = parsed
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| {
            ProxyError::AuthFailed("Sign-in URL rejected: missing host".to_owned())
        })?;

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(ProxyError::AuthFailed(
            "Sign-in URL rejected: userinfo is not allowed".to_owned(),
        ));
    }

    // Verify path containment under expected_base's normalized path.
    let expected_prefix = expected.path().trim_end_matches('/');
    let returned_path = parsed.path();
    let path_ok = if expected_prefix.is_empty() {
        true
    } else {
        returned_path == expected_prefix
            || returned_path
                .strip_prefix(expected_prefix)
                .is_some_and(|rest| rest.starts_with('/'))
    };

    if !path_ok {
        return Err(ProxyError::AuthFailed(format!(
            "Sign-in URL rejected: path `{returned_path}` is outside `{expected_prefix}`"
        )));
    }

    let expected_origin = (
        expected.scheme().to_ascii_lowercase(),
        expected_host.to_ascii_lowercase(),
        expected.port_or_known_default(),
    );
    let returned_origin = (
        parsed.scheme().to_ascii_lowercase(),
        returned_host.to_ascii_lowercase(),
        parsed.port_or_known_default(),
    );

    if returned_origin != expected_origin {
        if !allow_origin_rewrite {
            return Err(ProxyError::AuthFailed(format!(
                "Sign-in URL rejected: origin `{}` does not match expected `{}`",
                parsed.origin().ascii_serialization(),
                expected.origin().ascii_serialization()
            )));
        }

        parsed
            .set_scheme(expected.scheme())
            .map_err(|_| ProxyError::AuthFailed("Failed to rewrite sign-in URL scheme".to_owned()))?;
        parsed
            .set_host(Some(expected_host))
            .map_err(|_| ProxyError::AuthFailed("Failed to rewrite sign-in URL host".to_owned()))?;
        parsed
            .set_port(expected.port())
            .map_err(|_| ProxyError::AuthFailed("Failed to rewrite sign-in URL port".to_owned()))?;
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
    }

    Ok(parsed.into())
}

/// Detect any raw or percent-encoded `..` path segment before `url::Url` normalizes it away.
fn contains_dot_dot_segment(raw_url: &str) -> bool {
    let without_scheme = match raw_url.find("://") {
        Some(idx) => &raw_url[idx + 3..],
        None => raw_url,
    };

    // Split off authority (everything before first `/`, `?`, or `#`).
    let path_start = without_scheme.find(['/', '?', '#']);
    let Some(start) = path_start else {
        return false;
    };
    let rest = &without_scheme[start..];
    if !rest.starts_with('/') {
        return false;
    }

    let path_end = rest.find(['?', '#']).unwrap_or(rest.len());
    let raw_path = &rest[..path_end];

    raw_path.split(['/', '\\']).any(|seg| {
        if seg == ".." {
            return true;
        }
        let decoded = percent_decode_str(seg).decode_utf8_lossy();
        decoded == ".." || decoded.contains('/') || decoded.contains('\\')
    })
}

/// Sign-in process metadata returned by `POST /api/vibe/sign-in`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignInProcess {
    #[serde(alias = "id")]
    pub process_id: String,
    pub sign_in_url: String,
    pub poll_url: String,
    pub expires_at: DateTime<Utc>,
}

/// Polling state returned by `GET {poll_url}`.
#[derive(Clone, Serialize, Deserialize)]
pub struct PollResult {
    pub status: String,
    #[serde(default)]
    pub exchange_token: Option<String>,
}

impl std::fmt::Debug for PollResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PollResult")
            .field("status", &self.status)
            .field(
                "exchange_token",
                &self.exchange_token.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

#[derive(Serialize)]
struct CreateProcessRequest<'a> {
    code_challenge: &'a str,
    code_challenge_method: &'static str,
}

#[derive(Serialize)]
struct ExchangeRequest<'a> {
    exchange_token: &'a str,
    code_verifier: &'a str,
}

#[derive(Deserialize)]
struct ExchangeResponse {
    api_key: String,
}

/// Client for Mistral Vibe's PKCE browser sign-in flow.
#[derive(Debug, Clone)]
pub struct BrowserSignInClient {
    http: reqwest::Client,
    console_base_url: String,
    api_base_url: String,
    user_agent: String,
    allow_origin_rewrite: bool,
}

impl BrowserSignInClient {
    /// Create a new browser sign-in client targeting `{console_base_url}/api`.
    pub fn new(
        http: reqwest::Client,
        console_base_url: impl Into<String>,
        user_agent: impl Into<String>,
        allow_origin_rewrite: bool,
    ) -> Self {
        let console_base_url = console_base_url.into().trim_end_matches('/').to_owned();
        let api_base_url = format!("{console_base_url}/api");
        Self {
            http,
            console_base_url,
            api_base_url,
            user_agent: user_agent.into(),
            allow_origin_rewrite,
        }
    }

    /// Override the API base URL (useful in tests or non-standard console deployments).
    pub fn with_api_base_url(mut self, api_base_url: impl Into<String>) -> Self {
        self.api_base_url = api_base_url.into().trim_end_matches('/').to_owned();
        self
    }

    /// Initiate a PKCE browser sign-in process (`POST {api_base_url}/vibe/sign-in`).
    pub async fn create_process(&self, code_challenge: &str) -> Result<SignInProcess, ProxyError> {
        let url = format!("{}/vibe/sign-in", self.api_base_url);
        let resp = self
            .http
            .post(&url)
            .header(reqwest::header::USER_AGENT, &self.user_agent)
            .json(&CreateProcessRequest {
                code_challenge,
                code_challenge_method: "S256",
            })
            .send()
            .await
            .map_err(|err| {
                ProxyError::UpstreamTransport(format!(
                    "Failed to contact Mistral sign-in endpoint: {err}"
                ))
            })?;

        let status = resp.status();
        let body = resp.text().await.map_err(|err| {
            ProxyError::UpstreamTransport(format!("Failed to read sign-in response: {err}"))
        })?;

        if !status.is_success() {
            let (msg, _, _) = parse_upstream_error_body(&body);
            return Err(ProxyError::AuthFailed(format!(
                "Failed to start browser sign-in (HTTP {}): {msg}",
                status.as_u16()
            )));
        }

        let mut process: SignInProcess = serde_json::from_str(&body).map_err(|err| {
            ProxyError::AuthFailed(format!("Invalid sign-in process response: {err}"))
        })?;

        process.sign_in_url = validate_sign_in_url(
            &process.sign_in_url,
            &self.console_base_url,
            self.allow_origin_rewrite,
        )?;
        process.poll_url = validate_sign_in_url(
            &process.poll_url,
            &self.api_base_url,
            self.allow_origin_rewrite,
        )?;

        Ok(process)
    }

    /// Poll a sign-in process (`GET {poll_url}`). HTTP 410 is mapped to `status = "expired"`.
    pub async fn poll(&self, poll_url: &str) -> Result<PollResult, ProxyError> {
        let validated =
            validate_sign_in_url(poll_url, &self.api_base_url, self.allow_origin_rewrite)?;

        let resp = self
            .http
            .get(&validated)
            .header(reqwest::header::USER_AGENT, &self.user_agent)
            .send()
            .await
            .map_err(|err| {
                ProxyError::UpstreamTransport(format!("Failed to poll sign-in status: {err}"))
            })?;

        let status = resp.status();
        if status == reqwest::StatusCode::GONE {
            return Ok(PollResult {
                status: "expired".to_owned(),
                exchange_token: None,
            });
        }

        let body = resp.text().await.map_err(|err| {
            ProxyError::UpstreamTransport(format!("Failed to read poll response: {err}"))
        })?;

        if !status.is_success() {
            let (msg, _, _) = parse_upstream_error_body(&body);
            return Err(ProxyError::AuthFailed(format!(
                "Sign-in poll failed (HTTP {}): {msg}",
                status.as_u16()
            )));
        }

        serde_json::from_str::<PollResult>(&body).map_err(|err| {
            ProxyError::AuthFailed(format!("Invalid sign-in poll response: {err}"))
        })
    }

    /// Exchange a completed sign-in process for a Mistral API key.
    pub async fn exchange(
        &self,
        process_id: &str,
        exchange_token: &str,
        code_verifier: &str,
    ) -> Result<String, ProxyError> {
        let encoded_id = utf8_percent_encode(process_id, PATH_SEGMENT_ENCODE_SET).to_string();
        let url = format!("{}/vibe/sign-in/{encoded_id}/exchange", self.api_base_url);

        let resp = self
            .http
            .post(&url)
            .header(reqwest::header::USER_AGENT, &self.user_agent)
            .json(&ExchangeRequest {
                exchange_token,
                code_verifier,
            })
            .send()
            .await
            .map_err(|err| {
                ProxyError::UpstreamTransport(format!(
                    "Failed to exchange sign-in token: {err}"
                ))
            })?;

        let status = resp.status();
        let body = resp.text().await.map_err(|err| {
            ProxyError::UpstreamTransport(format!("Failed to read exchange response: {err}"))
        })?;

        if status == reqwest::StatusCode::FORBIDDEN && has_error_code(&body, INELIGIBLE_WORKSPACE_ERROR_CODE) {
            return Err(ProxyError::AuthFailed(
                "Your current workspace can't be used for Mistral Vibe. Please switch to an eligible workspace or contact your organization administrator.".to_owned(),
            ));
        }

        if !status.is_success() {
            let (msg, _, _) = parse_upstream_error_body(&body);
            return Err(ProxyError::AuthFailed(format!(
                "Failed to exchange sign-in token (HTTP {}): {msg}",
                status.as_u16()
            )));
        }

        let parsed: ExchangeResponse = serde_json::from_str(&body).map_err(|err| {
            ProxyError::AuthFailed(format!("Invalid sign-in exchange response: {err}"))
        })?;

        let api_key = parsed.api_key.trim().to_owned();
        if api_key.is_empty() {
            return Err(ProxyError::AuthFailed(
                "Sign-in exchange returned an empty API key".to_owned(),
            ));
        }

        Ok(api_key)
    }

    /// Run the full interactive browser sign-in flow: create process, display/open URL,
    /// poll every 3s until `expires_at` (tolerating up to 3 consecutive poll failures),
    /// and exchange for an API key.
    pub async fn authenticate(
        &self,
        open_browser: bool,
        on_url: impl FnOnce(&str),
    ) -> Result<String, ProxyError> {
        let (code_verifier, code_challenge) = generate_pkce_pair()?;
        let process = self.create_process(&code_challenge).await?;

        on_url(&process.sign_in_url);

        if open_browser {
            if let Err(err) = open::that_detached(&process.sign_in_url) {
                tracing::debug!(error = %err, "Could not launch system browser automatically");
            }
        }

        let mut consecutive_failures = 0usize;

        while Utc::now() < process.expires_at {
            let remaining = (process.expires_at - Utc::now())
                .to_std()
                .unwrap_or(Duration::ZERO);
            if remaining.is_zero() {
                break;
            }
            tokio::time::sleep(remaining.min(POLL_INTERVAL)).await;

            match self.poll(&process.poll_url).await {
                Ok(result) => {
                    consecutive_failures = 0;
                    match result.status.to_ascii_lowercase().as_str() {
                        "completed" => {
                            let token = result
                                .exchange_token
                                .filter(|t| !t.trim().is_empty())
                                .ok_or_else(|| {
                                    ProxyError::AuthFailed(
                                        "Sign-in completed without an exchange token".to_owned(),
                                    )
                                })?;
                            return self
                                .exchange(&process.process_id, &token, &code_verifier)
                                .await;
                        }
                        "expired" => {
                            return Err(ProxyError::AuthFailed(
                                "Browser sign-in session expired. Please try again.".to_owned(),
                            ));
                        }
                        "denied" | "cancelled" | "failed" => {
                            return Err(ProxyError::AuthFailed(format!(
                                "Browser sign-in was {}.",
                                result.status
                            )));
                        }
                        _ => {}
                    }
                }
                Err(err) => {
                    consecutive_failures += 1;
                    tracing::warn!(
                        attempt = consecutive_failures,
                        error = %err,
                        "Transient browser sign-in poll failure"
                    );
                    if consecutive_failures > MAX_CONSECUTIVE_POLL_FAILURES {
                        return Err(err);
                    }
                }
            }
        }

        Err(ProxyError::AuthFailed(
            "Browser sign-in timed out before completion.".to_owned(),
        ))
    }
}

fn has_error_code(raw_body: &str, expected: i64) -> bool {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw_body) else {
        return false;
    };
    let expected_str = expected.to_string();

    let matches_val = |v: &serde_json::Value| -> bool {
        v.as_i64() == Some(expected) || v.as_str() == Some(expected_str.as_str())
    };

    if val.get("error_code").is_some_and(matches_val) || val.get("code").is_some_and(matches_val) {
        return true;
    }
    if let Some(detail) = val.get("detail") {
        if detail.get("error_code").is_some_and(matches_val)
            || detail.get("code").is_some_and(matches_val)
        {
            return true;
        }
    }
    if let Some(error) = val.get("error") {
        if error.get("error_code").is_some_and(matches_val)
            || error.get("code").is_some_and(matches_val)
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_pair_matches_rfc7636_vector_and_length() {
        // RFC 7636 Appendix B test vector:
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let expected_challenge = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert_eq!(derive_s256_challenge(verifier), expected_challenge);

        let (v, c) = generate_pkce_pair().expect("pkce");
        // 64 bytes -> ceil(64 * 4 / 3) = 86 base64url chars without padding.
        assert_eq!(v.len(), 86);
        assert_eq!(c, derive_s256_challenge(&v));
        assert!(!v.contains('='));
        assert!(!c.contains('='));
    }

    #[test]
    fn validate_sign_in_url_enforces_origin_path_and_blocks_traversal_and_userinfo() {
        let ok = validate_sign_in_url(
            "https://console.mistral.ai/api/vibe/sign-in/abc/poll?x=1",
            "https://console.mistral.ai/api",
            false,
        )
        .expect("valid");
        assert_eq!(
            ok,
            "https://console.mistral.ai/api/vibe/sign-in/abc/poll?x=1"
        );

        // Origin mismatch rejected when rewrite is disabled.
        assert!(validate_sign_in_url(
            "https://evil.example/api/vibe/sign-in/abc/poll",
            "https://console.mistral.ai/api",
            false,
        )
        .is_err());

        // Split-horizon origin rewrite succeeds when enabled and path is contained.
        let rewritten = validate_sign_in_url(
            "https://internal-console.corp:8443/api/vibe/sign-in/abc/poll?t=1",
            "https://console.mistral.ai/api",
            true,
        )
        .expect("rewritten");
        assert_eq!(
            rewritten,
            "https://console.mistral.ai/api/vibe/sign-in/abc/poll?t=1"
        );

        // Prefix confusion (`/api-evil` vs `/api`) rejected.
        assert!(validate_sign_in_url(
            "https://console.mistral.ai/api-evil/vibe/sign-in",
            "https://console.mistral.ai/api",
            false,
        )
        .is_err());

        // Raw and percent-encoded `..` traversal rejected.
        assert!(validate_sign_in_url(
            "https://console.mistral.ai/api/../other",
            "https://console.mistral.ai/api",
            false,
        )
        .is_err());
        assert!(validate_sign_in_url(
            "https://console.mistral.ai/api/%2e%2e/other",
            "https://console.mistral.ai/api",
            true,
        )
        .is_err());

        // Userinfo rejected.
        assert!(validate_sign_in_url(
            "https://user:pass@console.mistral.ai/api/vibe/sign-in",
            "https://console.mistral.ai/api",
            false,
        )
        .is_err());
        assert!(validate_sign_in_url(
            "https://user:pass@internal.corp/api/vibe/sign-in",
            "https://console.mistral.ai/api",
            true,
        )
        .is_err());
    }

    #[test]
    fn detects_error_code_9004_shapes() {
        assert!(has_error_code(r#"{"error_code":9004}"#, 9004));
        assert!(has_error_code(r#"{"detail":{"error_code":"9004"}}"#, 9004));
        assert!(has_error_code(r#"{"error":{"code":9004}}"#, 9004));
        assert!(!has_error_code(r#"{"error_code":9005}"#, 9004));
    }

    #[tokio::test]
    async fn poll_maps_410_to_expired_and_exchange_handles_403_9004() {
        use axum::{http::StatusCode, routing::get, routing::post, Router};
        use tokio::net::TcpListener;

        let app = Router::new()
            .route(
                "/api/vibe/sign-in/proc-1/poll",
                get(|| async { StatusCode::GONE }),
            )
            .route(
                "/api/vibe/sign-in/proc-1/exchange",
                post(|| async {
                    (
                        StatusCode::FORBIDDEN,
                        r#"{"error_code":9004,"message":"ineligible"}"#,
                    )
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let base = format!("http://127.0.0.1:{port}");
        let client = BrowserSignInClient::new(
            reqwest::Client::new(),
            &base,
            "mistral-client-python/Mistral-Vibe/3.1.5",
            false,
        );

        let poll_res = client
            .poll(&format!("{base}/api/vibe/sign-in/proc-1/poll"))
            .await
            .expect("poll 410");
        assert_eq!(poll_res.status, "expired");
        assert!(poll_res.exchange_token.is_none());

        let err = client
            .exchange("proc-1", "tok", "ver")
            .await
            .expect_err("403 9004");
        match err {
            ProxyError::AuthFailed(msg) => {
                assert!(msg.contains("Your current workspace can't be used for Mistral Vibe"));
            }
            other => panic!("expected AuthFailed, got {other:?}"),
        }

        server.abort();
    }
}
