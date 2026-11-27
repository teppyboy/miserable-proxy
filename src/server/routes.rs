//! Axum HTTP handlers for the OpenAI-compatible proxy API.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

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

use crate::auth::AuthManager;
use crate::catalog::ModelCatalog;
use crate::config::{ProxyConfig, VIBE_VERSION};
use crate::error::ProxyError;
use crate::protocol::{
    openai::{model_info_to_openai, OpenAiChatRequest, OpenAiModelList},
    translate_req::translate_request,
    translate_resp::{translate_non_streaming_response, StreamTranslator},
};
use crate::upstream::MistralUpstreamClient;

const CATALOG_REFRESH_TTL: Duration = Duration::from_secs(600);

/// Shared server application state.
pub struct AppState {
    pub config: ProxyConfig,
    pub auth: Arc<AuthManager>,
    pub catalog: Arc<ModelCatalog>,
    pub upstream: Arc<MistralUpstreamClient>,
}

#[derive(Serialize)]
struct HealthResponse<'a> {
    status: &'a str,
    service: &'a str,
    version: &'a str,
    vibe_version: &'a str,
    upstream: String,
}

/// `GET /health`
pub async fn health(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    Json(HealthResponse {
        status: "ok",
        service: "miserable-proxy",
        version: env!("CARGO_PKG_VERSION"),
        vibe_version: VIBE_VERSION,
        upstream: state.config.api_base.clone(),
    })
}

/// Refresh the dynamic model catalog if stale (fail-open).
async fn ensure_catalog_fresh(state: &AppState) {
    if !state.catalog.is_stale(CATALOG_REFRESH_TTL).await {
        return;
    }
    let target_url = format!("{}/model-catalog", state.config.api_base);
    let Ok(cred) = state.auth.resolve(&target_url).await else {
        return;
    };
    let mut headers = Vec::with_capacity(cred.extra_headers.len() + 1);
    headers.push((
        "Authorization".to_owned(),
        format!("Bearer {}", cred.bearer_token),
    ));
    headers.extend(cred.extra_headers);
    if let Err(err) = state
        .catalog
        .refresh_with_headers(
            &state.config.api_base,
            &state.config.user_agent,
            &headers,
            cred.follow_redirects,
        )
        .await
    {
        tracing::debug!(error = %err, "model catalog refresh failed; serving cached/default catalog");
    }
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

/// `POST /v1/chat/completions` and `POST /chat/completions`
pub async fn chat_completions(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    payload: Result<Json<OpenAiChatRequest>, JsonRejection>,
) -> Result<Response, ProxyError> {
    let Json(mut req) =
        payload.map_err(|rej| ProxyError::InvalidRequest(rej.body_text()))?;
    ensure_catalog_fresh(&state).await;

    if req.model.trim().is_empty() {
        if let Some(default_model) = &state.config.default_model {
            req.model = default_model.clone();
        } else {
            return Err(ProxyError::InvalidRequest(
                "`model` must be a non-empty string".to_owned(),
            ));
        }
    }

    let (canonical_model, model_info) = state.catalog.resolve_model(&req.model).await;
    let client_affinity = extract_client_affinity(&headers);

    let translated = translate_request(
        &req,
        model_info.as_ref(),
        canonical_model,
        client_affinity,
        state.config.normalize_tool_call_ids,
    )?;

    tracing::debug!(
        requested_model = %translated.requested_model,
        canonical_model = %translated.canonical_model,
        stream = translated.stream,
        messages = req.messages.len(),
        tools = req.tools.as_ref().map_or(0, Vec::len),
        has_affinity = translated.affinity_id.is_some(),
        "forwarding chat completion request to Mistral Vibe"
    );

    if translated.stream {
        handle_streaming(state, translated).await
    } else {
        handle_non_streaming(state, translated).await
    }
}

async fn handle_non_streaming(
    state: Arc<AppState>,
    translated: crate::protocol::translate_req::TranslatedRequest,
) -> Result<Response, ProxyError> {
    let upstream_resp = state
        .upstream
        .chat_completions_json(&translated.payload, translated.affinity_id.as_deref())
        .await?;

    let openai_resp = translate_non_streaming_response(
        upstream_resp.body,
        &translated.requested_model,
        &translated.tool_id_map,
    )?;

    let mut resp = (StatusCode::OK, Json(openai_resp)).into_response();
    attach_correlation_header(&mut resp, upstream_resp.correlation_id.as_deref());
    Ok(resp)
}

async fn handle_streaming(
    state: Arc<AppState>,
    translated: crate::protocol::translate_req::TranslatedRequest,
) -> Result<Response, ProxyError> {
    let upstream_stream = state
        .upstream
        .chat_completions_stream(&translated.payload, translated.affinity_id.as_deref())
        .await?;

    let correlation_id = upstream_stream.correlation_id;
    let mut frames = upstream_stream.frames;
    let mut translator = StreamTranslator::new(translated.requested_model, translated.tool_id_map);

    let sse_stream = async_stream::stream! {
        let mut had_error = false;
        while let Some(item) = frames.next().await {
            match item {
                Ok(raw_json) => {
                    match translator.translate_chunk(&raw_json) {
                        Ok(chunks) => {
                            for chunk in chunks {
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
                if let Ok(data) = serde_json::to_string(&final_chunk) {
                    yield Ok(Event::default().data(data));
                }
            }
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
    Ok(resp)
}

fn attach_correlation_header(resp: &mut Response, correlation_id: Option<&str>) {
    if let Some(cid) = correlation_id {
        if let Ok(val) = HeaderValue::from_str(cid) {
            resp.headers_mut().insert("mistral-correlation-id", val);
        }
    }
}
