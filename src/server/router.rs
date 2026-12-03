//! Axum router assembly, optional bearer auth middleware, admin origin/host guard,
//! scoped CORS, and graceful shutdown.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use axum::{
    extract::{DefaultBodyLimit, Request, State},
    http::{
        header::{self, AUTHORIZATION},
        Method, StatusCode,
    },
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, patch, post},
    Json, Router,
};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tower_http::{cors::CorsLayer, trace::TraceLayer};
use url::Url;

use crate::error::{OpenAiErrorBody, OpenAiErrorEnvelope, ProxyError};
use crate::server::{
    admin,
    routes::{self, AppState},
};

/// Maximum incoming request body size (64 MiB) to accommodate 1M-context sessions and base64 images.
const MAX_REQUEST_BODY_BYTES: usize = 64 * 1024 * 1024;

/// Build the complete OpenAI-compatible + Admin Management + Web UI Axum [`Router`].
pub fn build_router(state: Arc<AppState>) -> Router {
    let openai_protected = Router::new()
        .route("/v1/models", get(routes::list_models))
        .route("/models", get(routes::list_models))
        .route("/v1/usage", get(admin::get_usage))
        .route("/usage", get(admin::get_usage))
        .route("/v1/models/{*id}", get(routes::get_model))
        .route("/models/{*id}", get(routes::get_model))
        .route("/v1/chat/completions", post(routes::chat_completions))
        .route("/chat/completions", post(routes::chat_completions))
        .route_layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            require_proxy_auth,
        ));

    // Apply permissive CORS ONLY to OpenAI-compatible API and health routes,
    // never to `/api/admin/*` or `/ui/*`.
    let openai_and_health = Router::new()
        .route("/", get(routes::health))
        .route("/health", get(routes::health))
        .merge(openai_protected)
        .layer(CorsLayer::permissive());

    let admin_protected = Router::new()
        .route("/api/admin/overview", get(admin::get_overview))
        .route("/api/admin/usage", get(admin::get_usage))
        .route(
            "/api/admin/accounts",
            get(admin::list_accounts).post(admin::create_account),
        )
        .route(
            "/api/admin/accounts/browser-login/start",
            post(admin::start_browser_login),
        )
        .route(
            "/api/admin/accounts/browser-login/{session_id}",
            get(admin::get_browser_login_status),
        )
        .route(
            "/api/admin/accounts/{id}",
            patch(admin::update_account).delete(admin::delete_account),
        )
        .route("/api/admin/accounts/{id}/test", post(admin::test_account))
        .route("/api/admin/settings", patch(admin::update_settings))
        .route("/api/admin/models", get(admin::get_admin_models))
        .route("/api/admin/models/refresh", post(admin::refresh_admin_models))
        .route("/api/admin/pi-config", get(admin::get_pi_config))
        .route("/api/admin/pi-config/write", post(admin::write_pi_config))
        .route_layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            require_proxy_auth,
        ));

    let admin_routes = Router::new()
        .route("/api/admin/auth-status", get(admin::auth_status))
        .merge(admin_protected)
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            admin_origin_host_guard,
        ));

    let ui_routes = Router::new()
        .route("/ui", get(|| async { axum::response::Redirect::permanent("/ui/") }))
        .route("/ui/", get(admin::serve_ui_index))
        .route("/ui/{*path}", get(admin::serve_ui_asset));

    Router::new()
        .merge(openai_and_health)
        .merge(admin_routes)
        .merge(ui_routes)
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BODY_BYTES))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

fn forbidden_response(message: &str) -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(OpenAiErrorEnvelope {
            error: OpenAiErrorBody {
                message: message.to_owned(),
                error_type: "forbidden_error".to_owned(),
                param: None,
                code: Some("forbidden".to_owned()),
            },
        }),
    )
        .into_response()
}

fn strip_ipv6_brackets(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host)
}

