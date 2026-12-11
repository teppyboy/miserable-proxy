//! Full HTTP integration tests running `miserable-proxy`'s Axum server against
//! a strict mock Mistral Vibe upstream server.

use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::time::Duration;

use axum::{
    body::Body,
    extract::State,
    http::{HeaderMap, HeaderValue, Request, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};
use tokio::sync::Mutex;
use tower::ServiceExt;

use miserable_proxy::{
    accounts::AccountPool,
    auth::{AuthManager, CredentialKind, CredentialSource, ResolvedCredential},
    catalog::ModelCatalog,
    config::ProxyConfig,
    error::ProxyError,
    server::{build_router, routes::AppState},
    upstream::{CredentialProvider, MistralUpstreamClient},
};

struct StaticCreds(String);

impl CredentialProvider for StaticCreds {
    fn resolve<'a>(
        &'a self,
        _target_url: &'a str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<ResolvedCredential, ProxyError>> + Send + 'a>,
    > {
        let token = self.0.clone();
        Box::pin(async move {
            Ok(ResolvedCredential {
                kind: CredentialKind::ApiKey,
                bearer_token: token,
                extra_headers: Vec::new(),
                follow_redirects: true,
                source: CredentialSource::CliFlag,
                revision: "test-rev-1".to_owned(),
            })
        })
    }

    fn on_unauthorized<'a>(
        &'a self,
        _observed_revision: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool, ProxyError>> + Send + 'a>>
    {
        Box::pin(async { Ok(false) })
    }
}

#[derive(Default)]
struct MockUpstreamState {
    captured_requests: Mutex<Vec<(HeaderMap, Value)>>,
    fail_first_n_429: AtomicUsize,
    fail_stream_once: AtomicUsize,
}

/// Strict Mistral validator mirroring real `api.mistral.ai` Pydantic `extra="forbid"` rules.
fn validate_strict_mistral_request(body: &Value) -> Result<(), (StatusCode, Value)> {
    let obj = body.as_object().ok_or((
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({"detail": "body must be object"}),
    ))?;

    for forbidden in [
        "store",
        "stream_options",
        "max_completion_tokens",
        "prompt_cache_key",
        "prompt_cache_retention",
        "service_tier",
        "user",
        "seed",
    ] {
        if obj.contains_key(forbidden) {
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({
                    "object": "error",
                    "type": "invalid_request_error",
                    "message": {
                        "detail": [{
                            "type": "extra_forbidden",
                            "loc": ["body", forbidden],
                            "msg": "Extra inputs are not permitted"
                        }]
                    }
                }),
            ));
        }
    }

    let model = obj.get("model").and_then(Value::as_str).unwrap_or("");
    if let Some(effort) = obj.get("reasoning_effort").and_then(Value::as_str) {
        if model == "mistral-large-4-0" && effort == "none" {
            return Err((
                StatusCode::BAD_REQUEST,
                json!({
                    "object": "error",
                    "message": "reasoning_effort none is not supported for this model",
                    "type": "invalid_request_invalid_args",
                    "code": "3051"
                }),
            ));
        }
        if model == "mistral-large-2512" {
            return Err((
                StatusCode::BAD_REQUEST,
                json!({
                    "object": "error",
                    "message": "reasoning_effort is not supported for this model",
                    "type": "invalid_request_invalid_args",
                    "code": "3051"
                }),
            ));
        }
    }

    if let Some(tools) = obj.get("tools").and_then(Value::as_array) {
        for tool in tools {
            if tool.get("function").and_then(|f| f.get("strict")).is_some() {
                return Err((
                    StatusCode::UNPROCESSABLE_ENTITY,
                    json!({"detail": "function.strict forbidden"}),
                ));
            }
        }
    }

    if let Some(messages) = obj.get("messages").and_then(Value::as_array) {
        let mut image_count = 0usize;
        for msg in messages {
            let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
            if !matches!(role, "system" | "user" | "assistant" | "tool") {
                return Err((
                    StatusCode::UNPROCESSABLE_ENTITY,
                    json!({"detail": format!("invalid role {role}")}),
                ));
            }
            if role == "tool" {
                let id = msg
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if id.len() != 9 || !id.chars().all(|c| c.is_ascii_alphanumeric()) {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        json!({"message": format!("invalid tool_call_id: {id}")}),
                    ));
                }
                if msg
                    .get("name")
                    .and_then(Value::as_str)
                    .is_none_or(|s| s.is_empty())
                {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        json!({"message": "tool message missing name"}),
                    ));
                }
            }
            if let Some(parts) = msg.get("content").and_then(Value::as_array) {
                for part in parts {
                    if part.get("type").and_then(Value::as_str) == Some("image_url") {
                        image_count += 1;
                    }
                }
            }
        }
        if image_count > 8 {
            return Err((
                StatusCode::BAD_REQUEST,
                json!({"message": format!("too many images: {image_count}")}),
            ));
        }
    }

    Ok(())
}

