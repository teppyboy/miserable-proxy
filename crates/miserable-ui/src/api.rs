//! Typed Admin REST API models and cross-target (native `ureq` + wasm32 `fetch`) client.

use std::fmt;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

pub const DEFAULT_NATIVE_SERVER_URL: &str = "http://127.0.0.1:8787";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AdminOverviewResponse {
    pub service: String,
    pub version: String,
    pub vibe_version: String,
    pub license: String,
    pub uptime_secs: u64,
    pub listen_url: String,
    pub openai_base_url: String,
    pub default_api_base: String,
    pub routing_strategy: String,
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

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AccountSummary {
    pub id: String,
    pub label: String,
    pub kind: String,
    pub enabled: bool,
    pub priority: u32,
    pub weight: u32,
    pub key_preview: String,
    pub proxy_url_display: Option<String>,
    pub has_proxy: bool,
    pub api_base: Option<String>,
    pub console_base_url: Option<String>,
    pub source: String,
    pub plan: Option<String>,
    pub workspace_name: Option<String>,
    pub email: Option<String>,
    pub health: String,
    pub cooldown_remaining_secs: u64,
    pub permanent_failure_reason: Option<String>,
    pub last_error: Option<String>,
    pub last_status_code: Option<u16>,
    pub last_latency_ms: Option<u64>,
    pub requests_ok: u64,
    pub requests_err: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub created_at: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AccountsListResponse {
    pub routing_strategy: String,
    pub accounts: Vec<AccountSummary>,
}

/// One billing allowance (`vibe_budget` or `api_budget`) from `/api/admin/usage`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UsageBudget {
    pub usage_percentage: f64,
    pub initial_budget: f64,
    pub currency: Option<String>,
    pub reset_at: Option<String>,
    pub payg_enabled: Option<bool>,
}

impl UsageBudget {
    /// Allowance already spent, in `currency` units.
    pub fn used(&self) -> f64 {
        self.initial_budget * self.usage_percentage / 100.0
    }
}

/// Plan and monthly allowances read from Mistral billing.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UsageResponse {
    pub available: bool,
    pub error: Option<String>,
    pub account_label: Option<String>,
    pub plan: Option<String>,
    pub plan_name: Option<String>,
    pub payg_enabled: Option<bool>,
    pub vibe_payg_enabled: Option<bool>,
    pub vibe_budget: Option<UsageBudget>,
    pub api_budget: Option<UsageBudget>,
    pub fetched_at_unix: u64,
}

#[derive(Clone, Default, Serialize)]
pub struct CreateAccountRequest {
    pub label: String,
    pub api_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_base: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub console_base_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub priority: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weight: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}

impl fmt::Debug for CreateAccountRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CreateAccountRequest")
            .field("label", &self.label)
            .field("api_key", &"[REDACTED]")
            .field("proxy_url", &self.proxy_url.as_ref().map(|_| "[REDACTED]"))
            .field("api_base", &self.api_base)
            .field("console_base_url", &self.console_base_url)
            .field("priority", &self.priority)
            .field("weight", &self.weight)
            .field("enabled", &self.enabled)
            .finish()
    }
}

#[derive(Clone, Default, Serialize)]
pub struct UpdateAccountRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_base: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub console_base_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub priority: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weight: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clear_cooldown: Option<bool>,
}

impl fmt::Debug for UpdateAccountRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpdateAccountRequest")
            .field("label", &self.label)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("proxy_url", &self.proxy_url.as_ref().map(|_| "[REDACTED]"))
            .field("api_base", &self.api_base)
            .field("console_base_url", &self.console_base_url)
            .field("priority", &self.priority)
            .field("weight", &self.weight)
            .field("enabled", &self.enabled)
            .field("clear_cooldown", &self.clear_cooldown)
            .finish()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeleteAccountResponse {
    pub deleted: bool,
    pub id: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TestAccountResponse {
    pub ok: bool,
    pub latency_ms: u64,
    pub status_code: Option<u16>,
    pub plan: Option<String>,
    pub api_base_url: Option<String>,
    pub error: Option<String>,
    pub account: Option<AccountSummary>,
}

#[derive(Clone, Default, Serialize)]
pub struct BrowserLoginStartRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub console_base_url: Option<String>,
}

