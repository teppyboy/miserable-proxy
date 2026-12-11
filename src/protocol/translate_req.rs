//! Translation from OpenAI Chat Completions requests to strict Mistral API payloads.

use std::collections::HashMap;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::catalog::reasoning::{resolve_mistral_reasoning_effort, takes_reasoning_input};
use crate::catalog::ModelInfo;
use crate::error::ProxyError;

use super::mistral::extract_mistral_content;
use super::openai::{OpenAiChatRequest, OpenAiMessage, OpenAiTool};

/// Maximum number of images Mistral accepts in a single chat completion request.
pub const MAX_REQUEST_IMAGES: usize = 8;

const BASE62_ALPHABET: &[u8; 62] =
    b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
const IMAGE_REMOVED_PLACEHOLDER: &str = "[Image removed: only the 8 most recent images are sent]";

/// Bidirectional map between client `tool_call_id`s and Mistral's strict 9-char alphanumeric IDs.
#[derive(Debug, Clone, Default)]
pub struct ToolCallIdMap {
    client_to_mistral: HashMap<String, String>,
    mistral_to_client: HashMap<String, String>,
}

impl ToolCallIdMap {
    /// Return `true` iff `id` matches Mistral's required `[a-zA-Z0-9]{9}` format.
    pub fn is_valid_mistral_tool_call_id(id: &str) -> bool {
        id.len() == 9 && id.bytes().all(|b| b.is_ascii_alphanumeric())
    }

    /// Normalize a client tool call ID to a unique deterministic 9-char alphanumeric ID when enabled.
    ///
    /// If `enabled == false` or `id` already satisfies `[a-zA-Z0-9]{9}`, returns `id` unchanged.
    pub fn normalize_or_keep(&mut self, id: &str, enabled: bool) -> String {
        if !enabled || Self::is_valid_mistral_tool_call_id(id) {
            return id.to_owned();
        }
        if let Some(existing) = self.client_to_mistral.get(id) {
            return existing.clone();
        }

        let mut counter: u32 = 0;
        loop {
            let candidate = deterministic_base62_id(id, counter);
            let collision = self
                .mistral_to_client
                .get(&candidate)
                .is_some_and(|other| other != id);
            if !collision {
                self.client_to_mistral
                    .insert(id.to_owned(), candidate.clone());
                self.mistral_to_client
                    .insert(candidate.clone(), id.to_owned());
                return candidate;
            }
            counter = counter.wrapping_add(1);
        }
    }

    /// Restore the original client tool call ID corresponding to `mistral_id`, if remapped.
    pub fn restore(&self, mistral_id: &str) -> String {
        self.mistral_to_client
            .get(mistral_id)
            .cloned()
            .unwrap_or_else(|| mistral_id.to_owned())
    }
}

