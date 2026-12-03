//! Admin Management REST API (`/api/admin/*`) and static Rune Web UI (`/ui/*`) handlers.

use std::collections::HashMap;
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::{
    body::Body,
    extract::{rejection::JsonRejection, Path as AxumPath, Query, State},
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{Html, IntoResponse, Response},
    Json,
};
use bytes::Bytes;
use chrono::Utc;
use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::accounts::{
    format_whoami_plan, redact_proxy_url, validate_proxy_url, AccountSummary, AccountTestResult,
    NewAccountInput, RoutingStrategy, UpdateAccountInput,
};
use crate::auth::{
    browser_sign_in::{generate_pkce_pair, BrowserSignInClient},
    build_http_client_with_proxy, make_api_key_credential, whoami, CredentialSource,
};
use crate::catalog::ModelInfo;
use crate::config::VIBE_VERSION;
use crate::error::ProxyError;
use crate::server::{
    embedded_ui,
    pi_config::{
        build_pi_models_file_json, default_pi_models_path, merge_into_pi_models_file,
        PiProviderOptions,
    },
    routes::{refresh_catalog_now, AppState},
};

const BROWSER_LOGIN_POLL_INTERVAL: Duration = Duration::from_secs(3);
const MAX_CONSECUTIVE_POLL_FAILURES: usize = 3;
const BROWSER_LOGIN_SESSION_TTL: Duration = Duration::from_secs(15 * 60);
const MAX_CONCURRENT_PENDING_BROWSER_LOGINS: usize = 16;

/// Summary returned by `GET /api/admin/overview` and `PATCH /api/admin/settings`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminOverviewResponse {
    pub service: String,
    pub version: String,
    pub vibe_version: String,
    pub license: String,
    pub uptime_secs: u64,
    pub listen_url: String,
    pub openai_base_url: String,
    pub default_api_base: String,
    pub routing_strategy: RoutingStrategy,
    pub default_model: Option<String>,
    pub normalize_tool_call_ids: bool,
    pub auth_required: bool,
    pub accounts_total: usize,
    pub accounts_enabled: usize,
    pub accounts_healthy: usize,
    pub models_count: usize,
    pub total_requests: u64,
    pub total_errors: u64,
    pub total_prompt_tokens: u64,
    pub total_completion_tokens: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthStatusResponse {
    pub auth_required: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountsListResponse {
    pub routing_strategy: RoutingStrategy,
    pub accounts: Vec<AccountSummary>,
}

#[derive(Clone, Deserialize)]
pub struct CreateAccountRequest {
    pub label: String,
    pub api_key: String,
    #[serde(default)]
    pub proxy_url: Option<String>,
    #[serde(default)]
    pub api_base: Option<String>,
    #[serde(default)]
    pub console_base_url: Option<String>,
    #[serde(default)]
    pub priority: Option<u32>,
    #[serde(default)]
    pub weight: Option<u32>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

impl fmt::Debug for CreateAccountRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CreateAccountRequest")
            .field("label", &self.label)
            .field("api_key", &"[REDACTED]")
            .field(
                "proxy_url",
                &self.proxy_url.as_deref().map(redact_proxy_url),
            )
            .field("api_base", &self.api_base)
            .field("console_base_url", &self.console_base_url)
            .field("priority", &self.priority)
            .field("weight", &self.weight)
            .field("enabled", &self.enabled)
            .finish()
    }
}

#[derive(Clone, Default, Deserialize)]
pub struct UpdateAccountRequest {
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub proxy_url: Option<String>,
    #[serde(default)]
    pub api_base: Option<String>,
    #[serde(default)]
    pub console_base_url: Option<String>,
    #[serde(default)]
    pub priority: Option<u32>,
    #[serde(default)]
    pub weight: Option<u32>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub clear_cooldown: Option<bool>,
}

impl fmt::Debug for UpdateAccountRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpdateAccountRequest")
            .field("label", &self.label)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field(
                "proxy_url",
                &self.proxy_url.as_deref().map(redact_proxy_url),
            )
            .field("api_base", &self.api_base)
            .field("console_base_url", &self.console_base_url)
            .field("priority", &self.priority)
            .field("weight", &self.weight)
            .field("enabled", &self.enabled)
            .field("clear_cooldown", &self.clear_cooldown)
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteAccountResponse {
    pub deleted: bool,
    pub id: String,
}

#[derive(Clone, Default, Deserialize)]
pub struct StartBrowserLoginRequest {
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub proxy_url: Option<String>,
    #[serde(default)]
    pub console_base_url: Option<String>,
}

impl fmt::Debug for StartBrowserLoginRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StartBrowserLoginRequest")
            .field("label", &self.label)
            .field(
                "proxy_url",
                &self.proxy_url.as_deref().map(redact_proxy_url),
            )
            .field("console_base_url", &self.console_base_url)
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StartBrowserLoginResponse {
    pub session_id: String,
    pub sign_in_url: String,
    pub expires_in_secs: u64,
}

