//! OpenAI Chat Completions & Models wire types.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::catalog::ModelInfo;

fn default_function_type() -> String {
    "function".to_owned()
}

/// Tolerant OpenAI Chat Completions request payload (unknown client/Pi fields are ignored).
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct OpenAiChatRequest {
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub messages: Vec<OpenAiMessage>,
    #[serde(default)]
    pub tools: Option<Vec<OpenAiTool>>,
    #[serde(default)]
    pub tool_choice: Option<Value>,
    #[serde(default)]
    pub parallel_tool_calls: Option<bool>,
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub top_p: Option<f64>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub max_completion_tokens: Option<u32>,
    #[serde(default)]
    pub stream: Option<bool>,
    #[serde(default)]
    pub stream_options: Option<Value>,
    #[serde(default)]
    pub stop: Option<Value>,
    #[serde(default)]
    pub seed: Option<i64>,
    #[serde(default)]
    pub frequency_penalty: Option<f64>,
    #[serde(default)]
    pub presence_penalty: Option<f64>,
    #[serde(default)]
    pub response_format: Option<Value>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub n: Option<u32>,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub prompt_cache_key: Option<String>,
    #[serde(default)]
    pub store: Option<bool>,
}

/// Incoming OpenAI chat message (supports text, multimodal parts, tool calls, and reasoning fields).
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct OpenAiMessage {
    pub role: String,
    #[serde(default)]
    pub content: Option<Value>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub tool_calls: Option<Vec<OpenAiToolCall>>,
    #[serde(default)]
    pub tool_call_id: Option<String>,
    #[serde(default)]
    pub reasoning_content: Option<String>,
    #[serde(default)]
    pub reasoning: Option<String>,
    #[serde(default)]
    pub reasoning_text: Option<String>,
}

/// OpenAI tool declaration.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct OpenAiTool {
    #[serde(rename = "type", default = "default_function_type")]
    pub tool_type: String,
    pub function: OpenAiToolFunction,
}

/// OpenAI function schema within a tool declaration.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct OpenAiToolFunction {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub parameters: Option<Value>,
    #[serde(default)]
    pub strict: Option<bool>,
}

/// OpenAI assistant tool call in request history.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct OpenAiToolCall {
    #[serde(default)]
    pub id: String,
    #[serde(rename = "type", default = "default_function_type")]
    pub call_type: String,
    pub function: OpenAiToolCallFunction,
}

/// Function name and arguments inside an incoming tool call.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct OpenAiToolCallFunction {
    pub name: String,
    #[serde(default)]
    pub arguments: Value,
}

/// OpenAI non-streaming chat completion response.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OpenAiChatResponse {
    pub id: String,
    pub object: String,
    pub created: i64,
    pub model: String,
    pub choices: Vec<OpenAiChoice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<OpenAiUsage>,
}

/// Single choice in a non-streaming OpenAI chat completion response.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OpenAiChoice {
    pub index: u32,
    pub message: OpenAiResponseMessage,
    pub finish_reason: Option<String>,
}

/// Assistant message in a non-streaming OpenAI chat completion response.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OpenAiResponseMessage {
    pub role: String,
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<OpenAiResponseToolCall>>,
}

/// Tool call in a non-streaming OpenAI chat completion response.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OpenAiResponseToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub call_type: String,
    pub function: OpenAiResponseToolFunction,
}

/// Function call payload in a non-streaming OpenAI tool call.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OpenAiResponseToolFunction {
    pub name: String,
    pub arguments: String,
}

/// OpenAI streaming SSE chat completion chunk.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OpenAiChatChunk {
    pub id: String,
    pub object: String,
    pub created: i64,
    pub model: String,
    pub choices: Vec<OpenAiChunkChoice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<OpenAiUsage>,
}

/// Choice delta in a streaming OpenAI chat completion chunk.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OpenAiChunkChoice {
    pub index: u32,
    pub delta: OpenAiChunkDelta,
    pub finish_reason: Option<String>,
}

/// Incremental delta fields in a streaming OpenAI chat completion chunk.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct OpenAiChunkDelta {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<OpenAiChunkToolCall>>,
}

/// Incremental tool call delta in a streaming OpenAI chunk.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OpenAiChunkToolCall {
    pub index: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub call_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub function: Option<OpenAiChunkToolFunction>,
}

/// Incremental function call delta in a streaming OpenAI tool call.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OpenAiChunkToolFunction {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arguments: Option<String>,
}

/// OpenAI token usage report.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct OpenAiUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_tokens_details: Option<OpenAiPromptTokensDetails>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completion_tokens_details: Option<OpenAiCompletionTokensDetails>,
}

/// Prompt token breakdown (e.g. cached tokens).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct OpenAiPromptTokensDetails {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_tokens: Option<u64>,
}

/// Completion token breakdown (e.g. reasoning tokens).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct OpenAiCompletionTokensDetails {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
}

