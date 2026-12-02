//! Mistral Vibe `/api/vibe/whoami` (API key) and `/api/vibe/account-context` (OIDC) client.

use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::auth::{CredentialKind, ResolvedCredential};
use crate::error::{parse_upstream_error_body, ProxyError};

/// Account, plan, workspace, and tenant URL metadata returned by Mistral Console.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct WhoAmIResult {
    /// Derived human-readable plan label (e.g. `Pro`, `Team`, `PAYG API`).
    pub user_plan: Option<String>,
    /// Raw plan type (`chat`, `mistral_code`, `api`).
    pub plan_type: Option<String>,
    /// Raw plan name (`FREE`, `INDIVIDUAL`, `EDU`, `TEAM`, `F`, `E`, ...).
    pub plan_name: Option<String>,
    /// Mapped from `primitive_access_scope` (`"shared_only" => Some(false)`,
    /// `"personal_and_shared" => Some(true)`).
    pub is_pro_plan: Option<bool>,
    /// Raw `primitive_access_scope` value when provided by `/api/vibe/whoami`.
    pub primitive_access_scope: Option<String>,
    pub workspace_id: Option<String>,
    pub workspace_name: Option<String>,
    pub organization_id: Option<String>,
    pub organization_name: Option<String>,
    pub email: Option<String>,
    /// Sanitized HTTPS tenant API base URL, if returned.
    pub api_base_url: Option<String>,
    /// Sanitized HTTPS tenant Console base URL, if returned.
    pub console_base_url: Option<String>,
    /// Sanitized HTTPS tenant Vibe / Le Chat base URL, if returned.
    pub vibe_base_url: Option<String>,
}

/// Derive the Mistral Vibe display plan name from `(plan_type, plan_name)`.
pub fn derive_user_plan(plan_type: &str, plan_name: &str) -> Option<String> {
    let pt = plan_type.trim().to_ascii_lowercase();
    let pn = plan_name.trim().to_ascii_uppercase();

    match pt.as_str() {
        "chat" => match pn.as_str() {
            "FREE" => Some("Free".to_owned()),
            "INDIVIDUAL" => Some("Pro".to_owned()),
            "EDU" => Some("Student".to_owned()),
            "TEAM" => Some("Team".to_owned()),
            _ => None,
        },
        "mistral_code" => match pn.as_str() {
            "F" => Some("Free Codestral".to_owned()),
            "E" => Some("Code Enterprise".to_owned()),
            _ => None,
        },
        "api" => {
            if pn == "FREE" {
                Some("Free API".to_owned())
            } else {
                Some("PAYG API".to_owned())
            }
        }
        _ => None,
    }
}

/// Validate and normalize a tenant URL returned by whoami/account-context.
///
/// Requires strict `https://`, a non-empty host, no userinfo/query/fragment,
/// and no `..` path traversal segments (raw or percent-encoded).
pub fn sanitize_tenant_url(candidate: &str) -> Option<String> {
    let trimmed = candidate.trim();
    if trimmed.is_empty() || contains_dot_dot(trimmed) {
        return None;
    }

    let parsed = Url::parse(trimmed).ok()?;
    if parsed.scheme() != "https" {
        return None;
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return None;
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }

    Some(parsed.as_str().trim_end_matches('/').to_owned())
}

fn contains_dot_dot(raw_url: &str) -> bool {
    let after_scheme = match raw_url.find("://") {
        Some(idx) => &raw_url[idx + 3..],
        None => raw_url,
    };
    let Some(slash_idx) = after_scheme.find('/') else {
        return false;
    };
    let path_and_more = &after_scheme[slash_idx..];
    let path_end = path_and_more
        .find(['?', '#'])
        .unwrap_or(path_and_more.len());
    let raw_path = &path_and_more[..path_end];

    raw_path.split(['/', '\\']).any(|seg| {
        if seg == ".." {
            return true;
        }
        let decoded = percent_decode_str(seg).decode_utf8_lossy();
        decoded == ".." || decoded.contains('/') || decoded.contains('\\')
    })
}

