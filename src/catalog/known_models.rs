//! Built-in default and known Mistral Vibe model profiles.

use super::{ModelInfo, ReasoningSupport};

/// Default Unix timestamp used for built-in model entries when live metadata is unavailable.
pub const DEFAULT_MODEL_CREATED: i64 = 1_743_465_600;

fn s(val: &str) -> String {
    val.to_owned()
}

fn sv(vals: &[&str]) -> Vec<String> {
    vals.iter().map(|v| (*v).to_owned()).collect()
}

fn no_reasoning() -> Option<ReasoningSupport> {
    Some(ReasoningSupport {
        levels: Vec::new(),
        can_turn_off: false,
    })
}

/// Built-in default & known Mistral Vibe models matching Mistral Vibe's schema and live catalog.
pub fn builtin_default_models() -> Vec<ModelInfo> {
    vec![
        ModelInfo {
            id: s("mistral-large-4-0"),
            display_name: s("Mistral Large 4"),
            aliases: sv(&[
                "mistral-large-4",
                "mistral-large-4-0-3",
                "mistral-large-latest",
            ]),
            description: Some(s("Mistral Large 4 flagship reasoning and coding model")),
            publisher: s("mistral"),
            recommended: true,
            context_window: 1_048_576,
            max_output_tokens: 65_536,
            supports_vision: true,
            supports_function_calling: true,
            default_temperature: Some(1.0),
            auto_compact_threshold: Some(400_000),
            reasoning: Some(ReasoningSupport {
                levels: sv(&["low", "medium", "high"]),
                can_turn_off: false,
            }),
            input_price: 0.7,
            output_price: 2.1,
            cached_input_price: Some(0.07),
            created: DEFAULT_MODEL_CREATED,
        },
        ModelInfo {
            id: s("mistral-medium-latest"),
            display_name: s("Mistral Medium 3.5"),
            aliases: sv(&[
                "mistral-medium",
                "mistral-medium-3.5",
                "mistral-medium-3-5",
                "mistral-medium-2604",
                "mistral-vibe-cli-latest",
                "mistral-vibe-cli-with-tools",
                "magistral-medium-latest",
            ]),
            description: Some(s("Mistral Medium 3.5 balanced coding and reasoning model")),
            publisher: s("mistral"),
            recommended: false,
            context_window: 262_144,
            max_output_tokens: 32_768,
            supports_vision: true,
            supports_function_calling: true,
            default_temperature: Some(1.0),
            auto_compact_threshold: None,
            reasoning: Some(ReasoningSupport {
                levels: sv(&["high"]),
                can_turn_off: true,
            }),
            input_price: 1.5,
            output_price: 7.5,
            cached_input_price: Some(0.15),
            created: DEFAULT_MODEL_CREATED,
        },
        ModelInfo {
            id: s("zai-glm-5-3"),
            display_name: s("GLM 5.3 (Mistral Hosted)"),
            aliases: sv(&["glm-5-3", "zai-glm-5", "zai-glm-latest"]),
            description: Some(s("Z.ai GLM 5.3 hosted on Mistral")),
            publisher: s("zai"),
            recommended: false,
            context_window: 1_048_576,
            max_output_tokens: 65_536,
            supports_vision: false,
            supports_function_calling: true,
            default_temperature: Some(1.0),
            auto_compact_threshold: Some(400_000),
            reasoning: Some(ReasoningSupport {
                levels: sv(&["low", "high", "max"]),
                can_turn_off: false,
            }),
            input_price: 0.0,
            output_price: 0.0,
            cached_input_price: None,
            created: DEFAULT_MODEL_CREATED,
        },
        ModelInfo {
            id: s("zai-glm-5-3-flash"),
            display_name: s("GLM 5.3 Flash (Mistral Hosted)"),
            aliases: Vec::new(),
            description: Some(s("Z.ai GLM 5.3 Flash hosted on Mistral")),
            publisher: s("zai"),
            recommended: false,
            context_window: 1_048_576,
            max_output_tokens: 65_536,
            supports_vision: true,
            supports_function_calling: true,
            default_temperature: Some(1.0),
            auto_compact_threshold: None,
            reasoning: Some(ReasoningSupport {
                levels: sv(&["low", "high", "max"]),
                can_turn_off: false,
            }),
            input_price: 0.0,
            output_price: 0.0,
            cached_input_price: None,
            created: DEFAULT_MODEL_CREATED,
        },
        ModelInfo {
            id: s("deepseek-v4-1-flash-1017"),
            display_name: s("DeepSeek V4.1 Flash (Mistral Hosted)"),
            aliases: Vec::new(),
            description: Some(s("DeepSeek V4.1 Flash hosted on Mistral")),
            publisher: s("deepseek"),
            recommended: false,
            context_window: 1_048_576,
            max_output_tokens: 65_536,
            supports_vision: true,
            supports_function_calling: true,
            default_temperature: Some(1.0),
            auto_compact_threshold: None,
            reasoning: Some(ReasoningSupport {
                levels: sv(&["low", "high", "xhigh", "max"]),
                can_turn_off: true,
            }),
            input_price: 0.0,
            output_price: 0.0,
            cached_input_price: None,
            created: DEFAULT_MODEL_CREATED,
        },
        ModelInfo {
            id: s("mistral-large-2512"),
            display_name: s("Mistral Large 2512"),
            aliases: Vec::new(),
            description: Some(s("Mistral Large 2512 non-reasoning model")),
            publisher: s("mistral"),
            recommended: false,
            context_window: 262_144,
            max_output_tokens: 32_768,
            supports_vision: true,
            supports_function_calling: true,
            default_temperature: None,
            auto_compact_threshold: None,
            reasoning: no_reasoning(),
            input_price: 0.0,
            output_price: 0.0,
            cached_input_price: None,
            created: DEFAULT_MODEL_CREATED,
        },
        ModelInfo {
            id: s("mistral-vibe-cli-fast"),
            display_name: s("Mistral Vibe Fast"),
            aliases: sv(&["mistral-small", "mistral-small-latest"]),
            description: Some(s("Fast Mistral Vibe model without reasoning effort")),
            publisher: s("mistral"),
            recommended: false,
            context_window: 262_144,
            max_output_tokens: 32_768,
            supports_vision: true,
            supports_function_calling: true,
            default_temperature: None,
            auto_compact_threshold: None,
            reasoning: no_reasoning(),
            input_price: 0.0,
            output_price: 0.0,
            cached_input_price: None,
            created: DEFAULT_MODEL_CREATED,
        },
        ModelInfo {
            id: s("codestral-latest"),
            display_name: s("Codestral Latest"),
            aliases: sv(&["codestral-2508"]),
            description: Some(s("Codestral code generation model")),
            publisher: s("mistral"),
            recommended: false,
            context_window: 256_000,
            max_output_tokens: 32_768,
            supports_vision: false,
            supports_function_calling: true,
            default_temperature: None,
            auto_compact_threshold: None,
            reasoning: no_reasoning(),
            input_price: 0.0,
            output_price: 0.0,
            cached_input_price: None,
            created: DEFAULT_MODEL_CREATED,
        },
    ]
}