fn deterministic_base62_id(id: &str, counter: u32) -> String {
    let mut hasher = Sha256::new();
    hasher.update(id.as_bytes());
    if counter > 0 {
        hasher.update(b":");
        hasher.update(counter.to_string().as_bytes());
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(9);
    for &byte in digest.iter().take(9) {
        let ch = BASE62_ALPHABET[(byte as usize) % BASE62_ALPHABET.len()] as char;
        out.push(ch);
    }
    out
}

/// Translated Mistral request plus metadata needed for response/stream translation and KV routing.
#[derive(Debug, Clone)]
pub struct TranslatedRequest {
    pub payload: Value,
    pub canonical_model: String,
    pub requested_model: String,
    pub stream: bool,
    pub tool_id_map: ToolCallIdMap,
    pub affinity_id: Option<String>,
}

/// Translate an incoming OpenAI Chat Completions request into a strict Mistral Chat Completions JSON body.
///
/// When `min_reasoning_max_tokens` is set and the request enables reasoning, the client
/// `max_tokens` is raised to the model's `max_output_tokens` so Mistral's reasoning tokens do not
/// consume the whole budget. A client value is never lowered.
pub fn translate_request(
    req: &OpenAiChatRequest,
    model_info: Option<&ModelInfo>,
    canonical_model: String,
    client_affinity: Option<&str>,
    normalize_tool_call_ids: bool,
    min_reasoning_max_tokens: bool,
) -> Result<TranslatedRequest, ProxyError> {
    if req.messages.is_empty() {
        return Err(ProxyError::InvalidRequest(
            "messages must contain at least one message".to_owned(),
        ));
    }
    if canonical_model.trim().is_empty() {
        return Err(ProxyError::InvalidRequest(
            "model must not be empty".to_owned(),
        ));
    }

    let requested_model = if req.model.trim().is_empty() {
        canonical_model.clone()
    } else {
        req.model.clone()
    };

    let stream = req.stream.unwrap_or(false);
    let sent_effort = resolve_mistral_reasoning_effort(model_info, req.reasoning_effort.as_deref());
    let replay_reasoning = takes_reasoning_input(model_info, sent_effort.as_deref());

    let mut tool_id_map = ToolCallIdMap::default();
    let mut tool_names_by_id: HashMap<String, String> = HashMap::new();
    let mut translated_messages = Vec::with_capacity(req.messages.len());

    for msg in &req.messages {
        translated_messages.push(translate_message(
            msg,
            replay_reasoning,
            normalize_tool_call_ids,
            &mut tool_id_map,
            &mut tool_names_by_id,
        ));
    }

    enforce_image_cap(&mut translated_messages, MAX_REQUEST_IMAGES);
    let affinity_id = derive_affinity_id(req, client_affinity);

    let mut body = Map::new();
    body.insert("model".to_owned(), Value::String(canonical_model.clone()));
    body.insert("messages".to_owned(), Value::Array(translated_messages));
    // Vibe CLI always streams from Mistral (even for compaction), and the non-streaming
    // handler assembles a response from that stream for OpenAI clients that asked for JSON.
    body.insert("stream".to_owned(), Value::Bool(true));

    if let Some(temp) = req.temperature {
        body.insert("temperature".to_owned(), json!(temp));
    }
    // Some Mistral models default below 1, which is invalid with greedy sampling.
    if let Some(top_p) = if req.temperature == Some(0.0) {
        Some(1.0)
    } else {
        req.top_p
    } {
        body.insert("top_p".to_owned(), json!(top_p));
    }
    let mut max_tokens = req.max_tokens.or(req.max_completion_tokens);
    if min_reasoning_max_tokens
        && sent_effort
            .as_deref()
            .is_some_and(|e| !e.eq_ignore_ascii_case("none"))
    {
        if let (Some(requested), Some(info)) = (max_tokens, model_info) {
            if requested < info.max_output_tokens {
                tracing::debug!(
                    model = %info.id,
                    requested,
                    raised = info.max_output_tokens,
                    "raising max_tokens so reasoning tokens do not exhaust the client budget"
                );
                max_tokens = Some(info.max_output_tokens);
            }
        }
    }
    if let Some(max_tokens) = max_tokens {
        body.insert("max_tokens".to_owned(), json!(max_tokens));
    }
    if let Some(effort) = sent_effort {
        body.insert("reasoning_effort".to_owned(), Value::String(effort));
    }

    if let Some(tools) = req.tools.as_deref().filter(|t| !t.is_empty()) {
        let translated_tools: Vec<Value> = tools.iter().map(translate_tool).collect();
        body.insert("tools".to_owned(), Value::Array(translated_tools));
        body.insert(
            "parallel_tool_calls".to_owned(),
            Value::Bool(req.parallel_tool_calls.unwrap_or(true)),
        );
        if let Some(tool_choice) = &req.tool_choice {
            body.insert("tool_choice".to_owned(), tool_choice.clone());
        }
    }

    if let Some(stop) = &req.stop {
        body.insert("stop".to_owned(), stop.clone());
    }
    if let Some(seed) = req.seed {
        body.insert("random_seed".to_owned(), json!(seed));
    }
    if let Some(fp) = req.frequency_penalty {
        body.insert("frequency_penalty".to_owned(), json!(fp));
    }
    if let Some(pp) = req.presence_penalty {
        body.insert("presence_penalty".to_owned(), json!(pp));
    }
    if let Some(rf) = &req.response_format {
        body.insert("response_format".to_owned(), rf.clone());
    }
    if let Some(n) = req.n {
        body.insert("n".to_owned(), json!(n));
    }
    // Mistral bills a Mistral-API key's calls as API usage unless the body carries
    // `metadata.call_type`; Vibe CLI requests always do, so mirror them to use the
    // Vibe plan allowance instead. The rest of the object mirrors
    // `build_request_metadata` in `vibe/core/telemetry/build_metadata.py`.
    let mut metadata = serde_json::Map::new();
    metadata.insert("os".to_owned(), json!(std::env::consts::OS));
    metadata.insert("arch".to_owned(), json!(std::env::consts::ARCH));
    if let Some(os_version) = os_version() {
        metadata.insert("os_version".to_owned(), json!(os_version));
    }
    metadata.insert("version".to_owned(), json!(crate::config::VIBE_VERSION));
    // Vibe's session id is stable for a conversation; the affinity key is the same idea.
    metadata.insert(
        "session_id".to_owned(),
        json!(affinity_id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string())),
    );
    metadata.insert("call_type".to_owned(), json!("main_call"));
    metadata.insert("entrypoint".to_owned(), json!("cli"));
    metadata.insert("client_name".to_owned(), json!("vibe"));
    metadata.insert(
        "client_version".to_owned(),
        json!(crate::config::VIBE_VERSION),
    );
    body.insert("metadata".to_owned(), Value::Object(metadata));

    Ok(TranslatedRequest {
        payload: Value::Object(body),
        canonical_model,
        requested_model,
        stream,
        tool_id_map,
        affinity_id,
    })
}