async fn mock_model_catalog() -> impl IntoResponse {
    Json(json!({
        "models": [
            {
                "id": "mistral-large-4-0",
                "label": "Mistral Large 4",
                "aliases": ["mistral-large-4"],
                "publisher": "mistral",
                "recommended": true,
                "max_context_length": 1048576,
                "parameters": { "temperature": 1.0, "reasoning": ["low", "medium", "high"] },
                "capabilities": { "completion_chat": true, "function_calling": true, "vision": true }
            },
            {
                "id": "mistral-medium-latest",
                "label": "Mistral Medium 3.5",
                "aliases": ["mistral-vibe-cli-latest"],
                "publisher": "mistral",
                "recommended": false,
                "max_context_length": 262144,
                "parameters": { "temperature": 1.0, "reasoning": ["none", "high"] },
                "capabilities": { "completion_chat": true, "function_calling": true, "vision": true }
            }
        ]
    }))
}

async fn mock_v1_models() -> impl IntoResponse {
    Json(json!({
        "object": "list",
        "data": [
            {
                "id": "mistral-large-4-0",
                "object": "model",
                "max_context_length": 1048576,
                "capabilities": { "completion_chat": true, "function_calling": true, "vision": true }
            },
            {
                "id": "mistral-large-2512",
                "object": "model",
                "max_context_length": 262144,
                "capabilities": { "completion_chat": true, "function_calling": true, "vision": true }
            }
        ]
    }))
}