/// Case-insensitive lookup against built-in model IDs and aliases.
///
/// Also matches the last path segment after `/` when a provider prefix is supplied
/// (e.g. `mistral/mistral-large-4-0`).
pub fn find_known_model(model_id: &str) -> Option<ModelInfo> {
    let trimmed = model_id.trim();
    if trimmed.is_empty() {
        return None;
    }

    let stripped = trimmed
        .rsplit('/')
        .next()
        .map(str::trim)
        .filter(|seg| !seg.is_empty() && *seg != trimmed);

    let models = builtin_default_models();

    // The EU deployment shares model capabilities, not an upstream model ID.
    if stripped
        .unwrap_or(trimmed)
        .eq_ignore_ascii_case("zai-glm-5-3-flash-eu")
    {
        let mut profile = models.into_iter().find(|m| m.id == "zai-glm-5-3-flash")?;
        profile.id = s("zai-glm-5-3-flash-eu");
        return Some(profile);
    }

    // Canonical ID matches take precedence over alias matches.
    if let Some(m) = models.iter().find(|m| {
        m.id.eq_ignore_ascii_case(trimmed)
            || stripped.is_some_and(|seg| m.id.eq_ignore_ascii_case(seg))
    }) {
        return Some(m.clone());
    }

    models.into_iter().find(|m| {
        m.aliases.iter().any(|alias| {
            alias.eq_ignore_ascii_case(trimmed)
                || stripped.is_some_and(|seg| alias.eq_ignore_ascii_case(seg))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_by_id_alias_case_and_provider_prefix() {
        let m = find_known_model("MISTRAL-LARGE-4-0").expect("should find canonical");
        assert_eq!(m.id, "mistral-large-4-0");
        assert!(m.recommended);

        let m2 = find_known_model("mistral/mistral-large-latest").expect("should find prefixed");
        assert_eq!(m2.id, "mistral-large-4-0");

        let m3 = find_known_model("magistral-medium-latest").expect("should find medium alias");
        assert_eq!(m3.id, "mistral-medium-latest");

        let m4 = find_known_model("zai/glm-5-3").expect("should find zai alias");
        assert_eq!(m4.id, "zai-glm-5-3");

        assert!(find_known_model("").is_none());
        assert!(find_known_model("nonexistent-model").is_none());
    }
}