#[derive(Debug, Deserialize)]
struct RawWhoAmIResponse {
    #[serde(default)]
    plan_type: Option<String>,
    #[serde(default)]
    plan_name: Option<String>,
    #[serde(default)]
    primitive_access_scope: Option<String>,
    #[serde(default)]
    is_pro_plan: Option<bool>,
    #[serde(default)]
    workspace_id: Option<String>,
    #[serde(default)]
    workspace_name: Option<String>,
    #[serde(default)]
    organization_id: Option<String>,
    #[serde(default)]
    organization_name: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default, alias = "api_url")]
    api_base_url: Option<String>,
    #[serde(default, alias = "console_url")]
    console_base_url: Option<String>,
    #[serde(default, alias = "chat_base_url", alias = "vibe_url")]
    vibe_base_url: Option<String>,
}

/// Fetch account/plan metadata from Mistral Console.
///
/// Calls `/api/vibe/whoami` for API keys and `/api/vibe/account-context` for OIDC tokens.
pub async fn fetch_whoami(
    client: &reqwest::Client,
    console_base_url: &str,
    cred: &ResolvedCredential,
    user_agent: &str,
) -> Result<WhoAmIResult, ProxyError> {
    let endpoint = match cred.kind {
        CredentialKind::ApiKey => "/api/vibe/whoami",
        CredentialKind::OidcIdToken => "/api/vibe/account-context",
    };
    let url = format!("{}{}", console_base_url.trim_end_matches('/'), endpoint);

    let mut req = client
        .get(&url)
        .bearer_auth(&cred.bearer_token)
        .header(reqwest::header::USER_AGENT, user_agent);

    for (name, value) in &cred.extra_headers {
        req = req.header(name.as_str(), value.as_str());
    }

    let resp = req.send().await.map_err(|err| {
        ProxyError::UpstreamTransport(format!("Failed to call `{endpoint}`: {err}"))
    })?;

    let status = resp.status();
    let correlation_id = resp
        .headers()
        .get("mistral-correlation-id")
        .and_then(|v| v.to_str().ok())
        .map(ToOwned::to_owned);

    let body = resp.text().await.map_err(|err| {
        ProxyError::UpstreamTransport(format!("Failed to read `{endpoint}` response: {err}"))
    })?;

    if !status.is_success() {
        let (message, error_type, code) = parse_upstream_error_body(&body);
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(ProxyError::UpstreamAuth {
                status: status.as_u16(),
                message,
            });
        }
        return Err(ProxyError::UpstreamHttp {
            status: status.as_u16(),
            message,
            error_type,
            code,
            correlation_id,
        });
    }

    let raw: RawWhoAmIResponse = serde_json::from_str(&body).map_err(|err| {
        ProxyError::AuthFailed(format!("Invalid `{endpoint}` JSON response: {err}"))
    })?;

    Ok(normalize_whoami(raw))
}

