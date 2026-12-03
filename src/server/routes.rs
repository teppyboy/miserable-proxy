//! Axum HTTP handlers for the OpenAI-compatible proxy API.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use axum::{
    extract::{rejection::JsonRejection, Path, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    Json,
};
use futures_util::StreamExt;
use serde::Serialize;

use crate::accounts::AccountPool;
use crate::auth::AuthManager;
use crate::catalog::ModelCatalog;
use crate::config::{ProxyConfig, VIBE_VERSION};
use crate::error::ProxyError;
use crate::protocol::{
    openai::{model_info_to_openai, OpenAiChatRequest, OpenAiModelList},
    translate_req::translate_request,
    translate_resp::{aggregate_chunks, StreamTranslator},
};
use crate::server::admin::BrowserLoginSession;
use crate::upstream::{compute_retry_delay, is_retryable_status, MistralUpstreamClient};

const CATALOG_REFRESH_TTL: Duration = Duration::from_secs(600);

/// Live mutable runtime proxy settings updated via `/api/admin/settings`.
#[derive(Debug, Clone)]
pub struct RuntimeSettings {
    pub default_model: Option<String>,
    pub normalize_tool_call_ids: bool,
}

/// Shared server application state.
pub struct AppState {
    pub config: ProxyConfig,
    pub auth: Arc<AuthManager>,
    pub catalog: Arc<ModelCatalog>,
    pub upstream: Arc<MistralUpstreamClient>,
    pub accounts: Arc<AccountPool>,
    pub runtime_settings: Arc<RwLock<RuntimeSettings>>,
    pub started_at: Instant,
    pub listen_url: String,
    pub browser_logins: Arc<tokio::sync::RwLock<HashMap<String, BrowserLoginSession>>>,
    /// Last billing read, shared by `/api/admin/usage` and `/v1/usage`.
    pub usage_cache: Arc<std::sync::Mutex<Option<(Instant, crate::auth::billing::UsageResponse)>>>,
}