fn translate_message(
    msg: &OpenAiMessage,
    replay_reasoning: bool,
    normalize_tool_call_ids: bool,
    tool_id_map: &mut ToolCallIdMap,
    tool_names_by_id: &mut HashMap<String, String>,
) -> Value {
    match msg.role.as_str() {
        "developer" | "system" => {
            json!({
                "role": "system",
                "content": flatten_text_content(msg.content.as_ref()),
            })
        }
        "user" => {
            let content = translate_user_or_tool_content(msg.content.as_ref());
            json!({
                "role": "user",
                "content": content,
            })
        }
        "assistant" => translate_assistant_message(
            msg,
            replay_reasoning,
            normalize_tool_call_ids,
            tool_id_map,
            tool_names_by_id,
        ),
        "tool" => {
            let raw_id = msg.tool_call_id.as_deref().unwrap_or("");
            let norm_id =
                tool_id_map.normalize_or_keep(raw_id, normalize_tool_call_ids || raw_id.is_empty());

            let name = msg
                .name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| tool_names_by_id.get(&norm_id).map(String::as_str))
                .or_else(|| tool_names_by_id.get(raw_id).map(String::as_str))
                .unwrap_or("tool");

            let content = translate_user_or_tool_content(msg.content.as_ref());
            json!({
                "role": "tool",
                "tool_call_id": norm_id,
                "name": name,
                "content": content,
            })
        }
        other => {
            json!({
                "role": other,
                "content": flatten_text_content(msg.content.as_ref()),
            })
        }
    }
}

fn translate_assistant_message(
    msg: &OpenAiMessage,
    replay_reasoning: bool,
    normalize_tool_call_ids: bool,
    tool_id_map: &mut ToolCallIdMap,
    tool_names_by_id: &mut HashMap<String, String>,
) -> Value {
    let (content_text, content_thinking) =
        extract_assistant_text_and_thinking(msg.content.as_ref());

    let explicit_reasoning = msg
        .reasoning_content
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| msg.reasoning.as_deref().filter(|s| !s.is_empty()))
        .or_else(|| msg.reasoning_text.as_deref().filter(|s| !s.is_empty()));

    let reasoning = explicit_reasoning.unwrap_or(content_thinking.as_str());

    let mut translated_tool_calls = Vec::new();
    if let Some(tcs) = &msg.tool_calls {
        for tc in tcs {
            let norm_id =
                tool_id_map.normalize_or_keep(&tc.id, normalize_tool_call_ids || tc.id.is_empty());
            tool_names_by_id.insert(norm_id.clone(), tc.function.name.clone());
            if !tc.id.is_empty() {
                tool_names_by_id.insert(tc.id.clone(), tc.function.name.clone());
            }
            let args_str = match &tc.function.arguments {
                Value::String(s) => s.clone(),
                Value::Null => "{}".to_owned(),
                other => serde_json::to_string(other).unwrap_or_else(|_| "{}".to_owned()),
            };
            translated_tool_calls.push(json!({
                "id": norm_id,
                "type": "function",
                "function": {
                    "name": tc.function.name,
                    "arguments": args_str,
                }
            }));
        }
    }

    let has_tool_calls = !translated_tool_calls.is_empty();

    let content = if replay_reasoning && !reasoning.is_empty() {
        let mut parts = vec![json!({
            "type": "thinking",
            "thinking": [{"type": "text", "text": reasoning}],
        })];
        if !content_text.is_empty() {
            parts.push(json!({
                "type": "text",
                "text": content_text,
            }));
        }
        Value::Array(parts)
    } else if !content_text.is_empty() {
        Value::String(content_text)
    } else if has_tool_calls {
        Value::Null
    } else {
        Value::String(String::new())
    };

    let mut out = Map::new();
    out.insert("role".to_owned(), Value::String("assistant".to_owned()));
    out.insert("content".to_owned(), content);
    if has_tool_calls {
        out.insert("tool_calls".to_owned(), Value::Array(translated_tool_calls));
    }
    Value::Object(out)
}

fn extract_assistant_text_and_thinking(content: Option<&Value>) -> (String, String) {
    let Some(val) = content else {
        return (String::new(), String::new());
    };
    match val {
        Value::String(s) => (s.clone(), String::new()),
        Value::Array(_) => extract_mistral_content(Some(val)),
        _ => (String::new(), String::new()),
    }
}