/// OpenAI `/v1/models` list response.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OpenAiModelList {
    pub object: String,
    pub data: Vec<OpenAiModelObject>,
}

/// Capabilities metadata exposed on each `/v1/models` item for discovery clients.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OpenAiModelCapabilities {
    pub reasoning: bool,
    pub vision: bool,
    pub function_calling: bool,
}

/// Token pricing metadata (USD per 1M tokens) exposed on each `/v1/models` item.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OpenAiModelCost {
    pub input: f64,
    pub output: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<f64>,
}

/// OpenAI `/v1/models` object enriched for OpenAI SDKs and `pi-openai-model-discovery`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OpenAiModelObject {
    pub id: String,
    pub object: String,
    pub created: i64,
    pub owned_by: String,
    pub name: String,
    pub display_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub context_window: u32,
    pub context_length: u32,
    pub max_output_tokens: u32,
    pub input_modalities: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_modalities: Option<Vec<String>>,
    pub supported_reasoning_levels: Vec<String>,
    pub capabilities: OpenAiModelCapabilities,
    pub cost: OpenAiModelCost,
    pub aliases: Vec<String>,
}

/// Convert a catalog `ModelInfo` into an enriched OpenAI model object.
pub fn model_info_to_openai(info: &ModelInfo) -> OpenAiModelObject {
    let mut input_modalities = vec!["text".to_owned()];
    if info.supports_vision {
        input_modalities.push("image".to_owned());
    }

    OpenAiModelObject {
        id: info.id.clone(),
        object: "model".to_owned(),
        created: info.created,
        owned_by: info.publisher.clone(),
        name: info.display_name.clone(),
        display_name: info.display_name.clone(),
        description: info.description.clone(),
        context_window: info.context_window,
        context_length: info.context_window,
        max_output_tokens: info.max_output_tokens,
        input_modalities,
        output_modalities: info.output_modalities.clone(),
        supported_reasoning_levels: info.supported_reasoning_wire_values(),
        capabilities: OpenAiModelCapabilities {
            reasoning: info.supports_reasoning(),
            vision: info.supports_vision,
            function_calling: info.supports_function_calling,
        },
        cost: OpenAiModelCost {
            input: info.input_price,
            output: info.output_price,
            cache_read: info.cached_input_price,
        },
        aliases: info.aliases.clone(),
    }
}

/// Convert a slice of `ModelInfo` into an OpenAI `/v1/models` list envelope.
pub fn models_to_openai_list(models: &[ModelInfo]) -> OpenAiModelList {
    OpenAiModelList {
        object: "list".to_owned(),
        data: models.iter().map(model_info_to_openai).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::known_models::builtin_default_models;

    #[test]
    fn converts_model_info_to_enriched_openai_object() {
        let models = builtin_default_models();
        let list = models_to_openai_list(&models);
        assert_eq!(list.object, "list");
        assert_eq!(list.data.len(), models.len());

        let large = list
            .data
            .iter()
            .find(|m| m.id == "mistral-large-4-0")
            .expect("large 4");
        assert_eq!(large.object, "model");
        assert_eq!(large.owned_by, "mistral");
        assert_eq!(large.display_name, "Mistral Large 4");
        assert_eq!(large.context_window, 1_048_576);
        assert_eq!(large.context_length, 1_048_576);
        assert_eq!(large.max_output_tokens, 65_536);
        assert_eq!(large.input_modalities, vec!["text", "image"]);
        assert_eq!(
            large.supported_reasoning_levels,
            vec!["low", "medium", "high"]
        );
        assert!(large.capabilities.reasoning);
        assert!(large.capabilities.vision);
        assert!(large.capabilities.function_calling);
        assert_eq!(large.cost.cache_read, Some(0.07));

        let codestral = list
            .data
            .iter()
            .find(|m| m.id == "codestral-latest")
            .expect("codestral");
        assert_eq!(codestral.input_modalities, vec!["text"]);
        assert!(codestral.supported_reasoning_levels.is_empty());
        assert!(!codestral.capabilities.reasoning);
        assert!(!codestral.capabilities.vision);
        assert_eq!(large.output_modalities, Some(vec!["text".to_owned()]));
        assert_eq!(codestral.output_modalities, Some(vec!["text".to_owned()]));
    }

    #[test]
    fn output_modalities_omitted_when_unknown() {
        let mut info = builtin_default_models().remove(0);
        info.output_modalities = None;
        let v = serde_json::to_value(model_info_to_openai(&info)).unwrap();
        assert!(v.get("output_modalities").is_none());
        assert!(v.get("input_modalities").is_some());

        info.output_modalities = Some(vec!["text".to_owned()]);
        let v = serde_json::to_value(model_info_to_openai(&info)).unwrap();
        assert_eq!(v["output_modalities"], serde_json::json!(["text"]));
    }
}