impl AppState {
    /// Construct a new `AppState` with initialized runtime settings and uptime tracking.
    pub fn new(
        config: ProxyConfig,
        auth: Arc<AuthManager>,
        catalog: Arc<ModelCatalog>,
        upstream: Arc<MistralUpstreamClient>,
        accounts: Arc<AccountPool>,
        listen_url: impl Into<String>,
    ) -> Self {
        let runtime_settings = Arc::new(RwLock::new(RuntimeSettings {
            default_model: config.default_model.clone(),
            normalize_tool_call_ids: config.normalize_tool_call_ids,
        }));
        Self {
            config,
            auth,
            catalog,
            upstream,
            accounts,
            runtime_settings,
            started_at: Instant::now(),
            listen_url: listen_url.into().trim_end_matches('/').to_owned(),
            browser_logins: Arc::new(tokio::sync::RwLock::new(HashMap::new())),
            usage_cache: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// Snapshot current runtime settings.
    pub fn current_runtime_settings(&self) -> RuntimeSettings {
        self.runtime_settings
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

#[derive(Serialize)]
struct HealthResponse<'a> {
    status: &'a str,
    service: &'a str,
    version: &'a str,
    vibe_version: &'a str,
    upstream: String,
    auth_required: bool,
    accounts_enabled: usize,
    accounts_usable: usize,
}

/// `GET /health`
///
/// Returns `503 Service Unavailable` when no account is usable, so container healthchecks
/// surface permanently failed (rotated/expired/revoked) or missing accounts.
pub async fn health(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let stats = state.accounts.stats();
    let (status, label) = if stats.accounts_usable > 0 {
        (StatusCode::OK, "ok")
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "unavailable")
    };
    (
        status,
        Json(HealthResponse {
            status: label,
            service: "miserable-proxy",
            version: env!("CARGO_PKG_VERSION"),
            vibe_version: VIBE_VERSION,
            upstream: state.config.api_base.clone(),
            auth_required: state.config.proxy_api_key.is_some(),
            accounts_enabled: stats.accounts_enabled,
            accounts_usable: stats.accounts_usable,
        }),
    )
}

/// Refresh the dynamic model catalog by iterating through candidate pool accounts + their
/// per-account proxies (failing over to the next candidate on failure), falling back to
/// `state.auth` when no pool accounts are configured.
pub async fn refresh_catalog_now(state: &AppState) -> bool {
    match state.accounts.peek_candidates() {
        Ok(candidates) if !candidates.is_empty() => {
            for candidate in candidates {
                let api_base = candidate
                    .api_base
                    .as_deref()
                    .unwrap_or(&state.config.api_base);
                let target_url = format!("{}/model-catalog", api_base.trim_end_matches('/'));
                let cred = match state
                    .accounts
                    .resolve_account_credential(&candidate, &target_url)
                    .await
                {
                    Ok(c) => c,
                    Err(err) => {
                        tracing::debug!(
                            account_id = %candidate.id,
                            error = %err,
                            "model catalog refresh credential resolution failed; trying next candidate"
                        );
                        continue;
                    }
                };
                let client = match state
                    .accounts
                    .http_client_for(candidate.proxy_url.as_deref(), cred.follow_redirects)
                {
                    Ok(c) => c,
                    Err(err) => {
                        tracing::debug!(
                            account_id = %candidate.id,
                            error = %err,
                            "model catalog refresh HTTP client creation failed; trying next candidate"
                        );
                        continue;
                    }
                };
                let mut headers = Vec::with_capacity(cred.extra_headers.len() + 1);
                headers.push((
                    "Authorization".to_owned(),
                    format!("Bearer {}", cred.bearer_token),
                ));
                headers.extend(cred.extra_headers);
                match state
                    .catalog
                    .refresh_with_client_strict(
                        &client,
                        api_base,
                        &state.config.user_agent,
                        &headers,
                    )
                    .await
                {
                    Ok(_) => return true,
                    Err(err) => {
                        tracing::debug!(
                            account_id = %candidate.id,
                            error = %err,
                            "model catalog refresh via account pool candidate failed; trying next"
                        );
                    }
                }
            }
            return false;
        }
        Ok(_) | Err(ProxyError::AuthRequired(_)) => {
            // No enabled accounts in pool; fall back to AuthManager below.
        }
        Err(err) => {
            tracing::debug!(error = %err, "no eligible account pool candidates for model catalog refresh");
            return false;
        }
    }

    let target_url = format!("{}/model-catalog", state.config.api_base);
    let Ok(cred) = state.auth.resolve(&target_url).await else {
        return false;
    };
    let mut headers = Vec::with_capacity(cred.extra_headers.len() + 1);
    headers.push((
        "Authorization".to_owned(),
        format!("Bearer {}", cred.bearer_token),
    ));
    headers.extend(cred.extra_headers);
    match state
        .catalog
        .refresh_with_headers(
            &state.config.api_base,
            &state.config.user_agent,
            &headers,
            cred.follow_redirects,
        )
        .await
    {
        Ok(_) => true,
        Err(err) => {
            tracing::debug!(error = %err, "model catalog refresh failed; serving cached/default catalog");
            false
        }
    }
}

/// Refresh the dynamic model catalog if stale (fail-open).
async fn ensure_catalog_fresh(state: &AppState) {
    if !state.catalog.is_stale(CATALOG_REFRESH_TTL).await {
        return;
    }
    let _ = refresh_catalog_now(state).await;
}

/// `GET /v1/models` and `GET /models`
pub async fn list_models(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    ensure_catalog_fresh(&state).await;
    let models = state.catalog.list_models().await;
    let data = models.iter().map(model_info_to_openai).collect();
    Json(OpenAiModelList {
        object: "list".to_owned(),
        data,
    })
}

/// `GET /v1/models/{*id}` and `GET /models/{*id}`
pub async fn get_model(
    State(state): State<Arc<AppState>>,
    Path(model_id): Path<String>,
) -> Result<impl IntoResponse, ProxyError> {
    ensure_catalog_fresh(&state).await;
    let normalized = model_id.trim_start_matches('/');
    let (_canonical, info) = state.catalog.resolve_model(normalized).await;
    let info = info.ok_or_else(|| ProxyError::ModelNotFound(normalized.to_owned()))?;
    Ok(Json(model_info_to_openai(&info)))
}

/// Extract an optional client session affinity header for Mistral prompt-cache routing.
fn extract_client_affinity(headers: &HeaderMap) -> Option<&str> {
    for name in [
        "x-affinity",
        "x-session-affinity",
        "x-session-id",
        "session_id",
        "x-client-request-id",
    ] {
        if let Some(val) = headers.get(name).and_then(|v| v.to_str().ok()) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
    }
    None
}

/// Extract an optional explicit account pin header (`x-miserable-account`).
fn extract_requested_account(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("x-miserable-account")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// `POST /v1/chat/completions` and `POST /chat/completions`
pub async fn chat_completions(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    payload: Result<Json<OpenAiChatRequest>, JsonRejection>,
) -> Result<Response, ProxyError> {
    let Json(mut req) = payload.map_err(|rej| ProxyError::InvalidRequest(rej.body_text()))?;
    ensure_catalog_fresh(&state).await;

    let runtime = state.current_runtime_settings();
    if req.model.trim().is_empty() {
        if let Some(default_model) = runtime.default_model {
            req.model = default_model;
        } else {
            return Err(ProxyError::InvalidRequest(
                "`model` must be a non-empty string".to_owned(),
            ));
        }
    }

    let (canonical_model, model_info) = state.catalog.resolve_model(&req.model).await;
    let client_affinity = extract_client_affinity(&headers);
    let requested_account = extract_requested_account(&headers).map(ToOwned::to_owned);

    let translated = translate_request(
        &req,
        model_info.as_ref(),
        canonical_model,
        client_affinity,
        runtime.normalize_tool_call_ids,
        state.config.min_reasoning_max_tokens,
    )?;

    tracing::debug!(
        requested_model = %translated.requested_model,
        canonical_model = %translated.canonical_model,
        stream = translated.stream,
        messages = req.messages.len(),
        tools = req.tools.as_ref().map_or(0, Vec::len),
        has_affinity = translated.affinity_id.is_some(),
        requested_account = ?requested_account,
        "forwarding chat completion request to Mistral Vibe"
    );

    if translated.stream {
        handle_streaming(state, translated, requested_account.as_deref()).await
    } else {
        handle_non_streaming(state, translated, requested_account.as_deref()).await
    }
}

async fn handle_non_streaming(
    state: Arc<AppState>,
    translated: crate::protocol::translate_req::TranslatedRequest,
    requested_account: Option<&str>,
) -> Result<Response, ProxyError> {
    // The upstream body always streams (as Vibe does); fold the translated chunks back
    // into one message for the OpenAI client that asked for JSON.
    let mut upstream_stream = state
        .upstream
        .chat_completions_stream_for_account(
            &translated.payload,
            translated.affinity_id.as_deref(),
            requested_account,
        )
        .await?;
    let correlation_id = upstream_stream.correlation_id.clone();
    let account_id = upstream_stream.account_id.clone();

    let mut translator = StreamTranslator::new(
        translated.requested_model.clone(),
        translated.tool_id_map.clone(),
    );
    let mut chunks = Vec::new();
    while let Some(frame) = upstream_stream.frames.next().await {
        let raw = frame.map_err(|mut err| {
            if let ProxyError::UpstreamHttp { correlation_id, .. } = &mut err {
                *correlation_id = upstream_stream.correlation_id.clone();
            }
            err
        })?;
        chunks.extend(translator.translate_chunk(&raw)?);
    }
    chunks.extend(translator.finalize());

    let openai_resp = aggregate_chunks(chunks, translated.requested_model.clone());
    if let (Some(acc_id), Some(usage)) = (&account_id, &openai_resp.usage) {
        state
            .accounts
            .record_tokens(acc_id, usage.prompt_tokens, usage.completion_tokens);
    }

    let mut resp = (StatusCode::OK, Json(openai_resp)).into_response();
    attach_correlation_header(&mut resp, correlation_id.as_deref());
    attach_account_header(&mut resp, account_id.as_deref());
    Ok(resp)
}

async fn handle_streaming(
    state: Arc<AppState>,
    translated: crate::protocol::translate_req::TranslatedRequest,
    requested_account: Option<&str>,
) -> Result<Response, ProxyError> {
    let open_stream = || {
        state.upstream.chat_completions_stream_for_account(
            &translated.payload,
            translated.affinity_id.as_deref(),
            requested_account,
        )
    };
    let started = Instant::now();
    let budget = state.config.retry_max_elapsed;
    let mut attempt = 0u32;
    let mut upstream_stream = open_stream().await?;
    // shortcut: retry only in a short prelude; replay later only if clients can reset an SSE response.
    let prelude_deadline = tokio::time::Instant::now() + budget.min(Duration::from_secs(5));

    // Retry only before committing output or the upstream attempt's response headers.
    let (mut translator, first_chunks) = 'attempt: loop {
        let mut translator = StreamTranslator::new(
            translated.requested_model.clone(),
            translated.tool_id_map.clone(),
        );
        while let Ok(Some(frame)) =
            tokio::time::timeout_at(prelude_deadline, upstream_stream.frames.next()).await
        {
            match frame.and_then(|raw| translator.translate_chunk(&raw)) {
                Ok(chunks) if chunks.is_empty() => continue,
                Ok(chunks) => break 'attempt (translator, chunks),
                Err(mut err @ ProxyError::UpstreamHttp { status, .. }) => {
                    if let ProxyError::UpstreamHttp { correlation_id, .. } = &mut err {
                        *correlation_id = upstream_stream.correlation_id.clone();
                    }
                    if !StatusCode::from_u16(status).is_ok_and(is_retryable_status) {
                        return Err(err);
                    }
                    attempt = attempt.saturating_add(1);
                    let Some(delay) = compute_retry_delay(attempt, None, budget, started.elapsed())
                        .filter(|delay| {
                            *delay
                                < prelude_deadline
                                    .saturating_duration_since(tokio::time::Instant::now())
                        })
                    else {
                        return Err(err);
                    };
                    tokio::time::sleep(delay).await;
                    upstream_stream = tokio::time::timeout_at(prelude_deadline, open_stream())
                        .await
                        .map_err(|_| err)??;
                    continue 'attempt;
                }
                Err(err) => return Err(err),
            }
        }
        break (translator, Vec::new());
    };

    let correlation_id = upstream_stream.correlation_id;
    let account_id = upstream_stream.account_id;
    let account_id_for_stream = account_id.clone();
    let accounts_pool = Arc::clone(&state.accounts);
    let mut frames = upstream_stream.frames;

    let sse_stream = async_stream::stream! {
        let mut had_error = false;
        let mut observed_usage: Option<(u64, u64)> = None;

        for chunk in first_chunks {
            if let Some(u) = &chunk.usage {
                observed_usage = Some((u.prompt_tokens, u.completion_tokens));
            }
            if let Ok(data) = serde_json::to_string(&chunk) {
                yield Ok::<Event, Infallible>(Event::default().data(data));
            }
        }

        while let Some(item) = frames.next().await {
            match item {
                Ok(raw_json) => {
                    match translator.translate_chunk(&raw_json) {
                        Ok(chunks) => {
                            for chunk in chunks {
                                if let Some(u) = &chunk.usage {
                                    observed_usage = Some((u.prompt_tokens, u.completion_tokens));
                                }
                                match serde_json::to_string(&chunk) {
                                    Ok(data) => yield Ok::<Event, Infallible>(Event::default().data(data)),
                                    Err(err) => {
                                        tracing::error!(error = %err, "failed to serialize OpenAI SSE chunk");
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            had_error = true;
                            tracing::warn!(error = %err, "upstream SSE chunk translation error");
                            let (_, envelope, _) = err.to_http_parts();
                            if let Ok(err_json) = serde_json::to_string(&envelope) {
                                yield Ok(Event::default().data(err_json));
                            }
                            break;
                        }
                    }
                }
                Err(err) => {
                    had_error = true;
                    tracing::warn!(error = %err, "upstream SSE stream error");
                    let (_, envelope, _) = err.to_http_parts();
                    if let Ok(err_json) = serde_json::to_string(&envelope) {
                        yield Ok(Event::default().data(err_json));
                    }
                    break;
                }
            }
        }

        if !had_error {
            for final_chunk in translator.finalize() {
                if let Some(u) = &final_chunk.usage {
                    observed_usage = Some((u.prompt_tokens, u.completion_tokens));
                }
                if let Ok(data) = serde_json::to_string(&final_chunk) {
                    yield Ok(Event::default().data(data));
                }
            }
        }

        if let (Some(acc_id), Some((pt, ct))) = (account_id_for_stream.as_deref(), observed_usage) {
            accounts_pool.record_tokens(acc_id, pt, ct);
        }

        yield Ok(Event::default().data("[DONE]"));
    };

    let sse = Sse::new(sse_stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keep-alive"),
    );

    let mut resp = sse.into_response();
    resp.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache"),
    );
    resp.headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    attach_correlation_header(&mut resp, correlation_id.as_deref());
    attach_account_header(&mut resp, account_id.as_deref());
    Ok(resp)
}

fn attach_correlation_header(resp: &mut Response, correlation_id: Option<&str>) {
    if let Some(cid) = correlation_id {
        if let Ok(val) = HeaderValue::from_str(cid) {
            resp.headers_mut().insert("mistral-correlation-id", val);
        }
    }
}

fn attach_account_header(resp: &mut Response, account_id: Option<&str>) {
    if let Some(acc_id) = account_id {
        if let Ok(val) = HeaderValue::from_str(acc_id) {
            resp.headers_mut().insert("x-miserable-account-id", val);
        }
    }
}