async fn mock_chat_completions(
    State(state): State<Arc<MockUpstreamState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let should_fail_429 = {
        let mut cur = state.fail_first_n_429.load(Ordering::SeqCst);
        loop {
            if cur == 0 {
                break false;
            }
            match state.fail_first_n_429.compare_exchange(
                cur,
                cur - 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break true,
                Err(next) => cur = next,
            }
        }
    };
    if should_fail_429 {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [
                ("retry-after", "0"),
                ("mistral-correlation-id", "corr-retry-429"),
            ],
            Json(json!({"message": "rate limited", "type": "rate_limit_error"})),
        )
            .into_response();
    }

    if let Err((status, err)) = validate_strict_mistral_request(&body) {
        return (
            status,
            [("mistral-correlation-id", "corr-bad-req")],
            Json(err),
        )
            .into_response();
    }

    state
        .captured_requests
        .lock()
        .await
        .push((headers.clone(), body.clone()));

    let stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let has_tools = body
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|t| !t.is_empty());
    let has_tool_result = body
        .get("messages")
        .and_then(Value::as_array)
        .is_some_and(|msgs| {
            msgs.iter()
                .any(|m| m.get("role").and_then(Value::as_str) == Some("tool"))
        });

    if !stream {
        let mut resp = Json(json!({
            "id": "cmpl_nonstream_1",
            "object": "chat.completion",
            "created": 1795810840,
            "model": body["model"],
            "choices": [{
                "index": 0,
                "finish_reason": if has_tools && !has_tool_result { "tool_calls" } else { "stop" },
                "message": {
                    "role": "assistant",
                    "content": [
                        {"type": "thinking", "thinking": [{"type": "text", "text": "Checking carefully."}], "closed": true},
                        {"type": "text", "text": "Done."}
                    ],
                    "tool_calls": if has_tools && !has_tool_result {
                        json!([{
                            "id": "Ab12Cd34E",
                            "type": "function",
                            "function": {"name": "read", "arguments": {"path": "foo.txt"}}
                        }])
                    } else {
                        Value::Null
                    }
                }
            }],
            "usage": {
                "prompt_tokens": 20,
                "completion_tokens": 10,
                "total_tokens": 30
            }
        }))
        .into_response();
        resp.headers_mut().insert(
            "mistral-correlation-id",
            HeaderValue::from_static("corr-nonstream-1"),
        );
        return resp;
    }

    // Streaming SSE response exercising mixed thinking+text chunks, empty thinking close,
    // and tool_calls + usage on the final chunk (mirroring live Mistral API probes).
    let failure = state.fail_stream_once.swap(0, Ordering::SeqCst);
    let sse_body = if failure == 1 {
        concat!(
            "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"\"}}]}\n\n",
            "data: {\"error\":{\"message\":\"temporarily unavailable\",\"raw_status_code\":503}}\n\n",
        )
    } else if failure == 2 {
        concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"partial answer\"}}]}\n\n",
            "data: {\"error\":{\"message\":\"temporarily unavailable\",\"raw_status_code\":503}}\n\n",
        )
    } else if has_tools && !has_tool_result {
        concat!(
            "data: {\"id\":\"cmpl_s1\",\"object\":\"chat.completion.chunk\",\"created\":1795810840,\"model\":\"mistral-large-4-0\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"cmpl_s1\",\"object\":\"chat.completion.chunk\",\"created\":1795810840,\"model\":\"mistral-large-4-0\",\"choices\":[{\"index\":0,\"delta\":{\"content\":[{\"type\":\"thinking\",\"thinking\":[{\"type\":\"text\",\"text\":\"Need to read file.\"}],\"closed\":true}]},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"cmpl_s1\",\"object\":\"chat.completion.chunk\",\"created\":1795810840,\"model\":\"mistral-large-4-0\",\"choices\":[{\"index\":0,\"delta\":{\"content\":[{\"type\":\"thinking\",\"thinking\":[]}]},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"cmpl_s1\",\"object\":\"chat.completion.chunk\",\"created\":1795810840,\"model\":\"mistral-large-4-0\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"id\":\"3gOAoKAa7\",\"type\":\"function\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\\\"a.txt\\\"}\"},\"index\":0}]},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":50,\"completion_tokens\":20,\"total_tokens\":70,\"completion_tokens_details\":{\"reasoning_tokens\":8}}}\n\n",
            "data: [DONE]\n\n"
        )
    } else {
        concat!(
            "data: {\"id\":\"cmpl_s2\",\"object\":\"chat.completion.chunk\",\"created\":1795810840,\"model\":\"mistral-large-4-0\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"cmpl_s2\",\"object\":\"chat.completion.chunk\",\"created\":1795810840,\"model\":\"mistral-large-4-0\",\"choices\":[{\"index\":0,\"delta\":{\"content\":[{\"type\":\"thinking\",\"thinking\":[{\"type\":\"text\",\"text\":\"Thinking step \"}],\"closed\":true}]},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"cmpl_s2\",\"object\":\"chat.completion.chunk\",\"created\":1795810840,\"model\":\"mistral-large-4-0\",\"choices\":[{\"index\":0,\"delta\":{\"content\":[{\"type\":\"thinking\",\"thinking\":[{\"type\":\"text\",\"text\":\"done.\"}],\"closed\":true},{\"type\":\"text\",\"text\":\"Answer: 42\"}]},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"cmpl_s2\",\"object\":\"chat.completion.chunk\",\"created\":1795810840,\"model\":\"mistral-large-4-0\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":25,\"completion_tokens\":15,\"total_tokens\":40,\"prompt_tokens_details\":{\"cached_tokens\":10},\"completion_tokens_details\":{\"reasoning_tokens\":7}}}\n\n",
            "data: [DONE]\n\n"
        )
    };

    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream; charset=utf-8")
        .header("mistral-correlation-id", "corr-stream-1")
        .body(Body::from(sse_body))
        .unwrap()
}

