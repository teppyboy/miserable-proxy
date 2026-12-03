//! Translation from Mistral non-streaming responses and SSE chunks to OpenAI Chat Completions format.

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::error::{parse_upstream_error_body, ProxyError};

use super::mistral::{
    extract_mistral_content, stringify_non_streaming_arguments, stringify_streaming_arguments,
    MistralChatResponse, MistralStreamChunk, MistralToolCall, MistralUsage,
};
use super::openai::{
    OpenAiChatChunk, OpenAiChatResponse, OpenAiChoice, OpenAiChunkChoice, OpenAiChunkDelta,
    OpenAiChunkToolCall, OpenAiChunkToolFunction, OpenAiResponseMessage, OpenAiResponseToolCall,
    OpenAiResponseToolFunction,
};
use super::translate_req::ToolCallIdMap;

fn current_unix_timestamp() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0))
}

fn sanitize_tool_call_id(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("null"))
}

fn map_finish_reason(reason: Option<&str>, has_tool_calls: bool) -> Option<String> {
    let mapped = match reason {
        Some("model_length") => Some("length".to_owned()),
        Some(other) => Some(other.to_owned()),
        None => None,
    };

    if has_tool_calls {
        match mapped.as_deref() {
            Some("length") => mapped,
            _ => Some("tool_calls".to_owned()),
        }
    } else {
        mapped
    }
}

fn is_inline_error(val: &Value) -> bool {
    val.get("error").is_some()
        || val
            .get("object")
            .and_then(Value::as_str)
            .is_some_and(|o| o.eq_ignore_ascii_case("error"))
}

/// Translate a non-streaming Mistral chat completion JSON body into an OpenAI response.
pub fn translate_non_streaming_response(
    raw: Value,
    requested_model: &str,
    tool_id_map: &ToolCallIdMap,
) -> Result<OpenAiChatResponse, ProxyError> {
    if is_inline_error(&raw) {
        let raw_str = raw.to_string();
        let (message, error_type, code) = parse_upstream_error_body(&raw_str);
        return Err(ProxyError::UpstreamHttp {
            status: 502,
            message,
            error_type,
            code,
            correlation_id: None,
        });
    }

    let parsed: MistralChatResponse = serde_json::from_value(raw).map_err(|err| {
        ProxyError::UpstreamTransport(format!("failed to parse Mistral chat response: {err}"))
    })?;

    let mut choices = Vec::with_capacity(parsed.choices.len());
    for (idx, choice) in parsed.choices.into_iter().enumerate() {
        let choice_index = choice
            .index
            .unwrap_or_else(|| u32::try_from(idx).unwrap_or(0));
        let msg = choice.message.unwrap_or_default();

        let (text, reasoning) = extract_mistral_content(msg.content.as_ref());

        let tool_calls = translate_non_streaming_tool_calls(msg.tool_calls, tool_id_map);
        let has_tool_calls = tool_calls.is_some();

        let content = if !text.is_empty() {
            Some(text)
        } else if has_tool_calls {
            None
        } else {
            Some(String::new())
        };

        let reasoning_content = (!reasoning.is_empty()).then_some(reasoning);
        let finish_reason = map_finish_reason(choice.finish_reason.as_deref(), has_tool_calls);

        choices.push(OpenAiChoice {
            index: choice_index,
            message: OpenAiResponseMessage {
                role: msg.role.unwrap_or_else(|| "assistant".to_owned()),
                content,
                reasoning_content,
                tool_calls,
            },
            finish_reason,
        });
    }

    let usage = parsed.usage.map(MistralUsage::into_openai_usage);

    Ok(OpenAiChatResponse {
        id: parsed
            .id
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("chatcmpl-{}", uuid::Uuid::new_v4())),
        object: "chat.completion".to_owned(),
        created: parsed.created.unwrap_or_else(current_unix_timestamp),
        model: requested_model.to_owned(),
        choices,
        usage,
    })
}

fn translate_non_streaming_tool_calls(
    tool_calls: Option<Vec<MistralToolCall>>,
    tool_id_map: &ToolCallIdMap,
) -> Option<Vec<OpenAiResponseToolCall>> {
    let tcs = tool_calls.filter(|v| !v.is_empty())?;
    let mut out = Vec::with_capacity(tcs.len());
    for (idx, tc) in tcs.into_iter().enumerate() {
        let id = match sanitize_tool_call_id(tc.id.as_deref()) {
            Some(raw_id) => tool_id_map.restore(raw_id),
            None => format!("tool_call_{idx}"),
        };
        let (name, arguments) = match tc.function {
            Some(f) => (
                f.name.unwrap_or_default(),
                stringify_non_streaming_arguments(f.arguments.as_ref()),
            ),
            None => (String::new(), "{}".to_owned()),
        };
        out.push(OpenAiResponseToolCall {
            id,
            call_type: "function".to_owned(),
            function: OpenAiResponseToolFunction { name, arguments },
        });
    }
    Some(out)
}