/// Live state tracked for an in-flight browser PKCE login started via Admin API.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowserLoginSession {
    pub status: String,
    pub account: Option<AccountSummary>,
    pub error: Option<String>,
    #[serde(skip, default = "Instant::now")]
    pub updated_at: Instant,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct UpdateSettingsRequest {
    #[serde(default)]
    pub routing_strategy: Option<RoutingStrategy>,
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub normalize_tool_call_ids: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminModelItem {
    pub id: String,
    pub display_name: String,
    pub publisher: String,
    pub recommended: bool,
    pub context_window: u32,
    pub max_output_tokens: u32,
    pub supports_vision: bool,
    pub reasoning_levels: Vec<String>,
    pub can_turn_off_reasoning: bool,
    pub aliases: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminModelsResponse {
    pub models: Vec<AdminModelItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminModelsRefreshResponse {
    pub refreshed: bool,
    pub models: Vec<AdminModelItem>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct PiConfigQuery {
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub dynamic: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PiConfigPreviewResponse {
    pub provider: String,
    pub default_path: String,
    pub json: Value,
    pub pretty_json: String,
}

#[derive(Clone, Default, Deserialize)]
pub struct WritePiConfigRequest {
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub dynamic: Option<bool>,
}

impl fmt::Debug for WritePiConfigRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WritePiConfigRequest")
            .field("provider", &self.provider)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("dynamic", &self.dynamic)
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WritePiConfigResponse {
    pub written: bool,
    pub path: String,
}

/// `GET /api/admin/auth-status` (unprotected helper for Web/Desktop UI login prompt).
pub async fn auth_status(State(state): State<Arc<AppState>>) -> Json<AuthStatusResponse> {
    Json(AuthStatusResponse {
        auth_required: state.config.proxy_api_key.is_some(),
    })
}

async fn build_overview(state: &AppState) -> AdminOverviewResponse {
    let stats = state.accounts.stats();
    let runtime = state.current_runtime_settings();
    let models_count = state.catalog.list_models().await.len();
    let listen_url = state.listen_url.clone();
    let openai_base_url = format!("{}/v1", listen_url.trim_end_matches('/'));

    AdminOverviewResponse {
        service: "miserable-proxy".to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        vibe_version: VIBE_VERSION.to_owned(),
        license: "Apache-2.0".to_owned(),
        uptime_secs: state.started_at.elapsed().as_secs(),
        listen_url,
        openai_base_url,
        default_api_base: state.config.api_base.clone(),
        routing_strategy: stats.routing_strategy,
        default_model: runtime.default_model,
        normalize_tool_call_ids: runtime.normalize_tool_call_ids,
        auth_required: state.config.proxy_api_key.is_some(),
        accounts_total: stats.accounts_total,
        accounts_enabled: stats.accounts_enabled,
        accounts_healthy: stats.accounts_healthy,
        models_count,
        total_requests: stats.total_requests,
        total_errors: stats.total_errors,
        total_prompt_tokens: stats.total_prompt_tokens,
        total_completion_tokens: stats.total_completion_tokens,
    }
}

/// `GET /api/admin/overview`
pub async fn get_overview(State(state): State<Arc<AppState>>) -> Json<AdminOverviewResponse> {
    Json(build_overview(&state).await)
}

/// `GET /api/admin/accounts`
pub async fn list_accounts(State(state): State<Arc<AppState>>) -> Json<AccountsListResponse> {
    Json(AccountsListResponse {
        routing_strategy: state.accounts.routing_strategy(),
        accounts: state.accounts.list_summaries(),
    })
}

/// `POST /api/admin/accounts`
pub async fn create_account(
    State(state): State<Arc<AppState>>,
    payload: Result<Json<CreateAccountRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<AccountSummary>), ProxyError> {
    let Json(req) = payload.map_err(|rej| ProxyError::InvalidRequest(rej.body_text()))?;
    let summary = state.accounts.add_account(NewAccountInput {
        label: req.label,
        api_key: req.api_key,
        proxy_url: req.proxy_url,
        api_base: req.api_base,
        console_base_url: req.console_base_url,
        priority: req.priority,
        weight: req.weight,
        enabled: req.enabled,
        plan: None,
        workspace_name: None,
        email: None,
    })?;
    Ok((StatusCode::CREATED, Json(summary)))
}

/// `PATCH /api/admin/accounts/{id}`
pub async fn update_account(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
    payload: Result<Json<UpdateAccountRequest>, JsonRejection>,
) -> Result<Json<AccountSummary>, ProxyError> {
    let Json(req) = payload.map_err(|rej| ProxyError::InvalidRequest(rej.body_text()))?;
    let summary = state.accounts.update_account(
        &id,
        UpdateAccountInput {
            label: req.label,
            api_key: req.api_key,
            proxy_url: req.proxy_url,
            api_base: req.api_base,
            console_base_url: req.console_base_url,
            priority: req.priority,
            weight: req.weight,
            enabled: req.enabled,
            clear_cooldown: req.clear_cooldown,
        },
    )?;
    Ok(Json(summary))
}

/// `DELETE /api/admin/accounts/{id}`
pub async fn delete_account(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<DeleteAccountResponse>, ProxyError> {
    state.accounts.delete_account(&id)?;
    Ok(Json(DeleteAccountResponse { deleted: true, id }))
}

/// `POST /api/admin/accounts/{id}/test`
pub async fn test_account(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<AccountTestResult>, ProxyError> {
    let result = state.accounts.test_account(&id).await?;
    Ok(Json(result))
}

fn prune_browser_login_sessions(sessions: &mut HashMap<String, BrowserLoginSession>, now: Instant) {
    sessions.retain(|_, session| {
        now.saturating_duration_since(session.updated_at) < BROWSER_LOGIN_SESSION_TTL
    });
}

/// `POST /api/admin/accounts/browser-login/start`
pub async fn start_browser_login(
    State(state): State<Arc<AppState>>,
    payload: Result<Json<StartBrowserLoginRequest>, JsonRejection>,
) -> Result<Json<StartBrowserLoginResponse>, ProxyError> {
    let Json(req) = payload.map_err(|rej| ProxyError::InvalidRequest(rej.body_text()))?;

    {
        let mut sessions = state.browser_logins.write().await;
        prune_browser_login_sessions(&mut sessions, Instant::now());
        let pending_count = sessions.values().filter(|s| s.status == "pending").count();
        if pending_count >= MAX_CONCURRENT_PENDING_BROWSER_LOGINS {
            return Err(ProxyError::TooManyRequests(
                "Too many concurrent pending browser login sessions; please try again later"
                    .to_owned(),
            ));
        }
    }

    let proxy_url = match req.proxy_url {
        None => None,
        Some(raw) if raw.trim().is_empty() => None,
        Some(raw) => Some(validate_proxy_url(&raw)?),
    };

    let console_base_url = req
        .console_base_url
        .map(|s| s.trim().trim_end_matches('/').to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| state.config.console_base_url.clone());

    let http = build_http_client_with_proxy(
        Duration::from_secs(30),
        &state.config,
        false,
        proxy_url.as_deref(),
    )?;

    let client = BrowserSignInClient::new(
        http.clone(),
        console_base_url.clone(),
        state.config.user_agent.clone(),
        state.config.allow_origin_rewrite,
    );

    let (code_verifier, code_challenge) = generate_pkce_pair()?;
    let process = client.create_process(&code_challenge).await?;

    let expires_in_secs =
        u64::try_from((process.expires_at - Utc::now()).num_seconds().max(1)).unwrap_or(300);
    let session_id = format!("bl_{}", &Uuid::new_v4().simple().to_string()[..12]);

    {
        let mut sessions = state.browser_logins.write().await;
        let now = Instant::now();
        prune_browser_login_sessions(&mut sessions, now);
        let pending_count = sessions.values().filter(|s| s.status == "pending").count();
        if pending_count >= MAX_CONCURRENT_PENDING_BROWSER_LOGINS {
            return Err(ProxyError::TooManyRequests(
                "Too many concurrent pending browser login sessions; please try again later"
                    .to_owned(),
            ));
        }
        sessions.insert(
            session_id.clone(),
            BrowserLoginSession {
                status: "pending".to_owned(),
                account: None,
                error: None,
                updated_at: now,
            },
        );
    }

    let state_bg = Arc::clone(&state);
    let session_id_bg = session_id.clone();
    let label_bg = req
        .label
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let sign_in_url = process.sign_in_url.clone();

    tokio::spawn(async move {
        let mut consecutive_failures = 0usize;
        let mut final_state = BrowserLoginSession {
            status: "expired".to_owned(),
            account: None,
            error: Some("Browser sign-in timed out before completion.".to_owned()),
            updated_at: Instant::now(),
        };

        while Utc::now() < process.expires_at {
            let remaining = (process.expires_at - Utc::now())
                .to_std()
                .unwrap_or(Duration::ZERO);
            if remaining.is_zero() {
                break;
            }
            tokio::time::sleep(remaining.min(BROWSER_LOGIN_POLL_INTERVAL)).await;

            match client.poll(&process.poll_url).await {
                Ok(poll_res) => {
                    consecutive_failures = 0;
                    match poll_res.status.to_ascii_lowercase().as_str() {
                        "completed" => {
                            let Some(exchange_token) =
                                poll_res.exchange_token.filter(|t| !t.trim().is_empty())
                            else {
                                final_state = BrowserLoginSession {
                                    status: "failed".to_owned(),
                                    account: None,
                                    error: Some(
                                        "Sign-in completed without an exchange token".to_owned(),
                                    ),
                                    updated_at: Instant::now(),
                                };
                                break;
                            };

                            match client
                                .exchange(&process.process_id, &exchange_token, &code_verifier)
                                .await
                            {
                                Ok(api_key) => {
                                    let cred = make_api_key_credential(
                                        &api_key,
                                        CredentialSource::CliFlag,
                                    );
                                    let info = whoami::fetch_whoami(
                                        &http,
                                        &console_base_url,
                                        &cred,
                                        &state_bg.config.user_agent,
                                    )
                                    .await
                                    .ok();

                                    let derived_label = label_bg
                                        .clone()
                                        .or_else(|| {
                                            info.as_ref().and_then(|i| {
                                                i.email.clone().or_else(|| i.workspace_name.clone())
                                            })
                                        })
                                        .unwrap_or_else(|| "Mistral Browser Account".to_owned());

                                    let api_base = info
                                        .as_ref()
                                        .and_then(|i| i.api_base_url.as_deref())
                                        .map(|u| {
                                            if u.trim_end_matches('/').ends_with("/v1") {
                                                u.trim_end_matches('/').to_owned()
                                            } else {
                                                format!("{}/v1", u.trim_end_matches('/'))
                                            }
                                        });

                                    match state_bg.accounts.add_account(NewAccountInput {
                                        label: derived_label,
                                        api_key,
                                        proxy_url: proxy_url.clone(),
                                        api_base,
                                        console_base_url: if console_base_url
                                            != state_bg.config.console_base_url
                                        {
                                            Some(console_base_url.clone())
                                        } else {
                                            None
                                        },
                                        priority: None,
                                        weight: None,
                                        enabled: Some(true),
                                        plan: info.as_ref().and_then(format_whoami_plan),
                                        workspace_name: info
                                            .as_ref()
                                            .and_then(|i| i.workspace_name.clone()),
                                        email: info.as_ref().and_then(|i| i.email.clone()),
                                    }) {
                                        Ok(summary) => {
                                            final_state = BrowserLoginSession {
                                                status: "completed".to_owned(),
                                                account: Some(summary),
                                                error: None,
                                                updated_at: Instant::now(),
                                            };
                                        }
                                        Err(err) => {
                                            final_state = BrowserLoginSession {
                                                status: "failed".to_owned(),
                                                account: None,
                                                error: Some(err.to_string()),
                                                updated_at: Instant::now(),
                                            };
                                        }
                                    }
                                }
                                Err(err) => {
                                    final_state = BrowserLoginSession {
                                        status: "failed".to_owned(),
                                        account: None,
                                        error: Some(err.to_string()),
                                        updated_at: Instant::now(),
                                    };
                                }
                            }
                            break;
                        }
                        "expired" => {
                            final_state = BrowserLoginSession {
                                status: "expired".to_owned(),
                                account: None,
                                error: Some("Browser sign-in session expired.".to_owned()),
                                updated_at: Instant::now(),
                            };
                            break;
                        }
                        "denied" | "cancelled" | "failed" => {
                            final_state = BrowserLoginSession {
                                status: "failed".to_owned(),
                                account: None,
                                error: Some(format!("Browser sign-in was {}.", poll_res.status)),
                                updated_at: Instant::now(),
                            };
                            break;
                        }
                        _ => {}
                    }
                }
                Err(err) => {
                    consecutive_failures += 1;
                    if consecutive_failures > MAX_CONSECUTIVE_POLL_FAILURES {
                        final_state = BrowserLoginSession {
                            status: "failed".to_owned(),
                            account: None,
                            error: Some(err.to_string()),
                            updated_at: Instant::now(),
                        };
                        break;
                    }
                }
            }
        }

        final_state.updated_at = Instant::now();
        let mut sessions = state_bg.browser_logins.write().await;
        prune_browser_login_sessions(&mut sessions, final_state.updated_at);
        sessions.insert(session_id_bg, final_state);
    });

    Ok(Json(StartBrowserLoginResponse {
        session_id,
        sign_in_url,
        expires_in_secs,
    }))
}

/// `GET /api/admin/accounts/browser-login/{session_id}`
pub async fn get_browser_login_status(
    State(state): State<Arc<AppState>>,
    AxumPath(session_id): AxumPath<String>,
) -> Result<Json<BrowserLoginSession>, ProxyError> {
    let mut sessions = state.browser_logins.write().await;
    prune_browser_login_sessions(&mut sessions, Instant::now());
    let session = sessions.get(&session_id).cloned().ok_or_else(|| {
        ProxyError::NotFound(format!("Browser login session `{session_id}` not found"))
    })?;
    Ok(Json(session))
}

/// `PATCH /api/admin/settings`
pub async fn update_settings(
    State(state): State<Arc<AppState>>,
    payload: Result<Json<UpdateSettingsRequest>, JsonRejection>,
) -> Result<Json<AdminOverviewResponse>, ProxyError> {
    let Json(req) = payload.map_err(|rej| ProxyError::InvalidRequest(rej.body_text()))?;

    if let Some(strategy) = req.routing_strategy {
        state.accounts.set_routing_strategy(strategy)?;
    }

    {
        let mut runtime = state
            .runtime_settings
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(model) = req.default_model {
            let trimmed = model.trim();
            if trimmed.is_empty() {
                runtime.default_model = None;
            } else {
                runtime.default_model = Some(trimmed.to_owned());
            }
        }
        if let Some(norm) = req.normalize_tool_call_ids {
            runtime.normalize_tool_call_ids = norm;
        }
    }

    Ok(Json(build_overview(&state).await))
}

fn model_info_to_admin(model: &ModelInfo) -> AdminModelItem {
    let (reasoning_levels, can_turn_off_reasoning) = match &model.reasoning {
        Some(r) => (r.levels.clone(), r.can_turn_off),
        None => (Vec::new(), false),
    };

    AdminModelItem {
        id: model.id.clone(),
        display_name: model.display_name.clone(),
        publisher: model.publisher.clone(),
        recommended: model.recommended,
        context_window: model.context_window,
        max_output_tokens: model.max_output_tokens,
        supports_vision: model.supports_vision,
        reasoning_levels,
        can_turn_off_reasoning,
        aliases: model.aliases.clone(),
    }
}

/// `GET /api/admin/models`
pub async fn get_admin_models(State(state): State<Arc<AppState>>) -> Json<AdminModelsResponse> {
    let models = state
        .catalog
        .list_models()
        .await
        .iter()
        .map(model_info_to_admin)
        .collect();
    Json(AdminModelsResponse { models })
}

/// `POST /api/admin/models/refresh`
pub async fn refresh_admin_models(
    State(state): State<Arc<AppState>>,
) -> Json<AdminModelsRefreshResponse> {
    let refreshed = refresh_catalog_now(&state).await;
    let models = state
        .catalog
        .list_models()
        .await
        .iter()
        .map(model_info_to_admin)
        .collect();
    Json(AdminModelsRefreshResponse { refreshed, models })
}

fn default_pi_options(
    state: &AppState,
    provider: Option<String>,
    base_url: Option<String>,
    api_key: Option<String>,
    dynamic: Option<bool>,
) -> PiProviderOptions {
    let default_api_key = if state.config.proxy_api_key.is_some() {
        "env:MISERABLE_PROXY_API_KEY".to_owned()
    } else {
        "miserable-proxy".to_owned()
    };

    PiProviderOptions {
        provider_name: provider
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "mistral-vibe".to_owned()),
        base_url: base_url
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("{}/v1", state.listen_url.trim_end_matches('/'))),
        api_key: api_key
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or(default_api_key),
        dynamic_discovery: dynamic.unwrap_or(false),
    }
}

/// `GET /api/admin/pi-config`
pub async fn get_pi_config(
    State(state): State<Arc<AppState>>,
    Query(query): Query<PiConfigQuery>,
) -> Result<Json<PiConfigPreviewResponse>, ProxyError> {
    let opts = default_pi_options(&state, query.provider, query.base_url, None, query.dynamic);
    let models = state.catalog.list_models().await;
    let json = build_pi_models_file_json(&opts, &models);
    let pretty_json = serde_json::to_string_pretty(&json)
        .map_err(|err| ProxyError::Internal(format!("Failed to format Pi config JSON: {err}")))?;

    let target_path = state
        .config
        .pi_models_path
        .clone()
        .unwrap_or_else(default_pi_models_path);

    Ok(Json(PiConfigPreviewResponse {
        provider: opts.provider_name,
        default_path: target_path.display().to_string(),
        json,
        pretty_json,
    }))
}

/// `POST /api/admin/pi-config/write`
pub async fn write_pi_config(
    State(state): State<Arc<AppState>>,
    payload: Result<Json<WritePiConfigRequest>, JsonRejection>,
) -> Result<Json<WritePiConfigResponse>, ProxyError> {
    let Json(req) = payload.map_err(|rej| ProxyError::InvalidRequest(rej.body_text()))?;
    let opts = default_pi_options(&state, req.provider, req.base_url, req.api_key, req.dynamic);
    let target = state
        .config
        .pi_models_path
        .clone()
        .unwrap_or_else(default_pi_models_path);

    let models = state.catalog.list_models().await;
    merge_into_pi_models_file(&target, &opts, &models)?;

    Ok(Json(WritePiConfigResponse {
        written: true,
        path: target.display().to_string(),
    }))
}

/// Resolve the static Web UI directory from `--ui-dir`, `./web-dist`, or `<exe_dir>/web-dist`.
pub fn resolve_ui_dir(configured: Option<&Path>) -> Option<PathBuf> {
    if let Some(dir) = configured.filter(|p| !p.as_os_str().is_empty()) {
        return Some(dir.to_path_buf());
    }
    let cwd_dist = PathBuf::from("web-dist");
    if cwd_dist.join("index.html").is_file() {
        return Some(cwd_dist);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            let sibling = exe_dir.join("web-dist");
            if sibling.join("index.html").is_file() {
                return Some(sibling);
            }
        }
    }
    None
}

/// Describe which Web UI asset source is currently active.
pub fn active_ui_mode(configured: Option<&Path>) -> &'static str {
    if configured.is_some_and(|p| !p.as_os_str().is_empty()) {
        "custom-dir"
    } else if embedded_ui::has_embedded_ui() {
        "embedded"
    } else if resolve_ui_dir(None).is_some() {
        "disk-dir"
    } else {
        "fallback"
    }
}

/// `GET /ui` and `GET /ui/`
pub async fn serve_ui_index(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    serve_ui_relative(&state, &headers, "index.html", true).await
}

/// `GET /ui/{*path}`
pub async fn serve_ui_asset(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(raw_path): AxumPath<String>,
) -> Response {
    let trimmed = raw_path.trim_start_matches('/');
    if trimmed.is_empty() {
        return serve_ui_relative(&state, &headers, "index.html", true).await;
    }
    serve_ui_relative(&state, &headers, trimmed, false).await
}

async fn serve_ui_relative(
    state: &AppState,
    headers: &HeaderMap,
    raw_rel: &str,
    is_index: bool,
) -> Response {
    let Some(rel_path) = sanitize_ui_relative_path(raw_rel) else {
        return (StatusCode::BAD_REQUEST, "Invalid UI asset path").into_response();
    };
    let Some(rel_key) = normalized_rel_key(&rel_path) else {
        return (StatusCode::BAD_REQUEST, "Invalid UI asset path").into_response();
    };

    // 1. Explicit `--ui-dir`: serve strictly from disk.
    if let Some(ui_dir) = state
        .config
        .ui_dir
        .as_deref()
        .filter(|p| !p.as_os_str().is_empty())
    {
        return serve_ui_from_disk(state, ui_dir, &rel_path, is_index).await;
    }

    // 2. Build-time embedded Web UI assets.
    if embedded_ui::has_embedded_ui() {
        return match embedded_ui::lookup_embedded_asset(&rel_key) {
            Some(asset) => serve_embedded_asset(headers, asset),
            None => (StatusCode::NOT_FOUND, "UI asset not found").into_response(),
        };
    }

    // 3. Auto-discovered disk directory (`./web-dist` or `<exe_dir>/web-dist`).
    if let Some(ui_dir) = resolve_ui_dir(None) {
        return serve_ui_from_disk(state, &ui_dir, &rel_path, is_index).await;
    }

    // 4. Built-in HTML fallback when no bundle is available.
    if is_index {
        fallback_ui_html(state)
    } else {
        (StatusCode::NOT_FOUND, "UI asset not found").into_response()
    }
}

fn normalized_rel_key(rel_path: &Path) -> Option<String> {
    let mut parts = Vec::new();
    for comp in rel_path.components() {
        match comp {
            Component::Normal(part) => parts.push(part.to_str()?),
            _ => return None,
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

fn serve_embedded_asset(
    headers: &HeaderMap,
    asset: &'static embedded_ui::EmbeddedAsset,
) -> Response {
    let etag_header = HeaderValue::from_str(asset.etag);

    if embedded_ui::etag_matches(headers, asset.etag) {
        let mut builder = Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"))
            .header(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            )
            .header(
                HeaderName::from_static("content-security-policy"),
                HeaderValue::from_static("frame-ancestors 'none'"),
            );
        if let Ok(etag) = etag_header {
            builder = builder.header(header::ETAG, etag);
        }
        if asset.is_gzip {
            builder = builder.header(header::VARY, HeaderValue::from_static("Accept-Encoding"));
        }
        return builder
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }

    let (body, send_gzip_encoding) = if asset.is_gzip {
        if embedded_ui::accepts_gzip(headers) {
            (Body::from(Bytes::from_static(asset.data)), true)
        } else {
            match embedded_ui::decompress_gzip_with_capacity(asset.data, asset.raw_len) {
                Ok(decompressed) => (Body::from(decompressed), false),
                Err(_) => {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Failed to decompress embedded UI asset",
                    )
                        .into_response();
                }
            }
        }
    } else {
        (Body::from(Bytes::from_static(asset.data)), false)
    };

    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(
            header::CONTENT_TYPE,
            HeaderValue::from_static(asset.content_type),
        )
        .header(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"))
        .header(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        )
        .header(
            HeaderName::from_static("content-security-policy"),
            HeaderValue::from_static("frame-ancestors 'none'"),
        );

    if let Ok(etag) = etag_header {
        builder = builder.header(header::ETAG, etag);
    }
    if asset.is_gzip {
        builder = builder.header(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    }
    if send_gzip_encoding {
        builder = builder.header(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    }

    builder
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn serve_ui_from_disk(
    state: &AppState,
    ui_dir: &Path,
    rel_path: &Path,
    is_index: bool,
) -> Response {
    let candidate = ui_dir.join(rel_path);
    if !candidate.is_file() {
        return if is_index {
            fallback_ui_html(state)
        } else {
            (StatusCode::NOT_FOUND, "UI asset not found").into_response()
        };
    }

    // Verify canonicalized path stays strictly inside canonicalized ui_dir (prevents symlink escape).
    let (Ok(canon_root), Ok(canon_file)) = (
        tokio::fs::canonicalize(ui_dir).await,
        tokio::fs::canonicalize(&candidate).await,
    ) else {
        return (StatusCode::NOT_FOUND, "UI asset not found").into_response();
    };

    if !canon_file.starts_with(&canon_root) {
        return (StatusCode::BAD_REQUEST, "Path traversal rejected").into_response();
    }

    match tokio::fs::read(&canon_file).await {
        Ok(bytes) => {
            let content_type = content_type_for_path(&canon_file);
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, HeaderValue::from_static(content_type))
                .header(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"))
                .header(
                    header::X_CONTENT_TYPE_OPTIONS,
                    HeaderValue::from_static("nosniff"),
                )
                .header(
                    HeaderName::from_static("content-security-policy"),
                    HeaderValue::from_static("frame-ancestors 'none'"),
                )
                .body(Body::from(bytes))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Err(_) => (StatusCode::NOT_FOUND, "UI asset not found").into_response(),
    }
}

/// Strictly validate a relative UI asset path, rejecting `..`, backslashes, drive prefixes,
/// root components, null bytes, or percent-encoded traversal sequences.
pub fn sanitize_ui_relative_path(raw: &str) -> Option<PathBuf> {
    if raw.is_empty() || raw.contains('\0') || raw.contains('\\') {
        return None;
    }

    let decoded = percent_decode_str(raw).decode_utf8().ok()?;
    if decoded.is_empty()
        || decoded.contains('\0')
        || decoded.contains('\\')
        || decoded.starts_with('/')
    {
        return None;
    }

    for seg in decoded.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return None;
        }
    }

    let mut clean = PathBuf::new();
    for comp in Path::new(decoded.as_ref()).components() {
        match comp {
            Component::Normal(part) => clean.push(part),
            Component::CurDir
            | Component::ParentDir
            | Component::RootDir
            | Component::Prefix(_) => return None,
        }
    }

    if clean.as_os_str().is_empty() {
        None
    } else {
        Some(clean)
    }
}

fn content_type_for_path(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("wasm") => "application/wasm",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("ttf") => "font/ttf",
        Some("woff2") => "font/woff2",
        Some("png") => "image/png",
        Some("svg") => "image/svg+xml",
        Some("ico") => "image/x-icon",
        Some("json") => "application/json",
        _ => "application/octet-stream",
    }
}

fn html_escape(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#x27;"),
            other => escaped.push(other),
        }
    }
    escaped
}

fn fallback_ui_html(state: &AppState) -> Response {
    let stats = state.accounts.stats();
    let escaped_listen = html_escape(&state.listen_url);
    let html = format!(
        r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>miserable-proxy</title>
  <style>
    body {{ font-family: system-ui, -apple-system, sans-serif; background: #0f1117; color: #e6e8ef; margin: 0; padding: 2.5rem; line-height: 1.6; }}
    main {{ max-width: 720px; margin: 0 auto; background: #171a23; border: 1px solid #2a2f3d; border-radius: 12px; padding: 2rem; }}
    h1 {{ margin-top: 0; font-size: 1.5rem; }}
    code, pre {{ background: #0b0d12; border-radius: 6px; padding: 0.15rem 0.4rem; font-family: ui-monospace, SFMono-Regular, Menlo, monospace; }}
    pre {{ padding: 0.9rem 1rem; overflow-x: auto; }}
    .meta {{ color: #9aa3b2; font-size: 0.95rem; }}
  </style>
</head>
<body>
  <main>
    <h1>miserable-proxy v{version}</h1>
    <p class="meta">Proxy endpoint: <code>{listen}/v1</code> &middot; Accounts enabled: <strong>{enabled}/{total}</strong> &middot; Strategy: <code>{strategy}</code></p>
    <p>The Rune Web UI bundle (<code>web-dist/index.html</code>) was not found in the configured UI directory.</p>
    <p>To launch the native desktop dashboard or build the Rune Web UI:</p>
    <pre>./scripts/build-web-ui.ps1
# or launch the native Rune desktop app:
miserable-proxy ui</pre>
    <p class="meta">Admin REST API is active at <code>/api/admin/overview</code> and <code>/api/admin/accounts</code>.</p>
  </main>
</body>
</html>"#,
        version = env!("CARGO_PKG_VERSION"),
        listen = escaped_listen,
        enabled = stats.accounts_enabled,
        total = stats.accounts_total,
        strategy = stats.routing_strategy,
    );
    let mut resp = (StatusCode::OK, Html(html)).into_response();
    resp.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp.headers_mut().insert(
        HeaderName::from_static("content-security-policy"),
        HeaderValue::from_static("frame-ancestors 'none'"),
    );
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_ui_relative_path_blocks_traversal_and_allows_nested_assets() {
        assert_eq!(
            sanitize_ui_relative_path("index.html"),
            Some(PathBuf::from("index.html"))
        );
        assert_eq!(
            sanitize_ui_relative_path("assets/app.wasm"),
            Some(PathBuf::from("assets").join("app.wasm"))
        );

        for bad in [
            "",
            "..",
            "../secret.txt",
            "assets/../../secret.txt",
            "%2e%2e/secret.txt",
            "assets/%2e%2e/secret.txt",
            "/etc/passwd",
            "C:\\Windows\\win.ini",
            "a\\b",
            "a\0b",
            "./index.html",
        ] {
            assert!(
                sanitize_ui_relative_path(bad).is_none(),
                "expected `{bad}` to be rejected"
            );
        }
    }

    #[test]
    fn admin_request_debug_impls_redact_secrets_and_html_escape_works() {
        let create = CreateAccountRequest {
            label: "Prod".to_owned(),
            api_key: "sk-secret-create-key-9999".to_owned(),
            proxy_url: Some("socks5h://bob:SuperProxyPass@127.0.0.1:1080".to_owned()),
            api_base: None,
            console_base_url: None,
            priority: None,
            weight: None,
            enabled: None,
        };
        let dbg = format!("{create:?}");
        assert!(!dbg.contains("sk-secret-create-key-9999"));
        assert!(!dbg.contains("SuperProxyPass"));
        assert!(dbg.contains("[REDACTED]"));
        assert!(dbg.contains("socks5h://bob:***@127.0.0.1:1080"));

        let update = UpdateAccountRequest {
            api_key: Some("sk-secret-update-key-8888".to_owned()),
            proxy_url: Some("http://user:UpdatePass@127.0.0.1:8080".to_owned()),
            ..UpdateAccountRequest::default()
        };
        let udbg = format!("{update:?}");
        assert!(!udbg.contains("sk-secret-update-key-8888"));
        assert!(!udbg.contains("UpdatePass"));
        assert!(udbg.contains("[REDACTED]"));

        let bl = StartBrowserLoginRequest {
            label: Some("Browser".to_owned()),
            proxy_url: Some("http://u:BrowserPass@127.0.0.1:8080".to_owned()),
            console_base_url: None,
        };
        let bdbg = format!("{bl:?}");
        assert!(!bdbg.contains("BrowserPass"));
        assert!(bdbg.contains("http://u:***@127.0.0.1:8080"));

        let write_pi = WritePiConfigRequest {
            provider: Some("mistral-vibe".to_owned()),
            base_url: None,
            api_key: Some("sk-secret-pi-token-7777".to_owned()),
            dynamic: Some(false),
        };
        let pdbg = format!("{write_pi:?}");
        assert!(!pdbg.contains("sk-secret-pi-token-7777"));
        assert!(pdbg.contains("[REDACTED]"));

        assert_eq!(
            html_escape("http://127.0.0.1:8787/<script>&\"'"),
            "http://127.0.0.1:8787/&lt;script&gt;&amp;&quot;&#x27;"
        );
    }

    #[test]
    fn browser_login_session_pruning_drops_expired_entries() {
        let now = Instant::now();
        let old = now
            .checked_sub(BROWSER_LOGIN_SESSION_TTL + Duration::from_secs(1))
            .unwrap_or(now);
        let mut sessions = HashMap::new();
        sessions.insert(
            "old".to_owned(),
            BrowserLoginSession {
                status: "completed".to_owned(),
                account: None,
                error: None,
                updated_at: old,
            },
        );
        sessions.insert(
            "fresh".to_owned(),
            BrowserLoginSession {
                status: "pending".to_owned(),
                account: None,
                error: None,
                updated_at: now,
            },
        );
        prune_browser_login_sessions(&mut sessions, now);
        if old != now {
            assert!(!sessions.contains_key("old"));
        }
        assert!(sessions.contains_key("fresh"));
    }
}

/// Cache TTL for billing reads; Vibe re-reads its allowance after a turn at most once a minute.
const USAGE_CACHE_TTL: Duration = Duration::from_secs(60);

/// Query for `GET /api/admin/usage` and `GET /v1/usage`.
#[derive(Debug, Deserialize)]
pub struct UsageQuery {
    /// Bypass the one-minute cache.
    #[serde(default)]
    pub refresh: bool,
    /// Read a specific account's billing instead of the first enabled account.
    #[serde(default)]
    pub account: Option<String>,
}

/// `GET /api/admin/usage` and `GET /v1/usage`
///
/// `POST`-free read of the Vibe plan and both monthly budgets, plus the normalized
/// quota shape CLIProxyAPI's declarative `quota_probe` consumes.
pub async fn get_usage(
    State(state): State<Arc<AppState>>,
    Query(query): Query<UsageQuery>,
) -> Json<crate::auth::billing::UsageResponse> {
    Json(usage_snapshot(&state, query.refresh, query.account.as_deref()).await)
}

async fn usage_snapshot(
    state: &AppState,
    force: bool,
    account: Option<&str>,
) -> crate::auth::billing::UsageResponse {
    if !force && account.is_none() {
        let cache = state.usage_cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, cached)) = cache.as_ref() {
            if at.elapsed() < USAGE_CACHE_TTL {
                return cached.clone();
            }
        }
    }

    let usage = match state.accounts.fetch_billing(account).await {
        Ok((summary, read)) => crate::auth::billing::UsageResponse::from_read(
            &summary.id,
            &summary.label,
            summary.plan,
            read,
        ),
        Err(err) => crate::auth::billing::UsageResponse::unavailable(err.to_string()),
    };

    if account.is_none() {
        *state.usage_cache.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((Instant::now(), usage.clone()));
    }
    usage
}