fn translate_user_or_tool_content(content: Option<&Value>) -> Value {
    let Some(val) = content else {
        return Value::String(String::new());
    };

    match val {
        Value::String(s) => Value::String(s.clone()),
        Value::Array(parts) => {
            let has_image = parts.iter().any(is_image_url_part);
            if !has_image {
                return Value::String(flatten_text_parts(parts));
            }

            let mut out = Vec::with_capacity(parts.len());
            for part in parts {
                if let Some(img) = normalize_image_url_part(part) {
                    out.push(img);
                } else if let Some(text) = extract_text_part(part) {
                    out.push(json!({
                        "type": "text",
                        "text": text,
                    }));
                }
            }
            Value::Array(out)
        }
        Value::Null => Value::String(String::new()),
        other => Value::String(other.to_string()),
    }
}

fn flatten_text_content(content: Option<&Value>) -> String {
    let Some(val) = content else {
        return String::new();
    };
    match val {
        Value::String(s) => s.clone(),
        Value::Array(parts) => flatten_text_parts(parts),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn flatten_text_parts(parts: &[Value]) -> String {
    let texts: Vec<&str> = parts.iter().filter_map(extract_text_part).collect();
    if texts.len() <= 1 {
        texts.first().copied().unwrap_or("").to_owned()
    } else {
        texts
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
    }
}

fn extract_text_part(part: &Value) -> Option<&str> {
    match part {
        Value::String(s) => Some(s.as_str()),
        Value::Object(obj) => {
            let ptype = obj.get("type").and_then(Value::as_str).unwrap_or("");
            if ptype.is_empty()
                || ptype.eq_ignore_ascii_case("text")
                || ptype.eq_ignore_ascii_case("input_text")
            {
                obj.get("text").and_then(Value::as_str)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn is_image_url_part(part: &Value) -> bool {
    part.as_object()
        .and_then(|obj| obj.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|t| t.eq_ignore_ascii_case("image_url"))
}

fn normalize_image_url_part(part: &Value) -> Option<Value> {
    if !is_image_url_part(part) {
        return None;
    }
    let image_url = part.get("image_url")?;
    Some(json!({
        "type": "image_url",
        "image_url": image_url.clone(),
    }))
}

fn enforce_image_cap(messages: &mut [Value], max_images: usize) {
    let mut kept = 0usize;
    for msg in messages.iter_mut().rev() {
        let Some(parts) = msg.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        for part in parts.iter_mut().rev() {
            if is_image_url_part(part) {
                if kept < max_images {
                    kept += 1;
                } else {
                    *part = json!({
                        "type": "text",
                        "text": IMAGE_REMOVED_PLACEHOLDER,
                    });
                }
            }
        }
    }
}

fn translate_tool(tool: &OpenAiTool) -> Value {
    let mut func = Map::new();
    func.insert("name".to_owned(), Value::String(tool.function.name.clone()));
    if let Some(desc) = &tool.function.description {
        func.insert("description".to_owned(), Value::String(desc.clone()));
    }
    if let Some(params) = &tool.function.parameters {
        func.insert("parameters".to_owned(), params.clone());
    }
    // Note: `function.strict` is intentionally stripped because Mistral rejects it.
    json!({
        "type": "function",
        "function": Value::Object(func),
    })
}

fn derive_affinity_id(req: &OpenAiChatRequest, client_affinity: Option<&str>) -> Option<String> {
    if let Some(explicit) = client_affinity.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(explicit.to_owned());
    }
    if let Some(key) = req
        .prompt_cache_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(key.to_owned());
    }
    if let Some(user) = req.user.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(user.to_owned());
    }

    let mut hasher = Sha256::new();
    let mut hashed_any = false;

    for msg in &req.messages {
        if msg.role == "system" || msg.role == "developer" {
            let text = flatten_text_content(msg.content.as_ref());
            if !text.is_empty() {
                hasher.update(b"sys:");
                hasher.update(text.as_bytes());
                hasher.update(b"\0");
                hashed_any = true;
            }
        }
    }

    if let Some(first_user) = req.messages.iter().find(|m| m.role == "user") {
        let text = flatten_text_content(first_user.content.as_ref());
        if !text.is_empty() {
            hasher.update(b"usr:");
            hasher.update(text.as_bytes());
            hashed_any = true;
        }
    }

    if !hashed_any {
        return None;
    }

    let digest = hasher.finalize();
    let mut hex = String::with_capacity(32);
    for &byte in digest.iter().take(16) {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Some(hex)
}

/// OS version string for Vibe request metadata (`get_platform_version`).
fn os_version() -> Option<&'static str> {
    static VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let value = VERSION.get_or_init(detect_os_version);
    (!value.is_empty()).then_some(value.as_str())
}

fn detect_os_version() -> String {
    #[cfg(target_os = "linux")]
    if let Ok(raw) = std::fs::read_to_string("/proc/sys/kernel/osrelease") {
        return raw.trim().to_owned();
    }
    #[cfg(target_os = "macos")]
    if let Ok(out) = std::process::Command::new("sw_vers")
        .arg("-productVersion")
        .output()
    {
        if out.status.success() {
            return String::from_utf8_lossy(&out.stdout).trim().to_owned();
        }
    }
    #[cfg(windows)]
    if let Ok(out) = std::process::Command::new("cmd")
        .args(["/C", "ver"])
        .output()
    {
        if out.status.success() {
            let raw = String::from_utf8_lossy(&out.stdout);
            if let Some(inner) = raw
                .split("[Version ")
                .nth(1)
                .and_then(|rest| rest.split(']').next())
            {
                return inner.trim().to_owned();
            }
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::known_models::find_known_model;

    #[test]
    fn strips_disallowed_fields_and_maps_parameters() {
        let raw = json!({
            "model": "mistral-large-4-0",
            "messages": [
                { "role": "developer", "content": "Be concise." },
                { "role": "user", "content": [{ "type": "text", "text": "Hello" }, { "type": "text", "text": "World" }] }
            ],
            "temperature": 0.0,
            "top_p": 0.9,
            "max_completion_tokens": 1024,
            "seed": 42,
            "store": true,
            "stream": true,
            "stream_options": { "include_usage": true },
            "prompt_cache_key": "cache-key-1",
            "service_tier": "auto",
            "user": "user-123",
            "reasoning_effort": "xhigh",
            "tools": [
                {
                    "type": "function",
                    "function": {
                        "name": "read_file",
                        "description": "Read a file",
                        "parameters": { "type": "object", "properties": {} },
                        "strict": true
                    }
                }
            ]
        });

        let req: OpenAiChatRequest = serde_json::from_value(raw).expect("deserialize");
        let model = find_known_model("mistral-large-4-0");
        let translated = translate_request(
            &req,
            model.as_ref(),
            "mistral-large-4-0".to_owned(),
            None,
            true,
            false,
        )
        .expect("translate");

        let obj = translated.payload.as_object().expect("object");
        // Disallowed keys stripped
        assert!(!obj.contains_key("store"));
        assert!(!obj.contains_key("stream_options"));
        assert!(!obj.contains_key("max_completion_tokens"));
        assert!(!obj.contains_key("prompt_cache_key"));
        assert!(!obj.contains_key("service_tier"));
        assert!(!obj.contains_key("user"));
        assert!(!obj.contains_key("seed"));
        assert_eq!(obj.get("top_p"), Some(&json!(1.0)));
        // Mapped keys present
        assert_eq!(obj.get("max_tokens"), Some(&json!(1024)));
        assert_eq!(obj.get("random_seed"), Some(&json!(42)));
        assert_eq!(obj.get("reasoning_effort"), Some(&json!("high")));
        assert_eq!(obj.get("parallel_tool_calls"), Some(&json!(true)));
        // Vibe request metadata switches Mistral billing to the Vibe plan allowance.
        assert_eq!(obj["metadata"]["call_type"], json!("main_call"));
        assert_eq!(obj["metadata"]["client_name"], json!("vibe"));
        assert_eq!(obj["metadata"]["entrypoint"], json!("cli"));
        assert_eq!(obj["metadata"]["os"], json!(std::env::consts::OS));
        // Vibe is session-scoped; the affinity key doubles as its session id.
        assert_eq!(obj["metadata"]["session_id"], json!("cache-key-1"));
        // Vibe always streams upstream, so the payload does too even for stream=false clients.
        assert_eq!(obj["stream"], json!(true));

        // developer -> system, user text array flattened with \n\n
        let msgs = obj["messages"].as_array().expect("messages");
        assert_eq!(msgs[0]["role"], "system");
        assert_eq!(msgs[0]["content"], "Be concise.");
        assert_eq!(msgs[1]["role"], "user");
        assert_eq!(msgs[1]["content"], "Hello\n\nWorld");

        // tool strict stripped
        let tool_fn = &obj["tools"][0]["function"];
        assert!(tool_fn.get("strict").is_none());
        assert_eq!(tool_fn["name"], "read_file");

        // affinity derived from prompt_cache_key
        assert_eq!(translated.affinity_id.as_deref(), Some("cache-key-1"));
    }

    #[test]
    fn greedy_sampling_sets_top_p_when_the_client_omits_it() {
        let req = serde_json::from_value(json!({
            "model": "mistral-large-4-0",
            "messages": [{"role": "user", "content": "Hello"}],
            "temperature": 0.0
        }))
        .unwrap();
        let translated =
            translate_request(&req, None, "mistral-large-4-0".into(), None, true, false).unwrap();
        assert_eq!(translated.payload["top_p"], json!(1.0));
    }

    #[test]
    fn replays_reasoning_only_for_reasoning_models() {
        let raw = json!({
            "model": "mistral-large-4-0",
            "messages": [
                { "role": "user", "content": "Think" },
                {
                    "role": "assistant",
                    "reasoning_content": "step 1",
                    "content": "answer"
                },
                { "role": "user", "content": "Follow up" }
            ]
        });
        let req: OpenAiChatRequest = serde_json::from_value(raw).expect("deserialize");

        // Reasoning model replays thinking chunk
        let large = find_known_model("mistral-large-4-0");
        let t1 = translate_request(
            &req,
            large.as_ref(),
            "mistral-large-4-0".into(),
            None,
            true,
            false,
        )
        .expect("translate");
        let assistant_content = &t1.payload["messages"][1]["content"];
        assert_eq!(
            assistant_content,
            &json!([
                { "type": "thinking", "thinking": [{ "type": "text", "text": "step 1" }] },
                { "type": "text", "text": "answer" }
            ])
        );

        // Non-reasoning model strips reasoning_content and emits plain text
        let non_reason = find_known_model("mistral-large-2512");
        let t2 = translate_request(
            &req,
            non_reason.as_ref(),
            "mistral-large-2512".into(),
            None,
            true,
            false,
        )
        .expect("translate");
        assert_eq!(t2.payload["messages"][1]["content"], json!("answer"));
        assert!(t2.payload.get("reasoning_effort").is_none());
    }

    #[test]
    fn normalizes_tool_call_ids_and_backfills_tool_name() {
        let raw = json!({
            "model": "mistral-large-4-0",
            "messages": [
                { "role": "user", "content": "List files" },
                {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [
                        {
                            "id": "call_openai_long_id_12345",
                            "type": "function",
                            "function": { "name": "ls", "arguments": "{\"path\":\".\"}" }
                        },
                        {
                            "id": "AbCd12345",
                            "type": "function",
                            "function": { "name": "pwd", "arguments": "{}" }
                        }
                    ]
                },
                {
                    "role": "tool",
                    "tool_call_id": "call_openai_long_id_12345",
                    "content": "Cargo.toml"
                },
                {
                    "role": "tool",
                    "tool_call_id": "AbCd12345",
                    "content": "/repo"
                }
            ]
        });

        let req: OpenAiChatRequest = serde_json::from_value(raw).expect("deserialize");
        let translated =
            translate_request(&req, None, "mistral-large-4-0".into(), None, true, false)
                .expect("translate");

        let msgs = translated.payload["messages"].as_array().expect("messages");
        let norm_id_1 = msgs[1]["tool_calls"][0]["id"].as_str().expect("id1");
        let norm_id_2 = msgs[1]["tool_calls"][1]["id"].as_str().expect("id2");

        assert!(ToolCallIdMap::is_valid_mistral_tool_call_id(norm_id_1));
        assert_ne!(norm_id_1, "call_openai_long_id_12345");
        assert_eq!(
            translated.tool_id_map.restore(norm_id_1),
            "call_openai_long_id_12345"
        );
        // Valid 9-char alphanumeric ID preserved verbatim
        assert_eq!(norm_id_2, "AbCd12345");

        // Tool messages use matching normalized IDs and backfilled tool names
        assert_eq!(msgs[2]["tool_call_id"], norm_id_1);
        assert_eq!(msgs[2]["name"], "ls");
        assert_eq!(msgs[3]["tool_call_id"], "AbCd12345");
        assert_eq!(msgs[3]["name"], "pwd");
    }

    #[test]
    fn enforces_eight_image_cap_keeping_most_recent() {
        let mut parts = Vec::new();
        for i in 1..=10 {
            parts.push(json!({
                "type": "image_url",
                "image_url": { "url": format!("https://example.com/img{i}.png") }
            }));
        }

        let raw = json!({
            "model": "mistral-large-4-0",
            "messages": [
                { "role": "user", "content": parts }
            ]
        });
        let req: OpenAiChatRequest = serde_json::from_value(raw).expect("deserialize");
        let translated =
            translate_request(&req, None, "mistral-large-4-0".into(), None, true, false)
                .expect("translate");

        let content = translated.payload["messages"][0]["content"]
            .as_array()
            .expect("array");
        assert_eq!(content.len(), 10);
        // First 2 replaced with placeholder text
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[0]["text"], IMAGE_REMOVED_PLACEHOLDER);
        assert_eq!(content[1]["type"], "text");
        assert_eq!(content[1]["text"], IMAGE_REMOVED_PLACEHOLDER);
        // Last 8 preserved as image_url
        for (idx, item) in content.iter().enumerate().skip(2) {
            assert_eq!(item["type"], "image_url");
            assert_eq!(
                item["image_url"]["url"],
                format!("https://example.com/img{}.png", idx + 1)
            );
        }
    }

    #[test]
    fn derives_deterministic_affinity_from_system_and_first_user() {
        let req1: OpenAiChatRequest = serde_json::from_value(json!({
            "model": "mistral-large-4-0",
            "messages": [
                { "role": "system", "content": "System prompt" },
                { "role": "user", "content": "First question" }
            ]
        }))
        .expect("deserialize");

        let req2: OpenAiChatRequest = serde_json::from_value(json!({
            "model": "mistral-large-4-0",
            "messages": [
                { "role": "system", "content": "System prompt" },
                { "role": "user", "content": "First question" },
                { "role": "assistant", "content": "First answer" },
                { "role": "user", "content": "Second question" }
            ]
        }))
        .expect("deserialize");

        let t1 = translate_request(&req1, None, "mistral-large-4-0".into(), None, true, false)
            .expect("t1");
        let t2 = translate_request(&req2, None, "mistral-large-4-0".into(), None, true, false)
            .expect("t2");

        let a1 = t1.affinity_id.expect("affinity 1");
        let a2 = t2.affinity_id.expect("affinity 2");
        assert_eq!(a1.len(), 32);
        assert_eq!(a1, a2);
    }

    #[test]
    fn validates_empty_messages_and_handles_edge_cases() {
        let empty_req: OpenAiChatRequest = serde_json::from_value(json!({
            "model": "mistral-large-4-0",
            "messages": []
        }))
        .expect("deserialize");
        assert!(matches!(
            translate_request(
                &empty_req,
                None,
                "mistral-large-4-0".into(),
                None,
                true,
                false
            ),
            Err(ProxyError::InvalidRequest(_))
        ));

        // Explicit client_affinity overrides prompt_cache_key and user; max_tokens beats max_completion_tokens;
        // top_p kept when temperature != 0.0; empty tools omitted; reasoning fallback via `reasoning_text`;
        // normalize_tool_call_ids = false keeps non-9-char IDs verbatim.
        let req: OpenAiChatRequest = serde_json::from_value(json!({
            "model": "mistral-large-4-0",
            "temperature": 0.5,
            "top_p": 0.95,
            "max_tokens": 512,
            "max_completion_tokens": 2048,
            "prompt_cache_key": "ignored-key",
            "user": "ignored-user",
            "tools": [],
            "messages": [
                { "role": "user", "content": "hi" },
                {
                    "role": "assistant",
                    "reasoning_text": "alt reasoning",
                    "content": null,
                    "tool_calls": [{
                        "id": "custom_long_id",
                        "type": "function",
                        "function": { "name": "ping", "arguments": { "k": 1 } }
                    }]
                },
                {
                    "role": "tool",
                    "tool_call_id": "unknown_id_99",
                    "content": [{ "type": "image_url", "image_url": { "url": "data:image/png;base64,AAA" } }]
                }
            ]
        }))
        .expect("deserialize");

        let large = find_known_model("mistral-large-4-0");
        let translated = translate_request(
            &req,
            large.as_ref(),
            "mistral-large-4-0".into(),
            Some("explicit-affinity"),
            false,
            false,
        )
        .expect("translate");

        assert_eq!(translated.affinity_id.as_deref(), Some("explicit-affinity"));
        assert_eq!(translated.payload["max_tokens"], json!(512));
        assert_eq!(translated.payload["top_p"], json!(0.95));
        assert!(translated.payload.get("tools").is_none());
        assert!(translated.payload.get("parallel_tool_calls").is_none());

        let msgs = translated.payload["messages"].as_array().expect("msgs");
        assert_eq!(
            msgs[1]["content"],
            json!([{ "type": "thinking", "thinking": [{ "type": "text", "text": "alt reasoning" }] }])
        );
        assert_eq!(msgs[1]["tool_calls"][0]["id"], "custom_long_id");
        assert_eq!(
            msgs[1]["tool_calls"][0]["function"]["arguments"],
            r#"{"k":1}"#
        );
        assert_eq!(msgs[2]["name"], "tool");
        assert!(msgs[2]["content"].is_array());
    }

    #[test]
    fn empty_tool_call_id_on_tool_message_generates_valid_nine_char_id() {
        let req: OpenAiChatRequest = serde_json::from_value(json!({
            "model": "mistral-large-4-0",
            "messages": [
                { "role": "user", "content": "hi" },
                { "role": "tool", "tool_call_id": "", "name": "ping", "content": "pong" }
            ]
        }))
        .expect("deserialize");

        let translated =
            translate_request(&req, None, "mistral-large-4-0".into(), None, true, false)
                .expect("translate");
        let tool_id = translated.payload["messages"][1]["tool_call_id"]
            .as_str()
            .expect("tool_call_id string");
        assert!(
            ToolCallIdMap::is_valid_mistral_tool_call_id(tool_id),
            "expected valid 9-char alphanumeric ID, got `{tool_id}`"
        );
    }

    #[test]
    fn empty_assistant_and_tool_call_ids_normalize_identically_even_when_normalization_disabled() {
        let req: OpenAiChatRequest = serde_json::from_value(json!({
            "model": "mistral-large-4-0",
            "messages": [
                { "role": "user", "content": "hi" },
                {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [
                        {
                            "id": "",
                            "type": "function",
                            "function": { "name": "ping", "arguments": "{}" }
                        }
                    ]
                },
                { "role": "tool", "tool_call_id": "", "name": "ping", "content": "pong" }
            ]
        }))
        .expect("deserialize");

        let translated =
            translate_request(&req, None, "mistral-large-4-0".into(), None, false, false)
                .expect("translate");
        let assistant_id = translated.payload["messages"][1]["tool_calls"][0]["id"]
            .as_str()
            .expect("assistant tool_call id");
        let tool_id = translated.payload["messages"][2]["tool_call_id"]
            .as_str()
            .expect("tool message tool_call_id");
        assert!(
            ToolCallIdMap::is_valid_mistral_tool_call_id(assistant_id),
            "expected valid 9-char alphanumeric ID, got `{assistant_id}`"
        );
        assert_eq!(assistant_id, tool_id);
    }

    fn translate_budget(
        model_id: &str,
        reasoning_effort: Option<&str>,
        max_tokens: Option<u32>,
        min_reasoning_max_tokens: bool,
    ) -> Value {
        let mut raw = json!({
            "model": model_id,
            "messages": [{ "role": "user", "content": "hi" }]
        });
        if let Some(tokens) = max_tokens {
            raw["max_tokens"] = json!(tokens);
        }
        if let Some(effort) = reasoning_effort {
            raw["reasoning_effort"] = json!(effort);
        }
        let req: OpenAiChatRequest = serde_json::from_value(raw).expect("deserialize");
        let model = find_known_model(model_id);
        translate_request(
            &req,
            model.as_ref(),
            model_id.to_owned(),
            None,
            true,
            min_reasoning_max_tokens,
        )
        .expect("translate")
        .payload
    }

    #[test]
    fn raises_small_max_tokens_to_model_max_for_reasoning_requests() {
        // deepseek-v4-1-flash-1017 has max_output_tokens = 65536
        let payload = translate_budget("deepseek-v4-1-flash-1017", Some("high"), Some(4000), true);
        assert_eq!(payload["max_tokens"], json!(65_536));
        assert_eq!(payload["reasoning_effort"], json!("high"));
    }

    #[test]
    fn never_lowers_a_larger_max_tokens_for_reasoning_requests() {
        let payload = translate_budget(
            "deepseek-v4-1-flash-1017",
            Some("high"),
            Some(100_000),
            true,
        );
        assert_eq!(payload["max_tokens"], json!(100_000));
    }

    #[test]
    fn leaves_max_tokens_unchanged_without_reasoning_or_when_disabled() {
        // No reasoning effort sent upstream.
        let no_reasoning = translate_budget("deepseek-v4-1-flash-1017", None, Some(4000), true);
        assert_eq!(no_reasoning["max_tokens"], json!(4000));

        // Explicitly disabled reasoning keeps the client budget.
        let reasoning_none =
            translate_budget("deepseek-v4-1-flash-1017", Some("none"), Some(4000), true);
        assert_eq!(reasoning_none["max_tokens"], json!(4000));

        // Feature disabled leaves reasoning requests unchanged.
        let disabled =
            translate_budget("deepseek-v4-1-flash-1017", Some("high"), Some(4000), false);
        assert_eq!(disabled["max_tokens"], json!(4000));
    }

    #[test]
    fn does_not_invent_a_max_tokens_budget_when_none_was_requested() {
        let payload = translate_budget("deepseek-v4-1-flash-1017", Some("high"), None, true);
        assert!(payload.get("max_tokens").is_none());
    }
}