#[derive(Debug, Clone, Default)]
struct StreamToolState {
    emitted_header: bool,
    last_raw_id: Option<String>,
    emitted_id: Option<String>,
    last_name: Option<String>,
}

/// Stateful SSE chunk translator converting Mistral stream chunks into OpenAI SSE chunks.
#[derive(Debug, Clone)]
pub struct StreamTranslator {
    requested_model: String,
    tool_id_map: ToolCallIdMap,
    stream_id: Option<String>,
    created: Option<i64>,
    sent_role: bool,
    has_emitted_output: bool,
    saw_finish_reason: bool,
    saw_tool_calls: bool,
    next_tool_index: u32,
    tool_states: HashMap<u32, StreamToolState>,
}

impl StreamTranslator {
    /// Create a new stream translator for one upstream streaming request.
    pub fn new(requested_model: String, tool_id_map: ToolCallIdMap) -> Self {
        Self {
            requested_model,
            tool_id_map,
            stream_id: None,
            created: None,
            sent_role: false,
            has_emitted_output: false,
            saw_finish_reason: false,
            saw_tool_calls: false,
            next_tool_index: 0,
            tool_states: HashMap::new(),
        }
    }

    /// Whether any visible content, reasoning, or tool call delta has been emitted.
    pub fn has_emitted_output(&self) -> bool {
        self.has_emitted_output
    }

    /// Whether an explicit (or synthesized) `finish_reason` has already been emitted.
    pub fn saw_finish_reason(&self) -> bool {
        self.saw_finish_reason
    }