impl fmt::Debug for BrowserLoginStartRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BrowserLoginStartRequest")
            .field("label", &self.label)
            .field("proxy_url", &self.proxy_url.as_ref().map(|_| "[REDACTED]"))
            .field("console_base_url", &self.console_base_url)
            .finish()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BrowserLoginStartResponse {
    pub session_id: String,
    pub sign_in_url: String,
    pub expires_in_secs: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BrowserLoginStatusResponse {
    pub status: String,
    pub account: Option<AccountSummary>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct UpdateSettingsRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub routing_strategy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub normalize_tool_call_ids: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelEntry {
    pub id: String,
    pub display_name: String,
    pub publisher: String,
    pub recommended: bool,
    pub context_window: u64,
    pub max_output_tokens: Option<u64>,
    pub supports_vision: bool,
    pub reasoning_levels: Vec<String>,
    pub can_turn_off_reasoning: bool,
    pub aliases: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelsListResponse {
    pub models: Vec<ModelEntry>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelsRefreshResponse {
    pub refreshed: bool,
    pub models: Vec<ModelEntry>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PiConfigResponse {
    pub provider: String,
    pub default_path: String,
    pub json: serde_json::Value,
    pub pretty_json: String,
}

#[derive(Clone, Default, Serialize)]
pub struct WritePiConfigRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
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

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WritePiConfigResponse {
    pub written: bool,
    pub path: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpMethod {
    Get,
    Post,
    Patch,
    Delete,
}

impl HttpMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
        }
    }
}

#[derive(Clone)]
pub struct ClientConfig {
    pub base_url: String,
    pub bearer_token: String,
}

impl fmt::Debug for ClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientConfig")
            .field("base_url", &self.base_url)
            .field("bearer_token", &"[REDACTED]")
            .finish()
    }
}

impl ClientConfig {
    pub fn endpoint(&self, path: &str) -> String {
        let base = self.base_url.trim().trim_end_matches('/');
        let path = path.trim_start_matches('/');
        format!("{base}/{path}")
    }
}

pub fn default_server_url() -> String {
    #[cfg(target_arch = "wasm32")]
    {
        if let Some(win) = web_sys::window()
            && let Ok(origin) = win.location().origin()
            && !origin.is_empty()
            && origin != "null"
        {
            return origin;
        }
        DEFAULT_NATIVE_SERVER_URL.to_owned()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let env_server = std::env::var("MISERABLE_PROXY_SERVER").ok();
        resolve_server_url(rune::extra_args(), env_server.as_deref())
    }
}

pub fn default_bearer_token() -> String {
    #[cfg(target_arch = "wasm32")]
    {
        String::new()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let env_key = std::env::var("MISERABLE_PROXY_API_KEY").ok();
        resolve_bearer_token(rune::extra_args(), env_key.as_deref())
    }
}

#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub fn resolve_server_url(args: &[String], env_server: Option<&str>) -> String {
    if let Some(cli_val) = parse_server_arg(args) {
        return cli_val;
    }
    if let Some(env_val) = env_server.map(str::trim).filter(|s| !s.is_empty()) {
        return env_val.trim_end_matches('/').to_owned();
    }
    DEFAULT_NATIVE_SERVER_URL.to_owned()
}

#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub fn resolve_bearer_token(args: &[String], env_api_key: Option<&str>) -> String {
    if let Some(cli_val) = parse_api_key_arg(args) {
        return cli_val;
    }
    if let Some(env_val) = env_api_key.map(str::trim).filter(|s| !s.is_empty()) {
        return env_val.to_owned();
    }
    String::new()
}

#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub fn parse_server_arg(args: &[String]) -> Option<String> {
    parse_flag_value(args, "--server").map(|v| v.trim_end_matches('/').to_owned())
}

#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub fn parse_api_key_arg(args: &[String]) -> Option<String> {
    parse_flag_value(args, "--api-key")
}

#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
fn parse_flag_value(args: &[String], flag: &str) -> Option<String> {
    let prefix = format!("{flag}=");
    let mut i = 0;
    while i < args.len() {
        if let Some(val) = args[i].strip_prefix(&prefix) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        } else if args[i] == flag
            && let Some(next) = args.get(i + 1)
        {
            let trimmed = next.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
            i += 1;
        }
        i += 1;
    }
    None
}

