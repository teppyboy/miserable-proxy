//! Comprehensive integration tests for multi-account pool management, routing strategies,
//! automatic 429/401 failover, real per-account HTTP forward proxies, Admin REST API,
//! browser PKCE login endpoints, and static Rune Web UI serving.

use std::collections::HashMap;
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
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::Mutex,
};
use tower::ServiceExt;

use miserable_proxy::{
    accounts::{
        mask_api_key, redact_proxy_url, validate_proxy_url, AccountPool, NewAccountInput,
        RoutingStrategy,
    },
    auth::AuthManager,
    catalog::ModelCatalog,
    config::ProxyConfig,
    server::{build_router, routes::AppState},
    upstream::MistralUpstreamClient,
};

#[derive(Default)]
struct MultiAccountUpstreamState {
    /// Behavior keyed by exact bearer token: `"ok"`, `"429"`, `"401"`, `"400"`.
    behaviors: Mutex<HashMap<String, String>>,
    /// Captured `(bearer_token, model, stream)` calls.
    calls: Mutex<Vec<(String, String, bool)>>,
}

async fn mock_chat(
    State(state): State<Arc<MultiAccountUpstreamState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let token = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .unwrap_or("")
        .to_owned();
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);

    state.calls.lock().await.push((token.clone(), model.clone(), stream));

    let behavior = state
        .behaviors
        .lock()
        .await
        .get(&token)
        .cloned()
        .unwrap_or_else(|| "ok".to_owned());

    match behavior.as_str() {
        "429" => (
            StatusCode::TOO_MANY_REQUESTS,
            [("retry-after", "60")],
            Json(json!({"message": "rate limit exceeded", "type": "rate_limit_error"})),
        )
            .into_response(),
        "401" => (
            StatusCode::UNAUTHORIZED,
            Json(json!({"message": "invalid api key", "type": "authentication_error"})),
        )
            .into_response(),
        "400" => (
            StatusCode::BAD_REQUEST,
            Json(json!({"message": "invalid parameter", "type": "invalid_request_error"})),
        )
            .into_response(),
        "403" => (
            StatusCode::FORBIDDEN,
            Json(json!({"message": "model not available for workspace", "type": "permission_error"})),
        )
            .into_response(),
        "404" => (
            StatusCode::NOT_FOUND,
            Json(json!({"message": "resource not found", "type": "not_found_error"})),
        )
            .into_response(),
        _ if stream => {
            let sse = concat!(
                "data: {\"id\":\"cmpl_s\",\"object\":\"chat.completion.chunk\",\"created\":1795810840,\"model\":\"mistral-large-4-0\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"streamed ok\"},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"cmpl_s\",\"object\":\"chat.completion.chunk\",\"created\":1795810840,\"model\":\"mistral-large-4-0\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":7,\"total_tokens\":18}}\n\n",
                "data: [DONE]\n\n"
            );
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream; charset=utf-8")
                .header("mistral-correlation-id", "corr-pool-stream")
                .body(Body::from(sse))
                .unwrap()
        }
        _ => {
            let mut resp = Json(json!({
                "id": "cmpl_pool_1",
                "object": "chat.completion",
                "created": 1795810840,
                "model": model,
                "choices": [{
                    "index": 0,
                    "finish_reason": "stop",
                    "message": {
                        "role": "assistant",
                        "content": format!("served-by:{token}")
                    }
                }],
                "usage": {
                    "prompt_tokens": 12,
                    "completion_tokens": 8,
                    "total_tokens": 20
                }
            }))
            .into_response();
            resp.headers_mut().insert(
                "mistral-correlation-id",
                HeaderValue::from_static("corr-pool-json"),
            );
            resp
        }
    }
}

async fn mock_whoami(headers: HeaderMap) -> Response {
    let token = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .unwrap_or("");

    if token.contains("bad") {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"message": "unauthorized key"})),
        )
            .into_response();
    }

    Json(json!({
        "plan_type": "chat",
        "plan_name": "INDIVIDUAL",
        "workspace_name": "Test Workspace",
        "email": "tester@example.com",
        "api_base_url": "https://api.mistral.ai"
    }))
    .into_response()
}

async fn mock_models() -> impl IntoResponse {
    Json(json!({
        "object": "list",
        "data": [{
            "id": "mistral-large-4-0",
            "object": "model",
            "max_context_length": 1048576,
            "capabilities": { "completion_chat": true, "function_calling": true, "vision": true }
        }]
    }))
}

async fn mock_catalog() -> impl IntoResponse {
    Json(json!({
        "models": [{
            "id": "mistral-large-4-0",
            "label": "Mistral Large 4",
            "aliases": ["mistral-large-4"],
            "publisher": "mistral",
            "recommended": true,
            "max_context_length": 1048576,
            "parameters": { "temperature": 1.0, "reasoning": ["low", "medium", "high"] },
            "capabilities": { "completion_chat": true, "function_calling": true, "vision": true }
        }]
    }))
}

async fn spawn_mock_mistral() -> (String, String, Arc<MultiAccountUpstreamState>) {
    let state = Arc::new(MultiAccountUpstreamState::default());
    let poll_count = Arc::new(AtomicUsize::new(0));
    let poll_count_clone = Arc::clone(&poll_count);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let console_base = format!("http://{addr}");
    let console_for_signin = console_base.clone();

    let app = Router::new()
        .route("/v1/chat/completions", post(mock_chat))
        .route("/v1/models", get(mock_models))
        .route("/v1/model-catalog", get(mock_catalog))
        .route("/api/vibe/whoami", get(mock_whoami))
        .route(
            "/api/vibe/sign-in",
            post(move || {
                let base = console_for_signin.clone();
                async move {
                    Json(json!({
                        "process_id": "proc-test-1",
                        "sign_in_url": format!("{base}/sign-in/proc-test-1"),
                        "poll_url": format!("{base}/api/vibe/sign-in/proc-test-1/poll"),
                        "expires_at": (chrono::Utc::now() + chrono::Duration::seconds(60)).to_rfc3339()
                    }))
                }
            }),
        )
        .route(
            "/api/vibe/sign-in/proc-test-1/poll",
            get(move || {
                let counter = Arc::clone(&poll_count_clone);
                async move {
                    let _ = counter.fetch_add(1, Ordering::SeqCst);
                    Json(json!({
                        "status": "completed",
                        "exchange_token": "exch-tok-999"
                    }))
                }
            }),
        )
        .route(
            "/api/vibe/sign-in/proc-test-1/exchange",
            post(|| async {
                Json(json!({
                    "api_key": "sk-browser-provisioned-key-9999"
                }))
            }),
        )
        .with_state(Arc::clone(&state));

    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    (format!("http://{addr}/v1"), console_base, state)
}