    /// Translate one Mistral SSE `data:` JSON payload into zero, one, or more OpenAI chunks.
    pub fn translate_chunk(&mut self, raw_json: &str) -> Result<Vec<OpenAiChatChunk>, ProxyError> {
        let val: Value = serde_json::from_str(raw_json).map_err(|err| {
            ProxyError::IncompleteStream(format!("invalid Mistral SSE JSON chunk: {err}"))
        })?;

        if let Some(error) = val.get("error").filter(|v| !v.is_null()) {
            let (message, error_type, code) = parse_upstream_error_body(raw_json);
            let status = error
                .get("raw_status_code")
                .and_then(Value::as_u64)
                .filter(|code| (400..=599).contains(code))
                .unwrap_or(502) as u16;
            return Err(ProxyError::UpstreamHttp {
                status,
                message: error.as_str().unwrap_or(&message).to_owned(),
                error_type,
                code,
                correlation_id: None,
            });
        }
        if is_inline_error(&val) {
            let (message, _, _) = parse_upstream_error_body(raw_json);
            return Err(ProxyError::IncompleteStream(message));
        }

        let chunk: MistralStreamChunk = serde_json::from_value(val).map_err(|err| {
            ProxyError::IncompleteStream(format!("failed to decode Mistral SSE chunk: {err}"))
        })?;

        if let Some(id) = chunk.id.filter(|s| !s.is_empty()) {
            self.stream_id = Some(id);
        }
        if let Some(created) = chunk.created {
            self.created = Some(created);
        }

        let usage = chunk.usage.map(MistralUsage::into_openai_usage);

        if chunk.choices.is_empty() {
            if let Some(u) = usage {
                return Ok(vec![self.build_chunk(Vec::new(), Some(u))]);
            }
            return Ok(Vec::new());
        }

        let mut emitted = Vec::new();
        let choice_count = chunk.choices.len();
        let mut remaining_usage = usage;

        for (i, choice) in chunk.choices.into_iter().enumerate() {
            let is_last_choice = i + 1 == choice_count;
            let choice_index = choice
                .index
                .unwrap_or_else(|| u32::try_from(i).unwrap_or(0));

            if choice.finish_reason.as_deref() == Some("error") {
                return Err(ProxyError::IncompleteStream(
                    "Mistral stream aborted with finish_reason=error".to_owned(),
                ));
            }

            let delta = choice.delta.unwrap_or_default();
            let (text, reasoning) = extract_mistral_content(delta.content.as_ref());
            let tool_calls = self.translate_stream_tool_calls(delta.tool_calls);

            let has_text = !text.is_empty();
            let has_reasoning = !reasoning.is_empty();
            let has_tools = !tool_calls.is_empty();

            if has_tools {
                self.saw_tool_calls = true;
            }

            let finish_reason = match choice.finish_reason.as_deref() {
                Some("model_length") => Some("length".to_owned()),
                Some("stop") if self.saw_tool_calls => Some("tool_calls".to_owned()),
                Some(other) => Some(other.to_owned()),
                None => None,
            };

            let chunk_usage = if is_last_choice {
                remaining_usage.take()
            } else {
                None
            };

            // Skip empty chunks (e.g. pure empty thinking close markers `{"type":"thinking","thinking":[]}`)
            // when no text, reasoning, tool calls, finish_reason, or usage are present.
            if !has_text
                && !has_reasoning
                && !has_tools
                && finish_reason.is_none()
                && chunk_usage.is_none()
            {
                continue;
            }

            if has_text || has_reasoning || has_tools {
                self.has_emitted_output = true;
            }
            if finish_reason.is_some() {
                self.saw_finish_reason = true;
            }

            let role_for_first = if !self.sent_role {
                self.sent_role = true;
                Some(delta.role.unwrap_or_else(|| "assistant".to_owned()))
            } else {
                None
            };

            if has_reasoning && has_text {
                // Emit reasoning first and visible text second so naive OpenAI clients never
                // drop or misorder mixed thinking+text chunks.
                let reasoning_choice = OpenAiChunkChoice {
                    index: choice_index,
                    delta: OpenAiChunkDelta {
                        role: role_for_first,
                        content: None,
                        reasoning_content: Some(reasoning),
                        tool_calls: None,
                    },
                    finish_reason: None,
                };
                emitted.push(self.build_chunk(vec![reasoning_choice], None));

                let text_choice = OpenAiChunkChoice {
                    index: choice_index,
                    delta: OpenAiChunkDelta {
                        role: None,
                        content: Some(text),
                        reasoning_content: None,
                        tool_calls: has_tools.then_some(tool_calls),
                    },
                    finish_reason,
                };
                emitted.push(self.build_chunk(vec![text_choice], chunk_usage));
            } else {
                let single_choice = OpenAiChunkChoice {
                    index: choice_index,
                    delta: OpenAiChunkDelta {
                        role: role_for_first,
                        content: has_text.then_some(text),
                        reasoning_content: has_reasoning.then_some(reasoning),
                        tool_calls: has_tools.then_some(tool_calls),
                    },
                    finish_reason,
                };
                emitted.push(self.build_chunk(vec![single_choice], chunk_usage));
            }
        }

        if let Some(u) = remaining_usage {
            emitted.push(self.build_chunk(Vec::new(), Some(u)));
        }

        Ok(emitted)
    }

    /// Emit a synthetic terminal chunk if the stream ended cleanly without a `finish_reason`.
    pub fn finalize(&mut self) -> Vec<OpenAiChatChunk> {
        if self.saw_finish_reason || !self.has_emitted_output {
            return Vec::new();
        }
        self.saw_finish_reason = true;
        let reason = if self.saw_tool_calls {
            "tool_calls"
        } else {
            "stop"
        };
        let choice = OpenAiChunkChoice {
            index: 0,
            delta: OpenAiChunkDelta::default(),
            finish_reason: Some(reason.to_owned()),
        };
        vec![self.build_chunk(vec![choice], None)]
    }

