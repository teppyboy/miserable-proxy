//! Axum router assembly, optional bearer auth middleware, CORS, and graceful shutdown.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::{
    extract::{DefaultBodyLimit, Request, State},
    http::{header::AUTHORIZATION, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, patch, post},
    Router,
};
use subtle::ConstantTimeEq;
use tower_http::{cors::CorsLayer, trace::TraceLayer};

use crate::error::ProxyError;
use crate::server::{
    admin,
    routes::{self, AppState},
};

/// Maximum incoming request body size (64 MiB) to accommodate 1M-context sessions and base64 images.
const MAX_REQUEST_BODY_BYTES: usize = 64 * 1024 * 1024;

/// Build the complete OpenAI-compatible + Admin Management + Web UI Axum [`Router`].
pub fn build_router(state: Arc<AppState>) -> Router {
    let protected = Router::new()
        .route("/v1/models", get(routes::list_models))
        .route("/models", get(routes::list_models))
        .route("/v1/models/{*id}", get(routes::get_model))
        .route("/models/{*id}", get(routes::get_model))
        .route("/v1/chat/completions", post(routes::chat_completions))
        .route("/chat/completions", post(routes::chat_completions))
        .route("/api/admin/overview", get(admin::get_overview))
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

    Router::new()
        .route("/", get(routes::health))
        .route("/health", get(routes::health))
        .route("/api/admin/auth-status", get(admin::auth_status))
        .route("/ui", get(|| async { axum::response::Redirect::permanent("/ui/") }))
        .route("/ui/", get(admin::serve_ui_index))
        .route("/ui/{*path}", get(admin::serve_ui_asset))
        .merge(protected)
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BODY_BYTES))
        .layer(CorsLayer::permissive())
        .layer(TraceLayer::new_for_http())
        .with_state(state)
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

    let authorized = provided.is_some_and(|token| {
        token.len() == expected.len() && bool::from(token.as_bytes().ct_eq(expected.as_bytes()))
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