/// Lightweight local HTTP/1.1 forward proxy recording every forwarded request line + auth header.
async fn spawn_recording_http_proxy() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let hits_bg = Arc::clone(&hits);

    tokio::spawn(async move {
        loop {
            let Ok((mut client, _)) = listener.accept().await else {
                break;
            };
            let hits_conn = Arc::clone(&hits_bg);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let header_end = loop {
                    let Ok(n) = client.read(&mut chunk).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };

                let header_text = String::from_utf8_lossy(&buf[..header_end]).into_owned();
                let mut lines = header_text.lines();
                let Some(request_line) = lines.next() else {
                    return;
                };
                let parts: Vec<&str> = request_line.split_whitespace().collect();
                if parts.len() < 3 {
                    return;
                }
                let method = parts[0];
                let target = parts[1];
                let version = parts[2];

                let mut content_length = 0usize;
                let mut auth_header = String::new();
                let mut forwarded_headers = Vec::new();
                for line in lines {
                    if line.is_empty() {
                        continue;
                    }
                    if let Some((name, val)) = line.split_once(':') {
                        let lower = name.trim().to_ascii_lowercase();
                        if lower == "content-length" {
                            content_length = val.trim().parse().unwrap_or(0);
                        }
                        if lower == "authorization" {
                            auth_header = val.trim().to_owned();
                        }
                        if lower == "proxy-connection" || lower == "connection" {
                            continue;
                        }
                        forwarded_headers.push(format!("{}: {}", name.trim(), val.trim()));
                    }
                }

                while buf.len() < header_end + content_length {
                    let Ok(n) = client.read(&mut chunk).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }

                hits_conn
                    .lock()
                    .await
                    .push(format!("{method} {target} [{auth_header}]"));

                let Ok(parsed_url) = url::Url::parse(target) else {
                    return;
                };
                let Some(host) = parsed_url.host_str() else {
                    return;
                };
                let port = parsed_url.port_or_known_default().unwrap_or(80);
                let mut path_and_query = parsed_url.path().to_owned();
                if let Some(q) = parsed_url.query() {
                    path_and_query.push('?');
                    path_and_query.push_str(q);
                }

                let Ok(mut upstream) = tokio::net::TcpStream::connect((host, port)).await else {
                    return;
                };

                let mut out_req = format!("{method} {path_and_query} {version}\r\n");
                for h in forwarded_headers {
                    out_req.push_str(&h);
                    out_req.push_str("\r\n");
                }
                out_req.push_str("Connection: close\r\n\r\n");

                if upstream.write_all(out_req.as_bytes()).await.is_err() {
                    return;
                }
                if upstream
                    .write_all(&buf[header_end..header_end + content_length])
                    .await
                    .is_err()
                {
                    return;
                }
                let _ = upstream.flush().await;

                let mut resp_bytes = Vec::new();
                let _ = upstream.read_to_end(&mut resp_bytes).await;
                let _ = client.write_all(&resp_bytes).await;
                let _ = client.shutdown().await;
            });
        }
    });

    (format!("http://{addr}"), hits)
}

async fn build_pool_proxy_app(
    api_base: String,
    console_base: String,
    accounts_file: std::path::PathBuf,
    proxy_api_key: Option<String>,
    ui_dir: Option<std::path::PathBuf>,
) -> (Router, Arc<AccountPool>) {
    build_pool_proxy_app_with_pi_path(
        api_base,
        console_base,
        accounts_file,
        proxy_api_key,
        ui_dir,
        None,
    )
    .await
}

async fn build_pool_proxy_app_with_pi_path(
    api_base: String,
    console_base: String,
    accounts_file: std::path::PathBuf,
    proxy_api_key: Option<String>,
    ui_dir: Option<std::path::PathBuf>,
    pi_models_path: Option<std::path::PathBuf>,
) -> (Router, Arc<AccountPool>) {
    build_pool_proxy_app_with_options(
        api_base,
        console_base,
        accounts_file,
        proxy_api_key,
        ui_dir,
        pi_models_path,
        "http://127.0.0.1:8787",
    )
    .await
}

async fn build_pool_proxy_app_with_options(
    api_base: String,
    console_base: String,
    accounts_file: std::path::PathBuf,
    proxy_api_key: Option<String>,
    ui_dir: Option<std::path::PathBuf>,
    pi_models_path: Option<std::path::PathBuf>,
    listen_url: &str,
) -> (Router, Arc<AccountPool>) {
    let mut cfg = ProxyConfig::load_default();
    cfg.api_base = api_base;
    cfg.console_base_url = console_base;
    cfg.accounts_file = accounts_file;
    cfg.proxy_api_key = proxy_api_key;
    cfg.ui_dir = ui_dir;
    cfg.pi_models_path = pi_models_path;
    cfg.explicit_api_key = None;
    cfg.env_file = None;
    cfg.oidc_enabled = false;
    cfg.timeout = Duration::from_secs(10);
    cfg.retry_max_elapsed = Duration::from_secs(2);

    let auth = Arc::new(AuthManager::new(cfg.clone()).unwrap());
    let accounts = Arc::new(AccountPool::from_store_only(cfg.clone(), Arc::clone(&auth)).unwrap());
    let http = reqwest::Client::new();
    let catalog = Arc::new(ModelCatalog::new(cfg.clone(), http).unwrap());
    let upstream =
        Arc::new(MistralUpstreamClient::with_account_pool(cfg.clone(), Arc::clone(&accounts)).unwrap());

    let state = Arc::new(AppState::new(
        cfg,
        auth,
        catalog,
        upstream,
        Arc::clone(&accounts),
        listen_url,
    ));
    (build_router(state), accounts)
}