    fn translate_stream_tool_calls(
        &mut self,
        tool_calls: Option<Vec<MistralToolCall>>,
    ) -> Vec<OpenAiChunkToolCall> {
        let Some(tcs) = tool_calls.filter(|v| !v.is_empty()) else {
            return Vec::new();
        };

        let mut out = Vec::with_capacity(tcs.len());
        for tc in tcs {
            let index = match tc.index {
                Some(idx) => {
                    if idx >= self.next_tool_index {
                        self.next_tool_index = idx.saturating_add(1);
                    }
                    idx
                }
                None => {
                    let idx = self.next_tool_index;
                    self.next_tool_index = self.next_tool_index.saturating_add(1);
                    idx
                }
            };

            let state = self.tool_states.entry(index).or_default();

            let raw_valid_id = sanitize_tool_call_id(tc.id.as_deref());
            let out_id = match raw_valid_id {
                Some(raw_id) => {
                    let is_dup = state.last_raw_id.as_deref() == Some(raw_id);
                    if state.emitted_id.is_some() && is_dup {
                        None
                    } else {
                        let restored = self.tool_id_map.restore(raw_id);
                        state.last_raw_id = Some(raw_id.to_owned());
                        state.emitted_id = Some(restored.clone());
                        Some(restored)
                    }
                }
                None => {
                    if !state.emitted_header {
                        let synth = format!("tool_call_{index}");
                        state.emitted_id = Some(synth.clone());
                        Some(synth)
                    } else {
                        None
                    }
                }
            };

            let call_type = if !state.emitted_header {
                state.emitted_header = true;
                Some("function".to_owned())
            } else {
                None
            };

            let function = tc.function.and_then(|f| {
                let name = f.name.filter(|s| !s.is_empty()).and_then(|n| {
                    if state.last_name.as_deref() == Some(n.as_str()) {
                        None
                    } else {
                        state.last_name = Some(n.clone());
                        Some(n)
                    }
                });
                let arguments = stringify_streaming_arguments(f.arguments.as_ref());
                if name.is_none() && arguments.is_none() {
                    None
                } else {
                    Some(OpenAiChunkToolFunction { name, arguments })
                }
            });

            if out_id.is_none() && call_type.is_none() && function.is_none() {
                continue;
            }

            out.push(OpenAiChunkToolCall {
                index,
                id: out_id,
                call_type,
                function,
            });
        }

        out
    }

    fn build_chunk(
        &mut self,
        choices: Vec<OpenAiChunkChoice>,
        usage: Option<super::openai::OpenAiUsage>,
    ) -> OpenAiChatChunk {
        let id = self
            .stream_id
            .get_or_insert_with(|| format!("chatcmpl-{}", uuid::Uuid::new_v4()))
            .clone();
        let created = *self.created.get_or_insert_with(current_unix_timestamp);

        OpenAiChatChunk {
            id,
            object: "chat.completion.chunk".to_owned(),
            created,
            model: self.requested_model.clone(),
            choices,
            usage,
        }
    }
}