async fn start_mock_upstream() -> (String, Arc<MockUpstreamState>) {
    let state = Arc::new(MockUpstreamState::default());
    let app = Router::new()
        .route("/v1/model-catalog", get(mock_model_catalog))
        .route("/v1/models", get(mock_v1_models))
        .route("/v1/chat/completions", post(mock_chat_completions))
        .with_state(Arc::clone(&state));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}/v1"), state)
}

async fn build_test_proxy(upstream_base: String, proxy_api_key: Option<String>) -> Router {
    let mut cfg = ProxyConfig::load_default();
    cfg.api_base = upstream_base;
    cfg.explicit_api_key = Some("test-mistral-key".to_owned());
    cfg.proxy_api_key = proxy_api_key;
    cfg.retry_max_elapsed = Duration::from_secs(5);
    cfg.stream_idle_timeout = Some(Duration::from_secs(10));

    let auth = Arc::new(AuthManager::new(cfg.clone()).unwrap());
    let http = reqwest::Client::new();
    let catalog = Arc::new(ModelCatalog::new(cfg.clone(), http).unwrap());
    let creds: Arc<dyn CredentialProvider> = Arc::new(StaticCreds("test-mistral-key".to_owned()));
    let upstream = Arc::new(MistralUpstreamClient::new(cfg.clone(), creds).unwrap());
    let accounts = Arc::new(AccountPool::empty(cfg.clone(), Arc::clone(&auth)));

    let state = Arc::new(AppState::new(
        cfg,
        auth,
        catalog,
        upstream,
        accounts,
        "http://127.0.0.1:8787",
    ));
    build_router(state)
}