#[test]
fn proxy_validation_redaction_and_key_masking_never_leak() {
    assert!(validate_proxy_url("socks5h://user:secretpass@127.0.0.1:1080").is_ok());
    assert!(validate_proxy_url("http://127.0.0.1:8080").is_ok());
    assert!(validate_proxy_url("https://proxy.example:8443").is_ok());
    assert!(validate_proxy_url("socks5://127.0.0.1:1080").is_ok());
    assert!(validate_proxy_url("ftp://127.0.0.1:21").is_err());
    assert!(validate_proxy_url("http://127.0.0.1:8080\r\n").is_err());

    let redacted = redact_proxy_url("socks5h://bob:TopSecret99@proxy.local:1080");
    assert_eq!(redacted, "socks5h://bob:***@proxy.local:1080");
    assert!(!redacted.contains("TopSecret99"));

    assert_eq!(mask_api_key("sk-1234567890abcd"), "sk-1…abcd");
    assert_eq!(mask_api_key("short"), "***");
}

#[tokio::test]
async fn automatic_failover_on_429_and_401_and_routing_strategies() {
    let (api_base, console_base, upstream_state) = spawn_mock_mistral().await;
    let dir = tempfile::tempdir().unwrap();
    let accounts_file = dir.path().join("accounts.json");

    let (app, pool) = build_pool_proxy_app(api_base, console_base, accounts_file, None, None).await;

    let acc_a = pool
        .add_account(NewAccountInput {
            label: "Account A".to_owned(),
            api_key: "sk-account-a-111111".to_owned(),
            proxy_url: None,
            api_base: None,
            console_base_url: None,
            priority: Some(10),
            weight: Some(1),
            enabled: Some(true),
            plan: None,
            workspace_name: None,
            email: None,
        })
        .unwrap();
    let acc_b = pool
        .add_account(NewAccountInput {
            label: "Account B".to_owned(),
            api_key: "sk-account-b-222222".to_owned(),
            proxy_url: None,
            api_base: None,
            console_base_url: None,
            priority: Some(20),
            weight: Some(1),
            enabled: Some(true),
            plan: None,
            workspace_name: None,
            email: None,
        })
        .unwrap();

    pool.set_routing_strategy(RoutingStrategy::PriorityFailover)
        .unwrap();

    // 1. Account A returns 429 -> must immediately fail over to Account B and put A into cooldown!
    upstream_state
        .behaviors
        .lock()
        .await
        .insert("sk-account-a-111111".to_owned(), "429".to_owned());

    let req_body = json!({
        "model": "mistral-large-4-0",
        "stream": false,
        "messages": [{"role": "user", "content": "hi"}]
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
    assert_eq!(
        res.headers()
            .get("x-miserable-account-id")
            .and_then(|v| v.to_str().ok()),
        Some(acc_b.id.as_str())
    );
    let body: Value =
        serde_json::from_slice(&axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap())
            .unwrap();
    assert_eq!(
        body["choices"][0]["message"]["content"],
        "served-by:sk-account-b-222222"
    );

    let sum_a = pool.get_summary(&acc_a.id).unwrap();
    assert_eq!(sum_a.health, "cooldown");
    assert!(sum_a.cooldown_remaining_secs > 0);
    let sum_b = pool.get_summary(&acc_b.id).unwrap();
    assert_eq!(sum_b.health, "healthy");
    assert_eq!(sum_b.requests_ok, 1);
    assert_eq!(sum_b.prompt_tokens, 12);
    assert_eq!(sum_b.completion_tokens, 8);

    // 2. Clear cooldown, make Account A return 401 -> must fail over to Account B and mark A auth_error!
    pool.clear_cooldown(&acc_a.id).unwrap();
    upstream_state
        .behaviors
        .lock()
        .await
        .insert("sk-account-a-111111".to_owned(), "401".to_owned());

    let res2 = app
        .clone()
        .oneshot(
            Request::post("/v1/chat/completions")
                .header("content-type", "application/json")
                .body(Body::from(req_body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res2.status(), StatusCode::OK);
    assert_eq!(pool.get_summary(&acc_a.id).unwrap().health, "auth_error");
    assert_eq!(pool.get_summary(&acc_b.id).unwrap().requests_ok, 2);

    // 3. Explicit x-miserable-account header pins Account A; 400 validation error must NOT penalize it.
    pool.clear_cooldown(&acc_a.id).unwrap();
    upstream_state
        .behaviors
        .lock()
        .await
        .insert("sk-account-a-111111".to_owned(), "400".to_owned());

    let res400 = app
        .clone()
        .oneshot(
            Request::post("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("x-miserable-account", "Account A")
                .body(Body::from(req_body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res400.status(), StatusCode::BAD_REQUEST);
    assert_ne!(pool.get_summary(&acc_a.id).unwrap().health, "cooldown");
    assert_ne!(pool.get_summary(&acc_a.id).unwrap().health, "auth_error");

    // 4. Streaming token usage recorded on winning account!
    upstream_state
        .behaviors
        .lock()
        .await
        .insert("sk-account-a-111111".to_owned(), "ok".to_owned());
    let stream_body = json!({
        "model": "mistral-large-4-0",
        "stream": true,
        "messages": [{"role": "user", "content": "stream"}]
    });
    let res_stream = app
        .oneshot(
            Request::post("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("x-miserable-account", &acc_a.id)
                .body(Body::from(stream_body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_stream.status(), StatusCode::OK);
    assert_eq!(
        res_stream
            .headers()
            .get("x-miserable-account-id")
            .and_then(|v| v.to_str().ok()),
        Some(acc_a.id.as_str())
    );
    let sse_text = String::from_utf8(
        axum::body::to_bytes(res_stream.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(sse_text.contains("streamed ok"));
    let sum_a_after = pool.get_summary(&acc_a.id).unwrap();
    assert_eq!(sum_a_after.prompt_tokens, 11);
    assert_eq!(sum_a_after.completion_tokens, 7);
}

#[tokio::test]
async fn real_per_account_http_forward_proxies_route_traffic_independently() {
    let (api_base, console_base, _upstream_state) = spawn_mock_mistral().await;
    let (proxy1_url, proxy1_hits) = spawn_recording_http_proxy().await;
    let (proxy2_url, proxy2_hits) = spawn_recording_http_proxy().await;

    let dir = tempfile::tempdir().unwrap();
    let accounts_file = dir.path().join("accounts.json");
    let (app, pool) = build_pool_proxy_app(api_base, console_base, accounts_file, None, None).await;

    let acc1 = pool
        .add_account(NewAccountInput {
            label: "Proxy One Account".to_owned(),
            api_key: "sk-proxy1-key-111111".to_owned(),
            proxy_url: Some(proxy1_url.clone()),
            api_base: None,
            console_base_url: None,
            priority: Some(10),
            weight: Some(1),
            enabled: Some(true),
            plan: None,
            workspace_name: None,
            email: None,
        })
        .unwrap();
    let acc2 = pool
        .add_account(NewAccountInput {
            label: "Proxy Two Account".to_owned(),
            api_key: "sk-proxy2-key-222222".to_owned(),
            proxy_url: Some(proxy2_url.clone()),
            api_base: None,
            console_base_url: None,
            priority: Some(20),
            weight: Some(1),
            enabled: Some(true),
            plan: None,
            workspace_name: None,
            email: None,
        })
        .unwrap();

    pool.set_routing_strategy(RoutingStrategy::RoundRobin)
        .unwrap();

    let req_body = json!({
        "model": "mistral-large-4-0",
        "stream": false,
        "messages": [{"role": "user", "content": "route through proxy"}]
    });

    // Request 1 -> RoundRobin picks Account 1 -> MUST traverse Proxy 1!
    let r1 = app
        .clone()
        .oneshot(
            Request::post("/v1/chat/completions")
                .header("content-type", "application/json")
                .body(Body::from(req_body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    assert_eq!(
        r1.headers()
            .get("x-miserable-account-id")
            .and_then(|v| v.to_str().ok()),
        Some(acc1.id.as_str())
    );

    // Request 2 -> RoundRobin picks Account 2 -> MUST traverse Proxy 2!
    let r2 = app
        .clone()
        .oneshot(
            Request::post("/v1/chat/completions")
                .header("content-type", "application/json")
                .body(Body::from(req_body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    assert_eq!(
        r2.headers()
            .get("x-miserable-account-id")
            .and_then(|v| v.to_str().ok()),
        Some(acc2.id.as_str())
    );

    let p1 = proxy1_hits.lock().await.clone();
    let p2 = proxy2_hits.lock().await.clone();
    let p1_chats: Vec<&String> = p1
        .iter()
        .filter(|h| h.contains("/chat/completions"))
        .collect();
    let p2_chats: Vec<&String> = p2
        .iter()
        .filter(|h| h.contains("/chat/completions"))
        .collect();
    assert_eq!(
        p1_chats.len(),
        1,
        "Proxy 1 should handle exactly Account 1's chat completion: {p1:?}"
    );
    assert_eq!(
        p2_chats.len(),
        1,
        "Proxy 2 should handle exactly Account 2's chat completion: {p2:?}"
    );
    assert!(p1_chats[0].contains("Bearer sk-proxy1-key-111111"));
    assert!(p2_chats[0].contains("Bearer sk-proxy2-key-222222"));
    assert!(
        p1.iter().all(|h| h.contains("Bearer sk-proxy1-key-111111")),
        "Proxy 1 must only see Account 1's traffic: {p1:?}"
    );
    assert!(
        p2.iter().all(|h| h.contains("Bearer sk-proxy2-key-222222")),
        "Proxy 2 must only see Account 2's traffic: {p2:?}"
    );
}

#[tokio::test]
async fn admin_rest_api_auth_crud_test_settings_pi_config_and_ui_serving() {
    let (api_base, console_base, _upstream_state) = spawn_mock_mistral().await;
    let dir = tempfile::tempdir().unwrap();
    let accounts_file = dir.path().join("accounts.json");
    let ui_dir = dir.path().join("web-dist");
    std::fs::create_dir_all(ui_dir.join("assets")).unwrap();
    std::fs::write(ui_dir.join("index.html"), "<html><body>Rune UI</body></html>").unwrap();
    std::fs::write(ui_dir.join("assets").join("app.wasm"), b"\0asm\x01\0\0\0").unwrap();
    std::fs::write(dir.path().join("secret.txt"), "top-secret-outside-ui").unwrap();

    let pi_target = dir.path().join("pi-models.json");
    let (app, _pool) = build_pool_proxy_app_with_pi_path(
        api_base,
        console_base,
        accounts_file.clone(),
        Some("admin-bearer-token".to_owned()),
        Some(ui_dir),
        Some(pi_target.clone()),
    )
    .await;

    // 1. /health and /api/admin/auth-status are unprotected and report auth_required: true
    let health_res = app
        .clone()
        .oneshot(Request::get("/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(health_res.status(), StatusCode::SERVICE_UNAVAILABLE);
    let health_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(health_res.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(health_json["auth_required"], true);
    assert_eq!(health_json["accounts_enabled"], 0);
    assert_eq!(health_json["accounts_usable"], 0);

    let auth_status_res = app
        .clone()
        .oneshot(
            Request::get("/api/admin/auth-status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(auth_status_res.status(), StatusCode::OK);

    // 2. /api/admin/overview without Bearer token fails with 401
    let unauth = app
        .clone()
        .oneshot(
            Request::get("/api/admin/overview")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // 3. POST /api/admin/accounts creates account and redacts key & proxy password in response!
    let create_res = app
        .clone()
        .oneshot(
            Request::post("/api/admin/accounts")
                .header("authorization", "Bearer admin-bearer-token")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "label": "Work Account",
                        "api_key": "sk-very-secret-raw-key-9876",
                        "proxy_url": "socks5h://alice:mySecretProxyPass@127.0.0.1:1080",
                        "priority": 5,
                        "weight": 2
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create_res.status(), StatusCode::CREATED);
    let created_raw = String::from_utf8(
        axum::body::to_bytes(create_res.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(!created_raw.contains("sk-very-secret-raw-key-9876"));
    assert!(!created_raw.contains("mySecretProxyPass"));
    let created: Value = serde_json::from_str(&created_raw).unwrap();
    let acc_id = created["id"].as_str().unwrap().to_owned();
    assert_eq!(created["key_preview"], "sk-v…9876");
    assert_eq!(
        created["proxy_url_display"],
        "socks5h://alice:***@127.0.0.1:1080"
    );
    assert_eq!(created["has_proxy"], true);

    // 4. PATCH /api/admin/accounts/{id} clears proxy when empty string is passed
    let patch_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri(format!("/api/admin/accounts/{acc_id}"))
                .header("authorization", "Bearer admin-bearer-token")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "label": "Work Account Updated",
                        "proxy_url": ""
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(patch_res.status(), StatusCode::OK);
    let patched: Value = serde_json::from_slice(
        &axum::body::to_bytes(patch_res.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(patched["label"], "Work Account Updated");
    assert_eq!(patched["has_proxy"], false);
    assert!(patched["proxy_url_display"].is_null());

    // 5. POST /api/admin/accounts/{id}/test verifies live whoami and updates plan/health
    let test_res = app
        .clone()
        .oneshot(
            Request::post(format!("/api/admin/accounts/{acc_id}/test"))
                .header("authorization", "Bearer admin-bearer-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(test_res.status(), StatusCode::OK);
    let test_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(test_res.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(test_json["ok"], true);
    assert_eq!(test_json["status_code"], 200);
    assert_eq!(test_json["plan"], "Pro");
    assert_eq!(test_json["account"]["health"], "healthy");
    assert_eq!(test_json["account"]["workspace_name"], "Test Workspace");

    // 6. PATCH /api/admin/settings updates strategy & runtime settings and returns overview
    let settings_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri("/api/admin/settings")
                .header("authorization", "Bearer admin-bearer-token")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "routing_strategy": "least_used",
                        "default_model": "mistral-large-4-0",
                        "normalize_tool_call_ids": false
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(settings_res.status(), StatusCode::OK);
    let overview: Value = serde_json::from_slice(
        &axum::body::to_bytes(settings_res.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(overview["license"], "Apache-2.0");
    assert_eq!(overview["routing_strategy"], "least_used");
    assert_eq!(overview["default_model"], "mistral-large-4-0");
    assert_eq!(overview["normalize_tool_call_ids"], false);
    assert_eq!(overview["accounts_total"], 1);
    assert_eq!(overview["accounts_healthy"], 1);

    // 7. GET & POST /api/admin/models/refresh
    let refresh_res = app
        .clone()
        .oneshot(
            Request::post("/api/admin/models/refresh")
                .header("authorization", "Bearer admin-bearer-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(refresh_res.status(), StatusCode::OK);
    let refreshed: Value = serde_json::from_slice(
        &axum::body::to_bytes(refresh_res.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(refreshed["refreshed"], true);
    assert_eq!(refreshed["models"][0]["id"], "mistral-large-4-0");

    // 8. GET /api/admin/pi-config & POST /api/admin/pi-config/write
    let pi_res = app
        .clone()
        .oneshot(
            Request::get("/api/admin/pi-config?provider=vibe-test&dynamic=true")
                .header("authorization", "Bearer admin-bearer-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(pi_res.status(), StatusCode::OK);
    let pi_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(pi_res.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(pi_json["provider"], "vibe-test");
    assert!(!pi_json["pretty_json"]
        .as_str()
        .unwrap()
        .contains("admin-bearer-token"));

    let forbidden_path = dir.path().join("should-never-be-written.json");
    let write_res = app
        .clone()
        .oneshot(
            Request::post("/api/admin/pi-config/write")
                .header("authorization", "Bearer admin-bearer-token")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "provider": "vibe-test",
                        "dynamic": true,
                        "path": forbidden_path.to_string_lossy()
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(write_res.status(), StatusCode::OK);
    assert!(pi_target.exists(), "should write to configured pi_models_path");
    assert!(
        !forbidden_path.exists(),
        "HTTP caller must never be able to write arbitrary paths"
    );

    // 9. Browser PKCE login start + status endpoint
    let bl_start = app
        .clone()
        .oneshot(
            Request::post("/api/admin/accounts/browser-login/start")
                .header("authorization", "Bearer admin-bearer-token")
                .header("content-type", "application/json")
                .body(Body::from(json!({"label": "PKCE Account"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bl_start.status(), StatusCode::OK);
    let bl_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(bl_start.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let session_id = bl_json["session_id"].as_str().unwrap().to_owned();
    assert!(bl_json["sign_in_url"]
        .as_str()
        .unwrap()
        .contains("/sign-in/proc-test-1"));

    let bl_poll = app
        .clone()
        .oneshot(
            Request::get(format!("/api/admin/accounts/browser-login/{session_id}"))
                .header("authorization", "Bearer admin-bearer-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bl_poll.status(), StatusCode::OK);

    // 10. DELETE /api/admin/accounts/{id}
    let del_res = app
        .clone()
        .oneshot(
            Request::delete(format!("/api/admin/accounts/{acc_id}"))
                .header("authorization", "Bearer admin-bearer-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_res.status(), StatusCode::OK);
    let del_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(del_res.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(del_json["deleted"], true);
    assert_eq!(del_json["id"], acc_id);

    // 11. Static /ui redirect & /ui/ serving + Content-Type + path traversal rejection (unprotected so browser can load UI!)
    let ui_redirect = app
        .clone()
        .oneshot(Request::get("/ui").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(ui_redirect.status(), StatusCode::PERMANENT_REDIRECT);
    assert_eq!(
        ui_redirect
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok()),
        Some("/ui/")
    );

    let ui_index = app
        .clone()
        .oneshot(Request::get("/ui/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(ui_index.status(), StatusCode::OK);
    assert_eq!(
        ui_index
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("text/html; charset=utf-8")
    );
    assert_eq!(
        ui_index
            .headers()
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(
        ui_index
            .headers()
            .get("content-security-policy")
            .and_then(|v| v.to_str().ok()),
        Some("frame-ancestors 'none'")
    );
    let index_html = String::from_utf8(
        axum::body::to_bytes(ui_index.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(index_html.contains("Rune UI"));

    let ui_wasm = app
        .clone()
        .oneshot(
            Request::get("/ui/assets/app.wasm")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ui_wasm.status(), StatusCode::OK);
    assert_eq!(
        ui_wasm
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/wasm")
    );

    let traversal = app
        .oneshot(
            Request::get("/ui/%2e%2e/secret.txt")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(traversal.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn admin_api_enforces_origin_and_host_guards_and_scopes_cors_to_openai_routes() {
    let (api_base, console_base, _upstream_state) = spawn_mock_mistral().await;
    let dir = tempfile::tempdir().unwrap();
    let accounts_file = dir.path().join("accounts.json");
    let (app, _pool) = build_pool_proxy_app(api_base, console_base, accounts_file, None, None).await;

    // 1. Foreign Origin is rejected with 403 on ALL /api/admin/* routes (including /auth-status)
    for uri in ["/api/admin/auth-status", "/api/admin/overview"] {
        for bad_origin in [
            "https://evil.example",
            "http://127.0.0.1:9999",
            "https://127.0.0.1:8787",
            "null",
        ] {
            let res = app
                .clone()
                .oneshot(
                    Request::get(uri)
                        .header("origin", bad_origin)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                StatusCode::FORBIDDEN,
                "expected 403 for {uri} with Origin={bad_origin}"
            );
            assert!(
                res.headers().get("access-control-allow-origin").is_none(),
                "admin routes must not emit permissive CORS headers"
            );
        }
    }

    // 2. Same-origin and loopback equivalents on the same port are allowed (and still no permissive ACAO)
    for good_origin in [
        "http://127.0.0.1:8787",
        "http://localhost:8787",
        "http://[::1]:8787",
    ] {
        let res = app
            .clone()
            .oneshot(
                Request::get("/api/admin/overview")
                    .header("origin", good_origin)
                    .header("host", "localhost:8787")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            StatusCode::OK,
            "expected 200 for Origin={good_origin}"
        );
        assert!(res.headers().get("access-control-allow-origin").is_none());
    }

    // 3. Spoofed Host header (DNS rebinding) or wrong port is rejected with 403 on ALL /api/admin/* routes
    for uri in ["/api/admin/auth-status", "/api/admin/overview"] {
        for bad_host in [
            "evil.example:8787",
            "attacker.com",
            "192.168.1.50:8787",
            "127.0.0.1:9999",
        ] {
            let res = app
                .clone()
                .oneshot(
                    Request::get(uri)
                        .header("host", bad_host)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                StatusCode::FORBIDDEN,
                "expected 403 for {uri} with Host={bad_host}"
            );
        }
    }

    // 4. OpenAI-compatible + health routes still allow permissive CORS
    let health_cors = app
        .clone()
        .oneshot(
            Request::get("/health")
                .header("origin", "https://external-client.example")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health_cors.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        health_cors
            .headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("*")
    );

    let models_cors = app
        .oneshot(
            Request::get("/v1/models")
                .header("origin", "https://external-client.example")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(models_cors.status(), StatusCode::OK);
    assert_eq!(
        models_cors
            .headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("*")
    );
}

#[tokio::test]
async fn admin_api_wildcard_bind_allows_same_origin_and_blocks_cross_origin_and_dns_rebinding() {
    let (api_base, console_base, _upstream_state) = spawn_mock_mistral().await;
    let dir = tempfile::tempdir().unwrap();

    for listen_url in ["http://0.0.0.0:8787", "http://[::]:8787"] {
        let accounts_file = dir.path().join("accounts.json");
        let (app, _pool) = build_pool_proxy_app_with_options(
            api_base.clone(),
            console_base.clone(),
            accounts_file,
            None,
            None,
            None,
            listen_url,
        )
        .await;

        // Valid loopback and LAN IP Host + matching same-origin Origin succeed
        for (host, origin) in [
            ("127.0.0.1:8787", Some("http://127.0.0.1:8787")),
            ("localhost:8787", Some("http://127.0.0.1:8787")),
            ("[::1]:8787", Some("http://[::1]:8787")),
            ("192.168.1.50:8787", Some("http://192.168.1.50:8787")),
            ("192.168.1.50:8787", None),
        ] {
            let mut builder = Request::get("/api/admin/overview").header("host", host);
            if let Some(orig) = origin {
                builder = builder.header("origin", orig);
            }
            let res = app
                .clone()
                .oneshot(builder.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                StatusCode::OK,
                "expected 200 on {listen_url} for Host={host} Origin={origin:?}"
            );
        }

        // Cross-origin LAN IP mismatch, foreign Origin, foreign DNS Host, or wrong port must be rejected
        for (host, origin) in [
            ("192.168.1.50:8787", Some("http://192.168.1.99:8787")),
            ("192.168.1.50:8787", Some("http://127.0.0.1:8787")),
            ("127.0.0.1:8787", Some("https://evil.example")),
            ("192.168.1.50:8787", Some("http://192.168.1.50:9999")),
            ("evil.example:8787", None),
            ("evil.example:8787", Some("http://evil.example:8787")),
            ("127.0.0.1:9999", None),
        ] {
            let mut builder = Request::get("/api/admin/overview").header("host", host);
            if let Some(orig) = origin {
                builder = builder.header("origin", orig);
            }
            let res = app
                .clone()
                .oneshot(builder.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                StatusCode::FORBIDDEN,
                "expected 403 on {listen_url} for Host={host} Origin={origin:?}"
            );
        }
    }
}

#[tokio::test]
async fn upstream_403_does_not_brick_account_and_404_does_not_penalize_or_failover() {
    let (api_base, console_base, upstream_state) = spawn_mock_mistral().await;
    let dir = tempfile::tempdir().unwrap();
    let accounts_file = dir.path().join("accounts.json");
    let (app, pool) = build_pool_proxy_app(api_base, console_base, accounts_file, None, None).await;

    let acc_a = pool
        .add_account(NewAccountInput {
            label: "Primary".to_owned(),
            api_key: "sk-primary-403-404-test".to_owned(),
            proxy_url: None,
            api_base: None,
            console_base_url: None,
            priority: Some(10),
            weight: Some(1),
            enabled: Some(true),
            plan: None,
            workspace_name: None,
            email: None,
        })
        .unwrap();
    let acc_b = pool
        .add_account(NewAccountInput {
            label: "Backup".to_owned(),
            api_key: "sk-backup-403-404-test".to_owned(),
            proxy_url: None,
            api_base: None,
            console_base_url: None,
            priority: Some(20),
            weight: Some(1),
            enabled: Some(true),
            plan: None,
            workspace_name: None,
            email: None,
        })
        .unwrap();
    pool.set_routing_strategy(RoutingStrategy::PriorityFailover)
        .unwrap();

    let req_body = json!({
        "model": "mistral-large-4-0",
        "stream": false,
        "messages": [{"role": "user", "content": "hello"}]
    });

    // 1. 404 Not Found from Account A must return 404 immediately WITHOUT penalizing A or failing over to B
    upstream_state
        .behaviors
        .lock()
        .await
        .insert("sk-primary-403-404-test".to_owned(), "404".to_owned());

    let res404 = app
        .clone()
        .oneshot(
            Request::post("/v1/chat/completions")
                .header("content-type", "application/json")
                .body(Body::from(req_body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res404.status(), StatusCode::NOT_FOUND);
    let sum_a = pool.get_summary(&acc_a.id).unwrap();
    assert_eq!(sum_a.requests_err, 0);
    assert_ne!(sum_a.health, "cooldown");
    assert_ne!(sum_a.health, "auth_error");
    assert_eq!(pool.get_summary(&acc_b.id).unwrap().requests_ok, 0);

    // 2. 403 Forbidden from Account A fails over to Account B, but puts A in cooldown (NOT sticky auth_error!)
    upstream_state
        .behaviors
        .lock()
        .await
        .insert("sk-primary-403-404-test".to_owned(), "403".to_owned());

    let res403 = app
        .oneshot(
            Request::post("/v1/chat/completions")
                .header("content-type", "application/json")
                .body(Body::from(req_body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res403.status(), StatusCode::OK);
    let sum_a_after = pool.get_summary(&acc_a.id).unwrap();
    assert_eq!(sum_a_after.health, "cooldown");
    assert_ne!(sum_a_after.health, "auth_error");
    assert_eq!(pool.get_summary(&acc_b.id).unwrap().requests_ok, 1);
}

#[tokio::test]
async fn catalog_refresh_fails_over_to_second_account_when_first_fails() {
    let (api_base, console_base, _upstream_state) = spawn_mock_mistral().await;
    let dir = tempfile::tempdir().unwrap();
    let accounts_file = dir.path().join("accounts.json");
    let (app, pool) = build_pool_proxy_app(api_base, console_base, accounts_file, None, None).await;

    // Account 1 points to an unroutable local port; Account 2 uses the working mock server.
    pool.add_account(NewAccountInput {
        label: "Broken Catalog Account".to_owned(),
        api_key: "sk-broken-cat-111111".to_owned(),
        proxy_url: None,
        api_base: Some("http://127.0.0.1:1/v1".to_owned()),
        console_base_url: None,
        priority: Some(1),
        weight: Some(1),
        enabled: Some(true),
        plan: None,
        workspace_name: None,
        email: None,
    })
    .unwrap();
    pool.add_account(NewAccountInput {
        label: "Healthy Catalog Account".to_owned(),
        api_key: "sk-healthy-cat-222222".to_owned(),
        proxy_url: None,
        api_base: None,
        console_base_url: None,
        priority: Some(2),
        weight: Some(1),
        enabled: Some(true),
        plan: None,
        workspace_name: None,
        email: None,
    })
    .unwrap();
    pool.set_routing_strategy(RoutingStrategy::PriorityFailover)
        .unwrap();

    let refresh_res = app
        .oneshot(
            Request::post("/api/admin/models/refresh")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(refresh_res.status(), StatusCode::OK);
    let refreshed: Value = serde_json::from_slice(
        &axum::body::to_bytes(refresh_res.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(refreshed["refreshed"], true);
    assert_eq!(refreshed["models"][0]["id"], "mistral-large-4-0");
}

#[tokio::test]
async fn embedded_ui_serves_gzip_uncompressed_etag_and_allows_custom_ui_dir_override() {
    use miserable_proxy::server::{admin::active_ui_mode, embedded_ui};

    let (api_base, console_base, _upstream_state) = spawn_mock_mistral().await;
    let dir = tempfile::tempdir().unwrap();
    let accounts_file = dir.path().join("accounts.json");

    let custom_ui_dir = dir.path().join("custom-web-dist");
    std::fs::create_dir_all(&custom_ui_dir).unwrap();
    std::fs::write(
        custom_ui_dir.join("index.html"),
        "<!doctype html><html><body>Custom UI Override</body></html>",
    )
    .unwrap();

    // Explicit `--ui-dir` always takes precedence over embedded UI or disk fallback.
    assert_eq!(active_ui_mode(Some(&custom_ui_dir)), "custom-dir");
    let (override_app, _pool_override) = build_pool_proxy_app(
        api_base.clone(),
        console_base.clone(),
        accounts_file.clone(),
        None,
        Some(custom_ui_dir.clone()),
    )
    .await;

    let override_res = override_app
        .clone()
        .oneshot(
            Request::get("/ui/")
                .header("accept-encoding", "gzip")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(override_res.status(), StatusCode::OK);
    assert_eq!(
        override_res
            .headers()
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(
        override_res
            .headers()
            .get("content-security-policy")
            .and_then(|v| v.to_str().ok()),
        Some("frame-ancestors 'none'")
    );
    let override_html = String::from_utf8(
        axum::body::to_bytes(override_res.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(override_html.contains("Custom UI Override"));

    #[cfg(feature = "require-embedded-ui")]
    assert!(
        embedded_ui::has_embedded_ui(),
        "require-embedded-ui feature must embed the Web UI bundle"
    );

    if !embedded_ui::has_embedded_ui() {
        assert_eq!(embedded_ui::embedded_asset_count(), 0);
        assert_eq!(embedded_ui::embedded_total_compressed_bytes(), 0);
        assert!(embedded_ui::lookup_embedded_asset("index.html").is_none());
        return;
    }

    assert_eq!(active_ui_mode(None), "embedded");
    assert!(embedded_ui::embedded_asset_count() >= 3);
    assert!(embedded_ui::embedded_total_compressed_bytes() > 0);
    assert!(
        embedded_ui::lookup_embedded_asset("app.d.ts").is_none(),
        ".d.ts declarations must not be embedded"
    );

    let (app, _pool) = build_pool_proxy_app(api_base, console_base, accounts_file, None, None).await;

    // 1. Gzip-encoded `GET /ui/` (index.html)
    let index_gz = app
        .clone()
        .oneshot(
            Request::get("/ui/")
                .header("accept-encoding", "gzip, deflate, br")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(index_gz.status(), StatusCode::OK);
    assert_eq!(
        index_gz
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("text/html; charset=utf-8")
    );
    assert_eq!(
        index_gz
            .headers()
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(
        index_gz
            .headers()
            .get("content-security-policy")
            .and_then(|v| v.to_str().ok()),
        Some("frame-ancestors 'none'")
    );
    let index_etag = index_gz
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .expect("embedded index.html should emit ETag")
        .to_owned();
    assert!(index_etag.starts_with("\"sha256-"));
    let index_is_gzip = index_gz
        .headers()
        .get("content-encoding")
        .and_then(|v| v.to_str().ok())
        == Some("gzip");
    let index_gz_bytes = axum::body::to_bytes(index_gz.into_body(), usize::MAX)
        .await
        .unwrap();
    let index_plain = if index_is_gzip {
        String::from_utf8(embedded_ui::decompress_gzip(&index_gz_bytes).unwrap()).unwrap()
    } else {
        String::from_utf8(index_gz_bytes.to_vec()).unwrap()
    };
    assert!(
        index_plain.contains("<html") || index_plain.contains("<!doctype html"),
        "expected valid HTML from embedded index.html"
    );

    // 2. Gzip `GET /ui/app_bg.wasm` + uncompressed `\0asm` magic check + `304 If-None-Match`
    let wasm_gz = app
        .clone()
        .oneshot(
            Request::get("/ui/app_bg.wasm")
                .header("accept-encoding", "gzip")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wasm_gz.status(), StatusCode::OK);
    assert_eq!(
        wasm_gz
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/wasm")
    );
    assert_eq!(
        wasm_gz
            .headers()
            .get("content-encoding")
            .and_then(|v| v.to_str().ok()),
        Some("gzip")
    );
    assert_eq!(
        wasm_gz
            .headers()
            .get("vary")
            .and_then(|v| v.to_str().ok()),
        Some("Accept-Encoding")
    );
    assert_eq!(
        wasm_gz
            .headers()
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(
        wasm_gz
            .headers()
            .get("content-security-policy")
            .and_then(|v| v.to_str().ok()),
        Some("frame-ancestors 'none'")
    );
    let wasm_etag = wasm_gz
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .expect("embedded app_bg.wasm should emit ETag")
        .to_owned();
    let wasm_gz_bytes = axum::body::to_bytes(wasm_gz.into_body(), usize::MAX)
        .await
        .unwrap();
    let wasm_decompressed = embedded_ui::decompress_gzip(&wasm_gz_bytes).unwrap();
    assert!(
        wasm_decompressed.starts_with(b"\0asm"),
        "decompressed app_bg.wasm must start with WebAssembly magic header"
    );

    // Uncompressed request (no Accept-Encoding header) returns raw `\0asm` bytes directly.
    let wasm_raw = app
        .clone()
        .oneshot(
            Request::get("/ui/app_bg.wasm")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wasm_raw.status(), StatusCode::OK);
    assert_eq!(
        wasm_raw
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/wasm")
    );
    assert!(wasm_raw.headers().get("content-encoding").is_none());
    assert_eq!(
        wasm_raw
            .headers()
            .get("vary")
            .and_then(|v| v.to_str().ok()),
        Some("Accept-Encoding")
    );
    let wasm_raw_bytes = axum::body::to_bytes(wasm_raw.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(
        wasm_raw_bytes.starts_with(b"\0asm"),
        "uncompressed app_bg.wasm must start with WebAssembly magic header"
    );
    assert_eq!(wasm_raw_bytes.as_ref(), wasm_decompressed.as_slice());

    // `If-None-Match` returns `304 Not Modified` with empty body and security headers.
    let wasm_304 = app
        .clone()
        .oneshot(
            Request::get("/ui/app_bg.wasm")
                .header("if-none-match", &wasm_etag)
                .header("accept-encoding", "gzip")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wasm_304.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(
        wasm_304
            .headers()
            .get("etag")
            .and_then(|v| v.to_str().ok()),
        Some(wasm_etag.as_str())
    );
    assert_eq!(
        wasm_304
            .headers()
            .get("vary")
            .and_then(|v| v.to_str().ok()),
        Some("Accept-Encoding")
    );
    assert_eq!(
        wasm_304
            .headers()
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(
        wasm_304
            .headers()
            .get("content-security-policy")
            .and_then(|v| v.to_str().ok()),
        Some("frame-ancestors 'none'")
    );
    let body_304 = axum::body::to_bytes(wasm_304.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(body_304.is_empty());

    // Weak ETag `If-None-Match: W/<etag>` also returns `304 Not Modified`.
    let weak_304 = app
        .clone()
        .oneshot(
            Request::get("/ui/app_bg.wasm")
                .header("if-none-match", format!("W/{wasm_etag}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(weak_304.status(), StatusCode::NOT_MODIFIED);

    // 3. Nested `snippets/` asset served cleanly (required for real Rune bundles)
    let snippet_asset = embedded_ui::embedded_assets()
        .iter()
        .find(|asset| asset.path.starts_with("snippets/"));
    #[cfg(feature = "require-embedded-ui")]
    assert!(
        snippet_asset.is_some(),
        "expected at least one nested snippets/ asset in embedded bundle"
    );
    if let Some(snippet_asset) = snippet_asset {
        let snippet_res = app
            .clone()
            .oneshot(
                Request::get(format!("/ui/{}", snippet_asset.path))
                    .header("accept-encoding", "gzip")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(snippet_res.status(), StatusCode::OK);
        assert_eq!(
            snippet_res
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("text/javascript; charset=utf-8")
        );
        assert_eq!(
            snippet_res
                .headers()
                .get("x-content-type-options")
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
    }

    // 4. Path traversal returns 400 and unknown asset returns 404
    let traversal = app
        .clone()
        .oneshot(
            Request::get("/ui/%2e%2e/Cargo.toml")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(traversal.status(), StatusCode::BAD_REQUEST);

    let missing = app
        .oneshot(
            Request::get("/ui/nonexistent-asset.js")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn health_returns_503_when_no_account_is_usable() {
    let (api_base, console_base, _upstream_state) = spawn_mock_mistral().await;
    let dir = tempfile::tempdir().unwrap();
    let (app, pool) = build_pool_proxy_app(
        api_base,
        console_base,
        dir.path().join("accounts.json"),
        None,
        None,
    )
    .await;

    // Empty pool: nothing is usable.
    let res = app
        .clone()
        .oneshot(Request::get("/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);

    // One enabled account makes the service usable.
    let account = pool
        .add_account(NewAccountInput {
            label: "Rotated".to_owned(),
            api_key: "sk-health-check-1111111111".to_owned(),
            proxy_url: None,
            api_base: None,
            console_base_url: None,
            priority: Some(10),
            weight: Some(1),
            enabled: Some(true),
            plan: None,
            workspace_name: None,
            email: None,
        })
        .unwrap();
    let res = app
        .clone()
        .oneshot(Request::get("/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(
        &axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body["accounts_enabled"], 1);
    assert_eq!(body["accounts_usable"], 1);

    // A rotated key is a permanent failure, so the service becomes unhealthy again.
    pool.record_failure(
        &account.id,
        Some(401),
        None,
        true,
        "Your API key was rotated on 2026-11-27.".to_owned(),
    );
    let res = app
        .oneshot(Request::get("/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
}