pub fn encode_query_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        let unreserved = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if unreserved {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn extract_error_message(status: u16, raw_body: &str) -> String {
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(raw_body)
        && let Some(msg) = val
            .get("error")
            .and_then(|e| {
                e.as_str()
                    .or_else(|| e.get("message").and_then(|m| m.as_str()))
            })
            .or_else(|| val.get("message").and_then(|m| m.as_str()))
    {
        return format!("HTTP {status}: {msg}");
    }
    let trimmed = raw_body.trim();
    if trimmed.is_empty() {
        format!("HTTP {status}")
    } else {
        let snippet: String = trimmed.chars().take(160).collect();
        format!("HTTP {status}: {snippet}")
    }
}

/// Dispatch an HTTP JSON request asynchronously and deliver the parsed result back to `AppHandle`.
pub fn dispatch_json<S, T>(
    handle: rune::AppHandle<S>,
    cfg: ClientConfig,
    method: HttpMethod,
    path: String,
    body_json: Option<String>,
    on_done: impl FnOnce(&mut S, &mut rune::Tx, Result<T, String>) -> bool + Send + 'static,
) where
    S: 'static,
    T: DeserializeOwned + Send + 'static,
{
    let url = cfg.endpoint(&path);
    let token = cfg.bearer_token.trim().to_owned();

    #[cfg(not(target_arch = "wasm32"))]
    {
        std::thread::spawn(move || {
            let result = execute_native::<T>(method, &url, &token, body_json.as_deref());
            handle.update_if(move |state, tx| on_done(state, tx, result));
        });
    }

    #[cfg(target_arch = "wasm32")]
    {
        wasm_bindgen_futures::spawn_local(async move {
            let result = execute_wasm::<T>(method, &url, &token, body_json.as_deref()).await;
            handle.update_if(move |state, tx| on_done(state, tx, result));
        });
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn execute_native<T: DeserializeOwned>(
    method: HttpMethod,
    url: &str,
    bearer_token: &str,
    body_json: Option<&str>,
) -> Result<T, String> {
    let config = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(std::time::Duration::from_secs(20)))
        .build();
    let agent: ureq::Agent = config.into();

    let mut resp = match method {
        HttpMethod::Get => {
            let mut req = agent.get(url).header("Accept", "application/json");
            if !bearer_token.is_empty() {
                req = req.header("Authorization", &format!("Bearer {bearer_token}"));
            }
            req.call().map_err(|e| format!("Network error: {e}"))?
        }
        HttpMethod::Delete => {
            let mut req = agent.delete(url).header("Accept", "application/json");
            if !bearer_token.is_empty() {
                req = req.header("Authorization", &format!("Bearer {bearer_token}"));
            }
            req.call().map_err(|e| format!("Network error: {e}"))?
        }
        HttpMethod::Post => {
            let mut req = agent
                .post(url)
                .header("Accept", "application/json")
                .header("Content-Type", "application/json");
            if !bearer_token.is_empty() {
                req = req.header("Authorization", &format!("Bearer {bearer_token}"));
            }
            req.send(body_json.unwrap_or("{}"))
                .map_err(|e| format!("Network error: {e}"))?
        }
        HttpMethod::Patch => {
            let mut req = agent
                .patch(url)
                .header("Accept", "application/json")
                .header("Content-Type", "application/json");
            if !bearer_token.is_empty() {
                req = req.header("Authorization", &format!("Bearer {bearer_token}"));
            }
            req.send(body_json.unwrap_or("{}"))
                .map_err(|e| format!("Network error: {e}"))?
        }
    };

    let status = resp.status().as_u16();
    let text = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("Failed reading response body: {e}"))?;
    if !(200..300).contains(&status) {
        return Err(extract_error_message(status, &text));
    }
    serde_json::from_str::<T>(&text).map_err(|e| format!("Invalid JSON response: {e}"))
}

#[cfg(target_arch = "wasm32")]
async fn execute_wasm<T: DeserializeOwned>(
    method: HttpMethod,
    url: &str,
    bearer_token: &str,
    body_json: Option<&str>,
) -> Result<T, String> {
    use wasm_bindgen::{JsCast, JsValue};
    use wasm_bindgen_futures::JsFuture;

    let window = web_sys::window().ok_or_else(|| "No browser window available".to_owned())?;
    let headers = web_sys::Headers::new().map_err(|e| format!("Headers error: {e:?}"))?;
    headers
        .set("Accept", "application/json")
        .map_err(|e| format!("Header error: {e:?}"))?;
    if matches!(method, HttpMethod::Post | HttpMethod::Patch) {
        headers
            .set("Content-Type", "application/json")
            .map_err(|e| format!("Header error: {e:?}"))?;
    }
    if !bearer_token.is_empty() {
        headers
            .set("Authorization", &format!("Bearer {bearer_token}"))
            .map_err(|e| format!("Header error: {e:?}"))?;
    }

    let init = web_sys::RequestInit::new();
    init.set_method(method.as_str());
    init.set_headers(&headers);
    if matches!(method, HttpMethod::Post | HttpMethod::Patch) {
        let payload = body_json.unwrap_or("{}");
        init.set_body(&JsValue::from_str(payload));
    }

    let promise: js_sys::Promise = window.fetch_with_str_and_init(url, &init);
    let resp: web_sys::Response = JsFuture::from(promise)
        .await
        .map_err(|e| format!("Fetch failed: {e:?}"))?
        .dyn_into()
        .map_err(|_| "Unexpected fetch response object".to_owned())?;

    let status = resp.status();
    let text_promise = resp
        .text()
        .map_err(|e| format!("Read body failed: {e:?}"))?;
    let text = JsFuture::from(text_promise)
        .await
        .map_err(|e| format!("Body await failed: {e:?}"))?
        .as_string()
        .unwrap_or_default();

    if !resp.ok() {
        return Err(extract_error_message(status, &text));
    }
    serde_json::from_str::<T>(&text).map_err(|e| format!("Invalid JSON response: {e}"))
}
