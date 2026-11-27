//! Tolerant Mistral response and SSE chunk parsers and content-chunk extractors.

use serde::Deserialize;
use serde_json::Value;

use super::openai::{
    OpenAiCompletionTokensDetails, OpenAiPromptTokensDetails, OpenAiUsage,
};

/// Mistral token usage payload (tolerant of missing totals and varied detail shapes).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct MistralUsage {
    #[serde(default)]
    pub prompt_tokens: Option<u64>,
    #[serde(default)]
    pub completion_tokens: Option<u64>,
    #[serde(default)]
    pub total_tokens: Option<u64>,
    #[serde(default)]
    pub cached_tokens: Option<u64>,
    #[serde(default)]
    pub reasoning_tokens: Option<u64>,
    #[serde(default)]
    pub prompt_tokens_details: Option<MistralPromptTokensDetails>,
    #[serde(default)]
    pub completion_tokens_details: Option<MistralCompletionTokensDetails>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct MistralPromptTokensDetails {
    #[serde(default)]
    pub cached_tokens: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct MistralCompletionTokensDetails {
    #[serde(default)]
    pub reasoning_tokens: Option<u64>,
}

impl MistralUsage {
    /// Normalize into OpenAI usage, filling `total_tokens` when omitted.
    pub fn into_openai_usage(self) -> OpenAiUsage {
        let prompt_tokens = self.prompt_tokens.unwrap_or(0);
        let completion_tokens = self.completion_tokens.unwrap_or(0);
        let total_tokens = self
            .total_tokens
            .unwrap_or_else(|| prompt_tokens.saturating_add(completion_tokens));

        let cached = self
            .prompt_tokens_details
            .and_then(|d| d.cached_tokens)
            .or(self.cached_tokens);
        let prompt_tokens_details = cached.map(|cached_tokens| OpenAiPromptTokensDetails {
            cached_tokens: Some(cached_tokens),
        });

        let reasoning = self
            .completion_tokens_details
            .and_then(|d| d.reasoning_tokens)
            .or(self.reasoning_tokens);
        let completion_tokens_details =
            reasoning.map(|reasoning_tokens| OpenAiCompletionTokensDetails {
                reasoning_tokens: Some(reasoning_tokens),
            });

        OpenAiUsage {
            prompt_tokens,
            completion_tokens,
            total_tokens,
            prompt_tokens_details,
            completion_tokens_details,
        }
    }
}

/// Mistral function payload inside a tool call (arguments may be a string or JSON object).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct MistralToolFunction {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub arguments: Option<Value>,
}

/// Mistral tool call (both non-streaming and streaming delta shapes).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct MistralToolCall {
    #[serde(default)]
    pub index: Option<u32>,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(rename = "type", default)]
    pub call_type: Option<String>,
    #[serde(default)]
    pub function: Option<MistralToolFunction>,
}

/// Mistral non-streaming assistant message.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct MistralMessage {
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub content: Option<Value>,
    #[serde(default)]
    pub tool_calls: Option<Vec<MistralToolCall>>,
}

/// Mistral non-streaming choice.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct MistralChoice {
    #[serde(default)]
    pub index: Option<u32>,
    #[serde(default)]
    pub message: Option<MistralMessage>,
    #[serde(default)]
    pub finish_reason: Option<String>,
}

/// Mistral non-streaming chat completion response.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct MistralChatResponse {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub object: Option<String>,
    #[serde(default)]
    pub created: Option<i64>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub choices: Vec<MistralChoice>,
    #[serde(default)]
    pub usage: Option<MistralUsage>,
}

/// Mistral SSE choice delta.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct MistralDelta {
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub content: Option<Value>,
    #[serde(default)]
    pub tool_calls: Option<Vec<MistralToolCall>>,
}

/// Mistral SSE choice wrapper.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct MistralStreamChoice {
    #[serde(default)]
    pub index: Option<u32>,
    #[serde(default)]
    pub delta: Option<MistralDelta>,
    #[serde(default)]
    pub finish_reason: Option<String>,
}

/// Mistral SSE chunk envelope.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct MistralStreamChunk {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub object: Option<String>,
    #[serde(default)]
    pub created: Option<i64>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub choices: Vec<MistralStreamChoice>,
    #[serde(default)]
    pub usage: Option<MistralUsage>,
}

/// Extract `(visible_text, reasoning_text)` from a Mistral `content` field.
///
/// Supports plain strings as well as structured chunk arrays containing `thinking` chunks
/// (with nested `[{"type": "text", "text": "..."}]` or string entries) and `text` chunks.
pub fn extract_mistral_content(content: Option<&Value>) -> (String, String) {
    let Some(val) = content else {
        return (String::new(), String::new());
    };

    match val {
        Value::String(s) => (s.clone(), String::new()),
        Value::Array(chunks) => {
            let mut text = String::new();
            let mut reasoning = String::new();

            for chunk in chunks {
                match chunk {
                    Value::String(s) => text.push_str(s),
                    Value::Object(obj) => {
                        let ctype = obj.get("type").and_then(Value::as_str).unwrap_or("");
                        if ctype.eq_ignore_ascii_case("thinking")
                            || ctype.eq_ignore_ascii_case("reasoning")
                        {
                            extract_thinking_payload(obj, &mut reasoning);
                        } else if let Some(t) = obj.get("text").and_then(Value::as_str) {
                            text.push_str(t);
                        }
                    }
                    _ => {}
                }
            }

            (text, reasoning)
        }
        _ => (String::new(), String::new()),
    }
}

fn extract_thinking_payload(obj: &serde_json::Map<String, Value>, out: &mut String) {
    if let Some(thinking) = obj.get("thinking") {
        match thinking {
            Value::String(s) => out.push_str(s),
            Value::Array(parts) => {
                for part in parts {
                    match part {
                        Value::String(s) => out.push_str(s),
                        Value::Object(p) => {
                            if let Some(t) = p.get("text").and_then(Value::as_str) {
                                out.push_str(t);
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    } else if let Some(t) = obj.get("text").and_then(Value::as_str) {
        out.push_str(t);
    }
}

/// Stringify tool call arguments for a non-streaming response (defaults to `"{}"` if absent).
pub fn stringify_non_streaming_arguments(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => "{}".to_owned(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => serde_json::to_string(other).unwrap_or_else(|_| "{}".to_owned()),
    }
}

/// Stringify tool call arguments for a streaming delta (`None` when absent/null).
pub fn stringify_streaming_arguments(val: Option<&Value>) -> Option<String> {
    match val {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(other) => serde_json::to_string(other).ok(),
    }
}