fn normalize_whoami(raw: RawWhoAmIResponse) -> WhoAmIResult {
    let user_plan = match (raw.plan_type.as_deref(), raw.plan_name.as_deref()) {
        (Some(pt), Some(pn)) => derive_user_plan(pt, pn),
        (Some(pt), None) => derive_user_plan(pt, ""),
        _ => None,
    };

    let is_pro_plan = match raw.primitive_access_scope.as_deref() {
        Some("shared_only") => Some(false),
        Some("personal_and_shared") => Some(true),
        _ => raw.is_pro_plan,
    };

    WhoAmIResult {
        user_plan,
        plan_type: raw.plan_type,
        plan_name: raw.plan_name,
        is_pro_plan,
        primitive_access_scope: raw.primitive_access_scope,
        workspace_id: raw.workspace_id,
        workspace_name: raw.workspace_name,
        organization_id: raw.organization_id,
        organization_name: raw.organization_name,
        email: raw.email,
        api_base_url: raw.api_base_url.as_deref().and_then(sanitize_tenant_url),
        console_base_url: raw
            .console_base_url
            .as_deref()
            .and_then(sanitize_tenant_url),
        vibe_base_url: raw.vibe_base_url.as_deref().and_then(sanitize_tenant_url),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derive_user_plan_matches_mistral_vibe_table() {
        assert_eq!(derive_user_plan("chat", "FREE").as_deref(), Some("Free"));
        assert_eq!(
            derive_user_plan("chat", "INDIVIDUAL").as_deref(),
            Some("Pro")
        );
        assert_eq!(derive_user_plan("chat", "EDU").as_deref(), Some("Student"));
        assert_eq!(derive_user_plan("chat", "TEAM").as_deref(), Some("Team"));
        assert_eq!(derive_user_plan("chat", "UNKNOWN"), None);

        assert_eq!(
            derive_user_plan("mistral_code", "F").as_deref(),
            Some("Free Codestral")
        );
        assert_eq!(
            derive_user_plan("mistral_code", "E").as_deref(),
            Some("Code Enterprise")
        );
        assert_eq!(derive_user_plan("mistral_code", "X"), None);

        assert_eq!(derive_user_plan("api", "FREE").as_deref(), Some("Free API"));
        assert_eq!(derive_user_plan("api", "PAYG").as_deref(), Some("PAYG API"));
        assert_eq!(derive_user_plan("api", "").as_deref(), Some("PAYG API"));
        assert_eq!(derive_user_plan("other", "FREE"), None);
    }

    #[test]
    fn sanitize_tenant_url_enforces_https_host_and_no_traversal() {
        assert_eq!(
            sanitize_tenant_url("https://api.mistral.ai/v1/").as_deref(),
            Some("https://api.mistral.ai/v1")
        );
        assert_eq!(sanitize_tenant_url("http://api.mistral.ai/v1"), None);
        assert_eq!(sanitize_tenant_url("https://"), None);
        assert_eq!(
            sanitize_tenant_url("https://api.mistral.ai/v1/../admin"),
            None
        );
        assert_eq!(
            sanitize_tenant_url("https://api.mistral.ai/v1/%2e%2e/admin"),
            None
        );
        assert_eq!(
            sanitize_tenant_url("https://user:pass@api.mistral.ai/v1"),
            None
        );
        assert_eq!(
            sanitize_tenant_url("https://api.mistral.ai/v1?foo=bar"),
            None
        );
    }

    #[test]
    fn normalize_whoami_maps_primitive_access_scope_and_sanitizes_urls() {
        let shared: RawWhoAmIResponse = serde_json::from_str(
            r#"{
                "plan_type": "chat",
                "plan_name": "INDIVIDUAL",
                "primitive_access_scope": "shared_only",
                "api_base_url": "https://tenant.mistral.ai/v1/",
                "console_base_url": "http://insecure.example.com"
            }"#,
        )
        .expect("json");
        let norm = normalize_whoami(shared);
        assert_eq!(norm.user_plan.as_deref(), Some("Pro"));
        assert_eq!(norm.is_pro_plan, Some(false));
        assert_eq!(
            norm.api_base_url.as_deref(),
            Some("https://tenant.mistral.ai/v1")
        );
        assert_eq!(norm.console_base_url, None);

        let personal: RawWhoAmIResponse = serde_json::from_str(
            r#"{
                "plan_type": "api",
                "plan_name": "SCALE",
                "primitive_access_scope": "personal_and_shared"
            }"#,
        )
        .expect("json");
        let norm2 = normalize_whoami(personal);
        assert_eq!(norm2.user_plan.as_deref(), Some("PAYG API"));
        assert_eq!(norm2.is_pro_plan, Some(true));
    }

    #[tokio::test]
    async fn account_context_distinguishes_forbidden_from_invalid_credentials() {
        use axum::{http::StatusCode, routing::get, Router};
        let app = Router::new().route(
            "/api/vibe/account-context",
            get(|headers: axum::http::HeaderMap| async move {
                if headers["authorization"] == "Bearer forbidden" {
                    StatusCode::FORBIDDEN
                } else {
                    StatusCode::UNAUTHORIZED
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async { axum::serve(listener, app).await.unwrap() });

        let client = reqwest::Client::new();
        let mut cred = ResolvedCredential {
            kind: CredentialKind::OidcIdToken,
            bearer_token: "forbidden".into(),
            extra_headers: Vec::new(),
            follow_redirects: false,
            source: crate::auth::CredentialSource::OidcSession,
            revision: "test".into(),
        };
        let forbidden = fetch_whoami(&client, &base, &cred, "ua").await.unwrap_err();
        assert!(matches!(
            forbidden,
            ProxyError::UpstreamHttp { status: 403, .. }
        ));
        cred.bearer_token = "unauthorized".into();
        let unauthorized = fetch_whoami(&client, &base, &cred, "ua").await.unwrap_err();
        assert!(matches!(
            unauthorized,
            ProxyError::UpstreamAuth { status: 401, .. }
        ));
    }

    #[tokio::test]
    async fn fetch_whoami_routes_api_key_and_oidc_to_expected_endpoints() {
        use axum::{http::HeaderMap, routing::get, Router};
        use tokio::net::TcpListener;

        use crate::auth::{CredentialSource, ResolvedCredential};

        let app = Router::new()
            .route(
                "/api/vibe/whoami",
                get(|headers: HeaderMap| async move {
                    assert_eq!(
                        headers.get("authorization").and_then(|v| v.to_str().ok()),
                        Some("Bearer sk-test-key")
                    );
                    r#"{"plan_type":"chat","plan_name":"TEAM","primitive_access_scope":"personal_and_shared"}"#
                }),
            )
            .route(
                "/api/vibe/account-context",
                get(|headers: HeaderMap| async move {
                    assert_eq!(
                        headers.get("authorization").and_then(|v| v.to_str().ok()),
                        Some("Bearer oidc-id-token")
                    );
                    assert_eq!(
                        headers
                            .get("x-external-organization-id")
                            .and_then(|v| v.to_str().ok()),
                        Some("org-42")
                    );
                    r#"{"plan_type":"mistral_code","plan_name":"E","workspace_name":"Enterprise WS"}"#
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let base = format!("http://127.0.0.1:{port}");
        let client = reqwest::Client::new();

        let api_cred = ResolvedCredential {
            kind: CredentialKind::ApiKey,
            bearer_token: "sk-test-key".to_owned(),
            extra_headers: Vec::new(),
            follow_redirects: true,
            source: CredentialSource::CliFlag,
            revision: "rev1".to_owned(),
        };
        let res1 = fetch_whoami(&client, &base, &api_cred, "ua")
            .await
            .expect("whoami");
        assert_eq!(res1.user_plan.as_deref(), Some("Team"));
        assert_eq!(res1.is_pro_plan, Some(true));

        let oidc_cred = ResolvedCredential {
            kind: CredentialKind::OidcIdToken,
            bearer_token: "oidc-id-token".to_owned(),
            extra_headers: vec![
                ("x-external-organization-id".to_owned(), "org-42".to_owned()),
                ("x-external-workspace-id".to_owned(), "ws-99".to_owned()),
            ],
            follow_redirects: false,
            source: CredentialSource::OidcSession,
            revision: "rev2".to_owned(),
        };
        let res2 = fetch_whoami(&client, &base, &oidc_cred, "ua")
            .await
            .expect("account-context");
        assert_eq!(res2.user_plan.as_deref(), Some("Code Enterprise"));
        assert_eq!(res2.workspace_name.as_deref(), Some("Enterprise WS"));

        server.abort();
    }
}