#[tokio::test]
async fn health_and_models_and_bearer_auth_work() {
    let (upstream_url, _) = start_mock_upstream().await;
    let app = build_test_proxy(upstream_url, Some("secret-proxy-token".to_owned())).await;

    // /health does not require auth, but this test pool has no usable accounts.
    let res = app
        .clone()
        .oneshot(Request::get("/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);

    // /v1/models without auth fails with 401
    let res = app
        .clone()
        .oneshot(Request::get("/v1/models").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

    // /v1/models with valid bearer token returns catalog + /v1/models merged
    let res = app
        .clone()
        .oneshot(
            Request::get("/v1/models")
                .header("authorization", "Bearer secret-proxy-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["object"], "list");
    let ids: Vec<&str> = json["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert!(ids.contains(&"mistral-large-4-0"));
    assert!(ids.contains(&"mistral-medium-latest"));
}

#[tokio::test]
async fn retries_transient_mistral_stream_error_only_before_client_output() {
    for (failure, attempts) in [(1, 2), (2, 1)] {
        let (upstream_url, mock) = start_mock_upstream().await;
        mock.fail_stream_once.store(failure, Ordering::SeqCst);
        let app = build_test_proxy(upstream_url, None).await;
        let request = Request::post("/v1/chat/completions")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"model":"mistral-large-4-0","stream":true,"messages":[{"role":"user","content":"Hi"}]}"#))
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = std::str::from_utf8(&body).unwrap();
        assert_eq!(
            mock.captured_requests.lock().await.len(),
            attempts,
            "{text}"
        );
        assert!(text.contains("[DONE]"));
        if failure == 1 {
            assert!(text.contains("Answer: 42"));
            assert!(!text.contains("temporarily unavailable"));
        } else {
            assert!(text.contains("partial answer"));
            assert!(text.contains("temporarily unavailable"));
            assert!(!text.contains("Answer: 42"));
        }
    }
}

#[tokio::test]
async fn streaming_mixed_thinking_and_text_and_strict_sanitization_work() {
    let (upstream_url, mock_state) = start_mock_upstream().await;
    mock_state.fail_first_n_429.store(1, Ordering::SeqCst);
    let app = build_test_proxy(upstream_url, None).await;

    // Send a Pi-like OpenAI request containing every Mistral-forbidden field!
    let req_body = json!({
        "model": "mistral-large-4",
        "stream": true,
        "store": false,
        "stream_options": {"include_usage": true},
        "max_completion_tokens": 256,
        "reasoning_effort": "none",
        "prompt_cache_key": "pi-session-abc",
        "seed": 42,
        "messages": [
            {"role": "developer", "content": "You are a coding assistant."},
            {"role": "user", "content": "What is the answer?"}
        ]
    });

    let res = app
        .oneshot(
            Request::post("/v1/chat/completions")
                .header("content-type", "application/json")
                .body(Body::from(req_body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers()
            .get("mistral-correlation-id")
            .and_then(|v| v.to_str().ok()),
        Some("corr-stream-1")
    );

    let raw_sse = String::from_utf8(
        axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();

    assert!(raw_sse.contains("data: [DONE]"));

    let mut reasoning_acc = String::new();
    let mut content_acc = String::new();
    let mut saw_stop = false;
    let mut saw_usage = false;

    for line in raw_sse.lines() {
        let Some(data) = line.strip_prefix("data: ") else {
            continue;
        };
        if data == "[DONE]" {
            continue;
        }
        let chunk: Value = serde_json::from_str(data).unwrap();
        if chunk.get("usage").is_some_and(|u| !u.is_null()) {
            saw_usage = true;
            assert_eq!(chunk["usage"]["prompt_tokens"], 25);
            assert_eq!(chunk["usage"]["completion_tokens"], 15);
        }
        if let Some(choice) = chunk["choices"].as_array().and_then(|c| c.first()) {
            if let Some(r) = choice["delta"]["reasoning_content"].as_str() {
                reasoning_acc.push_str(r);
            }
            if let Some(c) = choice["delta"]["content"].as_str() {
                content_acc.push_str(c);
            }
            if choice["finish_reason"].as_str() == Some("stop") {
                saw_stop = true;
            }
        }
    }

    assert_eq!(reasoning_acc, "Thinking step done.");
    assert_eq!(content_acc, "Answer: 42");
    assert!(saw_stop);
    assert!(saw_usage);

    // Inspect captured upstream request to verify Vibe headers & translation
    let captured = mock_state.captured_requests.lock().await;
    assert_eq!(captured.len(), 1);
    let (hdrs, payload) = &captured[0];
    assert_eq!(
        hdrs.get("user-agent").and_then(|v| v.to_str().ok()),
        Some("mistral-client-python/Mistral-Vibe/3.2.3")
    );
    assert_eq!(
        hdrs.get("x-affinity").and_then(|v| v.to_str().ok()),
        Some("pi-session-abc")
    );
    assert_eq!(payload["model"], "mistral-large-4-0");
    assert_eq!(payload["reasoning_effort"], "low");
    assert_eq!(payload["metadata"]["version"], "3.2.3");
    assert_eq!(payload["metadata"]["client_version"], "3.2.3");
    // Reasoning requests raise a small client budget to the model's max output tokens.
    assert_eq!(payload["max_tokens"], 65536);
    assert_eq!(payload["random_seed"], 42);
    assert_eq!(payload["messages"][0]["role"], "system");
}

#[tokio::test]
async fn streaming_tool_calls_and_multiturn_replay_work() {
    let (upstream_url, mock_state) = start_mock_upstream().await;
    let app = build_test_proxy(upstream_url, None).await;

    // Turn 1: trigger tool call
    let turn1 = json!({
        "model": "mistral-large-4-0",
        "stream": true,
        "tools": [{
            "type": "function",
            "function": {
                "name": "read",
                "description": "Read a file",
                "strict": true,
                "parameters": {"type": "object", "properties": {"path": {"type": "string"}}}
            }
        }],
        "messages": [{"role": "user", "content": "Read a.txt"}]
    });

    let res = app
        .clone()
        .oneshot(
            Request::post("/v1/chat/completions")
                .header("content-type", "application/json")
                .body(Body::from(turn1.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let sse = String::from_utf8(
        axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(sse.contains("\"finish_reason\":\"tool_calls\""));
    assert!(sse.contains("\"name\":\"read\""));
    assert!(sse.contains("\"id\":\"3gOAoKAa7\""));

    // Turn 2: cross-provider long tool_call_id + missing tool.name + reasoning replay
    let turn2 = json!({
        "model": "mistral-large-4-0",
        "stream": false,
        "reasoning_effort": "xhigh",
        "tools": [{
            "type": "function",
            "function": {
                "name": "read",
                "description": "Read a file",
                "parameters": {"type": "object", "properties": {"path": {"type": "string"}}}
            }
        }],
        "messages": [
            {"role": "user", "content": "Read a.txt"},
            {
                "role": "assistant",
                "content": null,
                "reasoning_content": "Need to read file.",
                "tool_calls": [{
                    "id": "call_openai_long_id_9999999",
                    "type": "function",
                    "function": {"name": "read", "arguments": "{\"path\":\"a.txt\"}"}
                }]
            },
            {
                "role": "tool",
                "tool_call_id": "call_openai_long_id_9999999",
                "content": "hello world"
            }
        ]
    });

    let res2 = app
        .oneshot(
            Request::post("/v1/chat/completions")
                .header("content-type", "application/json")
                .body(Body::from(turn2.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res2.status(), StatusCode::OK);
    let body2: Value = serde_json::from_slice(
        &axum::body::to_bytes(res2.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body2["choices"][0]["message"]["content"], "Answer: 42");
    assert_eq!(
        body2["choices"][0]["message"]["reasoning_content"],
        "Thinking step done."
    );

    // Verify Turn 2 replayed thinking block, normalized tool_call_id to 9 chars, backfilled tool.name, and fitted xhigh -> high!
    let captured = mock_state.captured_requests.lock().await;
    let (_, payload2) = &captured[1];
    assert_eq!(payload2["reasoning_effort"], "high");
    assert_eq!(payload2["messages"][1]["content"][0]["type"], "thinking");
    assert_eq!(payload2["messages"][2]["name"], "read");
    let norm_id = payload2["messages"][2]["tool_call_id"].as_str().unwrap();
    assert_eq!(norm_id.len(), 9);
    assert_eq!(
        payload2["messages"][1]["tool_calls"][0]["id"].as_str(),
        Some(norm_id)
    );
}

#[tokio::test]
async fn non_reasoning_model_strips_effort_and_thinking_and_caps_images_to_eight() {
    let (upstream_url, mock_state) = start_mock_upstream().await;
    let app = build_test_proxy(upstream_url, None).await;

    // 10 images across user messages -> proxy must keep only 8 most recent!
    let mut parts = Vec::new();
    for i in 0..10 {
        parts.push(json!({
            "type": "image_url",
            "image_url": {"url": format!("data:image/png;base64,img{i}")}
        }));
    }

    let req_body = json!({
        "model": "mistral-large-2512",
        "stream": false,
        "reasoning_effort": "high",
        "messages": [
            {"role": "user", "content": "First question"},
            {
                "role": "assistant",
                "content": "First answer",
                "reasoning_content": "Previous reasoning from another model"
            },
            {"role": "user", "content": parts}
        ]
    });

    let res = app
        .clone()
        .oneshot(
            Request::post("/v1/chat/completions")
                .header("content-type", "application/json")
                .body(Body::from(req_body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let captured = mock_state.captured_requests.lock().await;
    let (_, payload) = &captured[0];
    assert!(payload.get("reasoning_effort").is_none());
    // Assistant reasoning must be stripped when routing to mistral-large-2512
    assert_eq!(payload["messages"][1]["content"], "First answer");
    // Only 8 images retained, first 2 replaced by placeholder text
    let user_parts = payload["messages"][2]["content"].as_array().unwrap();
    assert_eq!(user_parts[0]["type"], "text");
    assert_eq!(user_parts[1]["type"], "text");
    assert_eq!(user_parts[2]["type"], "image_url");
    assert_eq!(user_parts[9]["type"], "image_url");

    // Also verify GET /v1/models/{id}, 404 unknown model, and malformed JSON -> OpenAI error JSON
    let ok_model = app
        .clone()
        .oneshot(
            Request::get("/v1/models/mistral-large-4-0")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_model.status(), StatusCode::OK);

    let missing_model = app
        .clone()
        .oneshot(
            Request::get("/v1/models/does-not-exist-xyz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing_model.status(), StatusCode::NOT_FOUND);

    let bad_json = app
        .oneshot(
            Request::post("/v1/chat/completions")
                .header("content-type", "application/json")
                .body(Body::from("{not valid json"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_json.status(), StatusCode::BAD_REQUEST);
    let err_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(bad_json.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(err_body["error"]["type"], "invalid_request_error");
}