fn is_loopback_host(host: &str) -> bool {
    let bare = strip_ipv6_brackets(host);
    bare.eq_ignore_ascii_case("localhost")
        || bare.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn is_ip_literal(host: &str) -> bool {
    strip_ipv6_brackets(host).parse::<IpAddr>().is_ok()
}

fn is_unspecified_host(host: &str) -> bool {
    strip_ipv6_brackets(host)
        .parse::<IpAddr>()
        .is_ok_and(|ip| ip.is_unspecified())
}

fn hosts_match_for_admin(candidate: &str, expected: &str, bound_is_loopback: bool) -> bool {
    let cand_bare = strip_ipv6_brackets(candidate);
    let exp_bare = strip_ipv6_brackets(expected);
    if cand_bare.eq_ignore_ascii_case(exp_bare) {
        return true;
    }
    bound_is_loopback && is_loopback_host(cand_bare)
}

fn validate_admin_origin(
    origin_raw: &str,
    expected: &Url,
    bound_is_loopback: bool,
    bound_is_unspecified: bool,
    validated_host: Option<&str>,
) -> bool {
    let trimmed = origin_raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("null") {
        return false;
    }
    let Ok(parsed) = Url::parse(trimmed) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    if parsed.path() != "/" || parsed.query().is_some() || parsed.fragment().is_some() {
        return false;
    }
    let Some(origin_host) = parsed.host_str().filter(|h| !h.is_empty()) else {
        return false;
    };
    let Some(expected_host) = expected.host_str().filter(|h| !h.is_empty()) else {
        return false;
    };
    if !parsed.scheme().eq_ignore_ascii_case(expected.scheme()) {
        return false;
    }
    if parsed.port_or_known_default() != expected.port_or_known_default() {
        return false;
    }
    if bound_is_unspecified {
        if let Some(req_host) = validated_host {
            return hosts_match_for_admin(origin_host, req_host, is_loopback_host(req_host));
        }
        return is_loopback_host(origin_host) || is_ip_literal(origin_host);
    }
    hosts_match_for_admin(origin_host, expected_host, bound_is_loopback)
}

fn validate_admin_host(
    host_raw: &str,
    expected: &Url,
    bound_is_loopback: bool,
    bound_is_unspecified: bool,
) -> Option<String> {
    let trimmed = host_raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
        || trimmed.contains(['/', '\\', '@', '?', '#'])
    {
        return None;
    }
    let Ok(parsed) = Url::parse(&format!("{}://{trimmed}", expected.scheme())) else {
        return None;
    };
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.path() != "/"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    if parsed.port_or_known_default() != expected.port_or_known_default() {
        return None;
    }
    let candidate_host = parsed.host_str().filter(|h| !h.is_empty())?;
    let expected_host = expected.host_str().filter(|h| !h.is_empty())?;
    let allowed = if bound_is_unspecified {
        is_loopback_host(candidate_host) || is_ip_literal(candidate_host)
    } else {
        hosts_match_for_admin(candidate_host, expected_host, bound_is_loopback)
    };
    allowed.then(|| candidate_host.to_owned())
}

/// CSRF, cross-origin, and DNS-rebinding protection middleware applied to all `/api/admin/*` routes.
async fn admin_origin_host_guard(
    State(state): State<Arc<AppState>>,
    req: Request,
    next: Next,
) -> Response {
    let Ok(expected_url) = Url::parse(&state.listen_url) else {
        return forbidden_response("Admin API listen origin is invalid");
    };
    let Some(expected_host) = expected_url.host_str().filter(|h| !h.is_empty()) else {
        return forbidden_response("Admin API listen host is invalid");
    };
    let bound_is_loopback = is_loopback_host(expected_host);
    let bound_is_unspecified = is_unspecified_host(expected_host);

    // Reject duplicate Host or Origin headers to prevent header smuggling.
    let hosts: Vec<_> = req.headers().get_all(header::HOST).iter().collect();
    if hosts.len() > 1 {
        return forbidden_response("Duplicate Host headers are not permitted");
    }
    let validated_host = if let Some(host_val) = hosts.first() {
        let Ok(host_str) = host_val.to_str() else {
            return forbidden_response("Invalid Host header");
        };
        let Some(host_name) = validate_admin_host(
            host_str,
            &expected_url,
            bound_is_loopback,
            bound_is_unspecified,
        ) else {
            return forbidden_response("Mismatched Host header rejected (DNS rebinding guard)");
        };
        Some(host_name)
    } else {
        None
    };

    let origins: Vec<_> = req.headers().get_all(header::ORIGIN).iter().collect();
    if origins.len() > 1 {
        return forbidden_response("Duplicate Origin headers are not permitted");
    }
    if let Some(origin_val) = origins.first() {
        let Ok(origin_str) = origin_val.to_str() else {
            return forbidden_response("Invalid Origin header");
        };
        if !validate_admin_origin(
            origin_str,
            &expected_url,
            bound_is_loopback,
            bound_is_unspecified,
            validated_host.as_deref(),
        ) {
            return forbidden_response("Cross-origin request to Admin API rejected");
        }
    }

    next.run(req).await
}

/// Optional downstream bearer authentication middleware.
/// Enforced only when `state.config.proxy_api_key` is configured.
async fn require_proxy_auth(
    State(state): State<Arc<AppState>>,
    req: Request,
    next: Next,
) -> Response {
    if req.method() == Method::OPTIONS {
        return next.run(req).await;
    }

    let Some(expected) = state.config.proxy_api_key.as_deref() else {
        return next.run(req).await;
    };

    let provided = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|raw| raw.strip_prefix("Bearer ").or_else(|| raw.strip_prefix("bearer ")))
        .or_else(|| req.headers().get("x-api-key").and_then(|v| v.to_str().ok()))
        .map(str::trim);

    let expected_digest = Sha256::digest(expected.as_bytes());
    let authorized = provided.is_some_and(|token| {
        let token_digest = Sha256::digest(token.as_bytes());
        bool::from(token_digest.ct_eq(&expected_digest))
    });

    if !authorized {
        let mut resp = ProxyError::AuthFailed(
            "Invalid or missing proxy API key in Authorization header".to_owned(),
        )
        .into_response();
        *resp.status_mut() = StatusCode::UNAUTHORIZED;
        return resp;
    }

    next.run(req).await
}

/// Bind and serve the HTTP proxy with graceful shutdown on Ctrl+C / SIGTERM.
pub async fn serve(addr: SocketAddr, state: Arc<AppState>) -> anyhow::Result<()> {
    let app = build_router(state);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            tracing::warn!(error = %err, "failed to install Ctrl+C handler");
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(err) => {
                tracing::warn!(error = %err, "failed to install SIGTERM handler");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => tracing::info!("received Ctrl+C, shutting down proxy"),
        _ = terminate => tracing::info!("received SIGTERM, shutting down proxy"),
    }
}