/// Merge translated stream chunks into one non-streaming OpenAI response.
///
/// Vibe only streams from Mistral, so the proxy forwards `stream: true` upstream even for a
/// client that asked for JSON and folds the translated chunks back into one message.
pub fn aggregate_chunks(chunks: Vec<OpenAiChatChunk>, fallback_model: String) -> OpenAiChatResponse {
    let mut id = String::new();
    let mut created = 0;
    let mut model = fallback_model;
    let mut usage = None;
    let mut role = "assistant".to_owned();
    let mut content = String::new();
    let mut reasoning = String::new();
    let mut finish_reason = None;
    // (index, id, name, arguments) per tool call, in upstream order.
    let mut calls: Vec<(u32, String, String, String)> = Vec::new();

    for chunk in chunks {
        if !chunk.id.is_empty() {
            id = chunk.id;
        }
        if chunk.created != 0 {
            created = chunk.created;
        }
        if !chunk.model.is_empty() {
            model = chunk.model;
        }
        if chunk.usage.is_some() {
            usage = chunk.usage;
        }
        for choice in chunk.choices {
            if let Some(value) = choice.delta.role {
                role = value;
            }
            if let Some(text) = choice.delta.content {
                content.push_str(&text);
            }
            if let Some(text) = choice.delta.reasoning_content {
                reasoning.push_str(&text);
            }
            for call in choice.delta.tool_calls.unwrap_or_default() {
                let pos = match calls.iter().position(|(index, ..)| *index == call.index) {
                    Some(pos) => pos,
                    None => {
                        calls.push((call.index, String::new(), String::new(), String::new()));
                        calls.len() - 1
                    }
                };
                let slot = &mut calls[pos];
                if let Some(value) = call.id {
                    slot.1 = value;
                }
                if let Some(function) = call.function {
                    if let Some(name) = function.name {
                        slot.2 = name;
                    }
                    if let Some(arguments) = function.arguments {
                        slot.3.push_str(&arguments);
                    }
                }
            }
            if choice.finish_reason.is_some() {
                finish_reason = choice.finish_reason;
            }
        }
    }

    let has_calls = !calls.is_empty();
    let tool_calls: Vec<OpenAiResponseToolCall> = calls
        .into_iter()
        .map(|(_, id, name, arguments)| OpenAiResponseToolCall {
            id,
            call_type: "function".to_owned(),
            function: OpenAiResponseToolFunction { name, arguments },
        })
        .collect();

    OpenAiChatResponse {
        id: if id.is_empty() {
            format!("chatcmpl-{}", uuid::Uuid::new_v4())
        } else {
            id
        },
        object: "chat.completion".to_owned(),
        created: if created == 0 {
            current_unix_timestamp()
        } else {
            created
        },
        model,
        choices: vec![OpenAiChoice {
            index: 0,
            message: OpenAiResponseMessage {
                role,
                content: (!content.is_empty()).then_some(content),
                reasoning_content: (!reasoning.is_empty()).then_some(reasoning),
                tool_calls: has_calls.then_some(tool_calls),
            },
            finish_reason,
        }],
        usage,
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn translates_non_streaming_with_thinking_dict_args_and_null_id() {
        let mut id_map = ToolCallIdMap::default();
        let norm = id_map.normalize_or_keep("call_original_client_id", true);

        let raw = json!({
            "id": "cmpl-mistral-1",
            "object": "chat.completion",
            "created": 1700000000,
            "model": "mistral-large-4-0",
            "choices": [
                {
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": [
                            { "type": "thinking", "thinking": [{ "type": "text", "text": "Checking files..." }] },
                            { "type": "text", "text": "Running tool" }
                        ],
                        "tool_calls": [
                            {
                                "id": norm,
                                "type": "function",
                                "function": { "name": "read", "arguments": { "path": "Cargo.toml" } }
                            },
                            {
                                "id": "null",
                                "type": "function",
                                "function": { "name": "pwd", "arguments": {} }
                            }
                        ]
                    },
                    "finish_reason": "stop"
                }
            ],
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 50
            }
        });

        let resp = translate_non_streaming_response(raw, "mistral-large-latest", &id_map)
            .expect("translate");

        assert_eq!(resp.model, "mistral-large-latest");
        assert_eq!(resp.choices.len(), 1);
        let choice = &resp.choices[0];
        assert_eq!(choice.finish_reason.as_deref(), Some("tool_calls"));
        assert_eq!(
            choice.message.reasoning_content.as_deref(),
            Some("Checking files...")
        );
        assert_eq!(choice.message.content.as_deref(), Some("Running tool"));

        let tcs = choice.message.tool_calls.as_ref().expect("tool_calls");
        assert_eq!(tcs.len(), 2);
        assert_eq!(tcs[0].id, "call_original_client_id");
        assert_eq!(tcs[0].function.arguments, r#"{"path":"Cargo.toml"}"#);
        assert_eq!(tcs[1].id, "tool_call_1");
        assert_eq!(tcs[1].function.arguments, "{}");

        let usage = resp.usage.expect("usage");
        assert_eq!(usage.prompt_tokens, 100);
        assert_eq!(usage.completion_tokens, 50);
        assert_eq!(usage.total_tokens, 150);
    }

    #[test]
    fn maps_model_length_to_length() {
        let raw = json!({
            "id": "cmpl-2",
            "created": 1700000001,
            "model": "mistral-large-4-0",
            "choices": [
                {
                    "index": 0,
                    "message": { "role": "assistant", "content": "cut off" },
                    "finish_reason": "model_length"
                }
            ]
        });
        let resp =
            translate_non_streaming_response(raw, "mistral-large-4-0", &ToolCallIdMap::default())
                .expect("translate");
        assert_eq!(resp.choices[0].finish_reason.as_deref(), Some("length"));
    }

    #[test]
    fn streams_mixed_thinking_and_text_and_skips_empty_close_marker() {
        let mut tr = StreamTranslator::new("mistral-large-4-0".into(), ToolCallIdMap::default());

        // Chunk 1: pure thinking
        let c1 = tr
            .translate_chunk(
                &json!({
                    "id": "s1",
                    "created": 1700000000,
                    "model": "mistral-large-4-0",
                    "choices": [{
                        "index": 0,
                        "delta": {
                            "role": "assistant",
                            "content": [{ "type": "thinking", "thinking": [{ "type": "text", "text": "2+2=" }] }]
                        },
                        "finish_reason": null
                    }]
                })
                .to_string(),
            )
            .expect("c1");
        assert_eq!(c1.len(), 1);
        assert_eq!(c1[0].choices[0].delta.role.as_deref(), Some("assistant"));
        assert_eq!(
            c1[0].choices[0].delta.reasoning_content.as_deref(),
            Some("2+2=")
        );
        assert!(c1[0].choices[0].delta.content.is_none());

        // Chunk 2: empty thinking close marker -> skipped!
        let c2 = tr
            .translate_chunk(
                &json!({
                    "id": "s1",
                    "created": 1700000000,
                    "model": "mistral-large-4-0",
                    "choices": [{
                        "index": 0,
                        "delta": {
                            "content": [{ "type": "thinking", "thinking": [], "closed": true }]
                        },
                        "finish_reason": null
                    }]
                })
                .to_string(),
            )
            .expect("c2");
        assert!(c2.is_empty());

        // Chunk 3: mixed thinking + text in same chunk -> split into 2 sequential chunks!
        let c3 = tr
            .translate_chunk(
                &json!({
                    "id": "s1",
                    "created": 1700000000,
                    "model": "mistral-large-4-0",
                    "choices": [{
                        "index": 0,
                        "delta": {
                            "content": [
                                { "type": "thinking", "thinking": [{ "type": "text", "text": "4." }] },
                                { "type": "text", "text": "4" }
                            ]
                        },
                        "finish_reason": null
                    }]
                })
                .to_string(),
            )
            .expect("c3");
        assert_eq!(c3.len(), 2);
        assert_eq!(
            c3[0].choices[0].delta.reasoning_content.as_deref(),
            Some("4.")
        );
        assert!(c3[0].choices[0].delta.content.is_none());
        assert_eq!(c3[1].choices[0].delta.content.as_deref(), Some("4"));
        assert!(c3[1].choices[0].delta.reasoning_content.is_none());

        // Chunk 4: final with model_length + usage
        let c4 = tr
            .translate_chunk(
                &json!({
                    "id": "s1",
                    "created": 1700000000,
                    "model": "mistral-large-4-0",
                    "choices": [{
                        "index": 0,
                        "delta": {},
                        "finish_reason": "model_length"
                    }],
                    "usage": { "prompt_tokens": 10, "completion_tokens": 5 }
                })
                .to_string(),
            )
            .expect("c4");
        assert_eq!(c4.len(), 1);
        assert_eq!(c4[0].choices[0].finish_reason.as_deref(), Some("length"));
        assert_eq!(c4[0].usage.as_ref().map(|u| u.total_tokens), Some(15));
        assert!(tr.saw_finish_reason());
        assert!(tr.finalize().is_empty());
    }

    #[test]
    fn streams_tool_calls_with_deduped_and_restored_ids_and_usage() {
        let mut id_map = ToolCallIdMap::default();
        let norm = id_map.normalize_or_keep("call_long_id_999", true);
        let mut tr = StreamTranslator::new("mistral-large-4-0".into(), id_map);

        let c1 = tr
            .translate_chunk(
                &json!({
                    "id": "s2",
                    "created": 1700000000,
                    "choices": [{
                        "index": 0,
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": norm,
                                "function": { "name": "read", "arguments": "{\"path\":" }
                            }]
                        },
                        "finish_reason": null
                    }]
                })
                .to_string(),
            )
            .expect("c1");
        assert_eq!(c1.len(), 1);
        let tc1 = &c1[0].choices[0].delta.tool_calls.as_ref().expect("tcs")[0];
        assert_eq!(tc1.id.as_deref(), Some("call_long_id_999"));
        assert_eq!(tc1.call_type.as_deref(), Some("function"));
        assert_eq!(
            tc1.function.as_ref().and_then(|f| f.name.as_deref()),
            Some("read")
        );

        // Second chunk repeats ID and literal "null" on another chunk
        let c2 = tr
            .translate_chunk(
                &json!({
                    "id": "s2",
                    "created": 1700000000,
                    "choices": [{
                        "index": 0,
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": norm,
                                "function": { "name": "read", "arguments": "\"a.rs\"}" }
                            }]
                        },
                        "finish_reason": "stop"
                    }],
                    "usage": { "prompt_tokens": 20, "completion_tokens": 10, "total_tokens": 30 }
                })
                .to_string(),
            )
            .expect("c2");
        assert_eq!(c2.len(), 1);
        let tc2 = &c2[0].choices[0].delta.tool_calls.as_ref().expect("tcs")[0];
        assert!(tc2.id.is_none());
        assert!(tc2.call_type.is_none());
        assert!(tc2
            .function
            .as_ref()
            .and_then(|f| f.name.as_deref())
            .is_none());
        assert_eq!(
            tc2.function.as_ref().and_then(|f| f.arguments.as_deref()),
            Some("\"a.rs\"}")
        );
        // finish_reason aligned from "stop" -> "tool_calls"
        assert_eq!(
            c2[0].choices[0].finish_reason.as_deref(),
            Some("tool_calls")
        );
        assert_eq!(c2[0].usage.as_ref().map(|u| u.total_tokens), Some(30));
    }

    #[test]
    fn mistral_stream_error_uses_raw_status_or_bad_gateway() {
        let mut translator =
            StreamTranslator::new("mistral-large-4-0".into(), ToolCallIdMap::default());
        for (raw, status) in [(json!(429), 429), (Value::Null, 502), (json!(200), 502)] {
            let event =
                json!({"error": {"message": "temporarily unavailable", "raw_status_code": raw}});
            let err = translator.translate_chunk(&event.to_string()).unwrap_err();
            let (http, body, _) = err.to_http_parts();
            assert_eq!(http.as_u16(), status);
            assert_eq!(body.error.message, "temporarily unavailable");
        }
    }

    #[test]
    fn errors_on_finish_reason_error_and_inline_error_and_synthesizes_eof_finish() {
        let mut tr_err =
            StreamTranslator::new("mistral-large-4-0".into(), ToolCallIdMap::default());
        let err = tr_err
            .translate_chunk(
                &json!({
                    "id": "s3",
                    "choices": [{ "index": 0, "delta": {}, "finish_reason": "error" }]
                })
                .to_string(),
            )
            .expect_err("should fail on finish_reason=error");
        assert!(matches!(err, ProxyError::IncompleteStream(_)));

        let inline_err = tr_err
            .translate_chunk(r#"{"object":"error","message":"upstream overloaded"}"#)
            .expect_err("should fail on inline error");
        assert!(matches!(inline_err, ProxyError::IncompleteStream(_)));

        // Premature clean EOF synthesizes finish_reason
        let mut tr_eof =
            StreamTranslator::new("mistral-large-4-0".into(), ToolCallIdMap::default());
        tr_eof
            .translate_chunk(
                &json!({
                    "id": "s4",
                    "choices": [{ "index": 0, "delta": { "content": "partial" }, "finish_reason": null }]
                })
                .to_string(),
            )
            .expect("chunk");
        assert!(tr_eof.has_emitted_output());
        assert!(!tr_eof.saw_finish_reason());

        let final_chunks = tr_eof.finalize();
        assert_eq!(final_chunks.len(), 1);
        assert_eq!(
            final_chunks[0].choices[0].finish_reason.as_deref(),
            Some("stop")
        );
        assert!(tr_eof.saw_finish_reason());
        assert!(tr_eof.finalize().is_empty());
    }

    #[test]
    fn streams_null_tool_id_and_synthesizes_tool_calls_finish_on_eof() {
        let mut tr = StreamTranslator::new("mistral-large-4-0".into(), ToolCallIdMap::default());

        let c1 = tr
            .translate_chunk(
                &json!({
                    "id": "s5",
                    "choices": [{
                        "index": 0,
                        "delta": {
                            "tool_calls": [{
                                "id": "null",
                                "function": { "name": "bash", "arguments": "{\"cmd\":\"ls\"}" }
                            }]
                        },
                        "finish_reason": null
                    }]
                })
                .to_string(),
            )
            .expect("c1");
        let tc = &c1[0].choices[0].delta.tool_calls.as_ref().expect("tcs")[0];
        assert_eq!(tc.index, 0);
        assert_eq!(tc.id.as_deref(), Some("tool_call_0"));
        assert_eq!(tc.call_type.as_deref(), Some("function"));

        // Continuation chunk with literal "null" ID omits id and type
        let c2 = tr
            .translate_chunk(
                &json!({
                    "id": "s5",
                    "choices": [{
                        "index": 0,
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": "null",
                                "function": { "arguments": "" }
                            }]
                        },
                        "finish_reason": null
                    }]
                })
                .to_string(),
            )
            .expect("c2");
        let tc2 = &c2[0].choices[0].delta.tool_calls.as_ref().expect("tcs")[0];
        assert!(tc2.id.is_none());
        assert!(tc2.call_type.is_none());

        // Usage-only chunk with empty choices preserved, including token details
        let c3 = tr
            .translate_chunk(
                &json!({
                    "id": "s5",
                    "choices": [],
                    "usage": {
                        "prompt_tokens": 50,
                        "completion_tokens": 25,
                        "prompt_tokens_details": { "cached_tokens": 40 },
                        "completion_tokens_details": { "reasoning_tokens": 12 }
                    }
                })
                .to_string(),
            )
            .expect("c3");
        assert_eq!(c3.len(), 1);
        assert!(c3[0].choices.is_empty());
        let usage = c3[0].usage.as_ref().expect("usage");
        assert_eq!(usage.total_tokens, 75);
        assert_eq!(
            usage
                .prompt_tokens_details
                .as_ref()
                .and_then(|d| d.cached_tokens),
            Some(40)
        );
        assert_eq!(
            usage
                .completion_tokens_details
                .as_ref()
                .and_then(|d| d.reasoning_tokens),
            Some(12)
        );

        // Premature EOF after tool calls synthesizes finish_reason = "tool_calls"
        let fin = tr.finalize();
        assert_eq!(fin.len(), 1);
        assert_eq!(
            fin[0].choices[0].finish_reason.as_deref(),
            Some("tool_calls")
        );
    }

    #[test]
    fn stream_tool_call_id_dedup_requires_exact_match() {
        let mut tr = StreamTranslator::new("mistral-large-4-0".into(), ToolCallIdMap::default());
        let c1 = tr
            .translate_chunk(
                &json!({
                    "id": "s6",
                    "choices": [{
                        "index": 0,
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": "call_1",
                                "function": { "name": "read", "arguments": "{}" }
                            }]
                        },
                        "finish_reason": null
                    }]
                })
                .to_string(),
            )
            .expect("c1");
        assert_eq!(
            c1[0].choices[0].delta.tool_calls.as_ref().expect("tcs")[0]
                .id
                .as_deref(),
            Some("call_1")
        );

        // Exact repeat is deduplicated
        let c2 = tr
            .translate_chunk(
                &json!({
                    "id": "s6",
                    "choices": [{
                        "index": 0,
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": "call_1",
                                "function": { "arguments": " " }
                            }]
                        },
                        "finish_reason": null
                    }]
                })
                .to_string(),
            )
            .expect("c2");
        assert!(c2[0].choices[0].delta.tool_calls.as_ref().expect("tcs")[0]
            .id
            .is_none());

        // Distinct prefix-overlapping ID (`call_10`) is NOT falsely treated as duplicate
        let c3 = tr
            .translate_chunk(
                &json!({
                    "id": "s6",
                    "choices": [{
                        "index": 0,
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": "call_10",
                                "function": { "arguments": "{}" }
                            }]
                        },
                        "finish_reason": null
                    }]
                })
                .to_string(),
            )
            .expect("c3");
        assert_eq!(
            c3[0].choices[0].delta.tool_calls.as_ref().expect("tcs")[0]
                .id
                .as_deref(),
            Some("call_10")
        );
    }

    #[test]
    fn aggregate_chunks_folds_stream_into_one_message() {
        let chunks: Vec<OpenAiChatChunk> = serde_json::from_value(serde_json::json!([
            {"id":"c1","object":"chat.completion.chunk","created":7,"model":"m","choices":[{"index":0,"delta":{"role":"assistant","reasoning_content":"think "},"finish_reason":null}]},
            {"id":"c1","object":"chat.completion.chunk","created":7,"model":"m","choices":[{"index":0,"delta":{"content":"hi","tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"read","arguments":"{\"pa"}}]},"finish_reason":null}]},
            {"id":"c1","object":"chat.completion.chunk","created":7,"model":"m","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"th\":\"a\"}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}
        ]))
        .expect("chunks");

        let resp = aggregate_chunks(chunks, "fallback".to_owned());

        assert_eq!(resp.id, "c1");
        assert_eq!(resp.object, "chat.completion");
        assert_eq!(resp.model, "m");
        let choice = &resp.choices[0];
        assert_eq!(choice.message.content.as_deref(), Some("hi"));
        assert_eq!(choice.message.reasoning_content.as_deref(), Some("think "));
        assert_eq!(choice.finish_reason.as_deref(), Some("tool_calls"));
        let call = &choice.message.tool_calls.as_ref().expect("tool calls")[0];
        assert_eq!(call.id, "call_1");
        assert_eq!(call.function.name, "read");
        assert_eq!(call.function.arguments, "{\"path\":\"a\"}");
        assert_eq!(resp.usage.as_ref().map(|u| u.total_tokens), Some(5));
    }
}
