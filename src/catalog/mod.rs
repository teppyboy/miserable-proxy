//! Mistral Vibe model catalog, known model profiles, and reasoning-effort rules.

/// Reasoning effort capability profile for a model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReasoningSupport {
    /// Supported non-off reasoning levels in ascending order (empty means NO_REASONING).
    pub levels: Vec<String>,
    /// Whether reasoning can be turned off (`reasoning_effort: "none"`).
    pub can_turn_off: bool,
}

/// Unified metadata for a Mistral Vibe model (from `/model-catalog`, `/v1/models`, or defaults).
#[derive(Debug, Clone)]
pub struct ModelInfo {
    /// Canonical model ID sent to Mistral API.
    pub id: String,
    /// Human-readable display label.
    pub display_name: String,
    /// Alternative IDs / legacy aliases that resolve to this model.
    pub aliases: Vec<String>,
    /// Optional model description.
    pub description: Option<String>,
    /// Publisher / owner (e.g. `mistral`, `zai`, `deepseek`).
    pub publisher: String,
    /// Whether Mistral Vibe recommends this model as default.
    pub recommended: bool,
    /// Maximum context window in tokens.
    pub context_window: u32,
    /// Recommended max output tokens for downstream clients like Pi.
    pub max_output_tokens: u32,
    /// Whether the model accepts image inputs.
    pub supports_vision: bool,
    /// Whether the model supports tool/function calling.
    pub supports_function_calling: bool,
    /// Optional default temperature from catalog.
    pub default_temperature: Option<f64>,
    /// Optional auto-compaction threshold from catalog.
    pub auto_compact_threshold: Option<u32>,
    /// Reasoning capability (`Some(levels=[])` = explicitly no reasoning; `None` = unknown).
    pub reasoning: Option<ReasoningSupport>,
    /// Input cost per million tokens (USD).
    pub input_price: f64,
    /// Output cost per million tokens (USD).
    pub output_price: f64,
    /// Cached input cost per million tokens (USD).
    pub cached_input_price: Option<f64>,
    /// Unix timestamp for OpenAI `created` field.
    pub created: i64,
}

impl ModelInfo {
    /// Whether this model supports reasoning effort.
    pub fn supports_reasoning(&self) -> bool {
        self.reasoning
            .as_ref()
            .is_some_and(|support| !support.levels.is_empty())
    }

    /// Whether this model is known to have NO reasoning support and rejects `reasoning_effort`.
    pub fn is_explicitly_no_reasoning(&self) -> bool {
        self.reasoning
            .as_ref()
            .is_some_and(|support| support.levels.is_empty())
    }

    /// Wire values accepted by `reasoning_effort` for this model (including `"none"` if `can_turn_off`).
    pub fn supported_reasoning_wire_values(&self) -> Vec<String> {
        let Some(support) = &self.reasoning else {
            return Vec::new();
        };
        if support.levels.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(support.levels.len() + usize::from(support.can_turn_off));
        if support.can_turn_off {
            out.push("none".to_owned());
        }
        out.extend(support.levels.iter().cloned());
        out
    }

    /// Default reasoning level matching Mistral Vibe (`"high"` if offered, else last level).
    pub fn default_reasoning_level(&self) -> Option<String> {
        let support = self.reasoning.as_ref()?;
        if support.levels.is_empty() {
            return None;
        }
        if support.levels.iter().any(|l| l == "high") {
            Some("high".to_owned())
        } else {
            support.levels.last().cloned()
        }
    }
}
