//! Mistral Vibe reasoning-effort fitting and input-replay rules.

use super::ModelInfo;

/// Standard ascending reasoning effort levels recognized by Mistral Vibe.
pub const STANDARD_REASONING_ORDER: &[&str] = &["low", "medium", "high", "xhigh", "max"];

fn standard_rank(level: &str) -> Option<usize> {
    STANDARD_REASONING_ORDER
        .iter()
        .position(|&candidate| candidate.eq_ignore_ascii_case(level))
}

/// Fit a requested OpenAI/Pi `reasoning_effort` value to the exact wire value accepted by Mistral.
///
/// Returns `None` when the `reasoning_effort` field must be omitted from the upstream request.
pub fn resolve_mistral_reasoning_effort(
    model: Option<&ModelInfo>,
    requested: Option<&str>,
) -> Option<String> {
    let raw = requested.map(str::trim).filter(|s| !s.is_empty())?;
    let lowered = raw.to_ascii_lowercase();
    let is_off = matches!(lowered.as_str(), "none" | "off");
    let normalized = if lowered == "minimal" {
        "low"
    } else {
        lowered.as_str()
    };

    if let Some(support) = model.and_then(|m| m.reasoning.as_ref()) {
        // Explicitly NO_REASONING: Mistral returns HTTP 400 if reasoning_effort is sent.
        if support.levels.is_empty() {
            return None;
        }

        if is_off {
            return if support.can_turn_off {
                Some("none".to_owned())
            } else {
                support.levels.first().cloned()
            };
        }

        if let Some(exact) = support
            .levels
            .iter()
            .find(|lvl| lvl.eq_ignore_ascii_case(normalized))
        {
            return Some(exact.clone());
        }

        if let Some(req_rank) = standard_rank(normalized) {
            let best_lower_or_eq = support
                .levels
                .iter()
                .filter_map(|lvl| standard_rank(lvl).map(|r| (r, lvl)))
                .filter(|(r, _)| *r <= req_rank)
                .max_by_key(|(r, _)| *r)
                .map(|(_, lvl)| lvl.clone());

            return best_lower_or_eq.or_else(|| support.levels.first().cloned());
        }

        // Custom non-standard word: pass through verbatim.
        return Some(raw.to_owned());
    }

    // Model reasoning capability is unknown: never send "none".
    if is_off {
        None
    } else if standard_rank(normalized).is_some() {
        Some(normalized.to_owned())
    } else {
        Some(raw.to_owned())
    }
}

/// Whether the upstream model accepts reasoning/thinking blocks replayed in assistant history.
pub fn takes_reasoning_input(
    model: Option<&ModelInfo>,
    sent_reasoning_effort: Option<&str>,
) -> bool {
    if let Some(support) = model.and_then(|m| m.reasoning.as_ref()) {
        !support.levels.is_empty()
    } else {
        sent_reasoning_effort.is_some_and(|e| !e.eq_ignore_ascii_case("none"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::known_models::find_known_model;

    #[test]
    fn fits_mistral_large_4_0() {
        let model = find_known_model("mistral-large-4-0");
        let m = model.as_ref();

        assert_eq!(resolve_mistral_reasoning_effort(m, None), None);
        assert_eq!(resolve_mistral_reasoning_effort(m, Some("   ")), None);
        assert_eq!(
            resolve_mistral_reasoning_effort(m, Some("off")).as_deref(),
            Some("low")
        );
        assert_eq!(
            resolve_mistral_reasoning_effort(m, Some("none")).as_deref(),
            Some("low")
        );
        assert_eq!(
            resolve_mistral_reasoning_effort(m, Some("minimal")).as_deref(),
            Some("low")
        );
        assert_eq!(
            resolve_mistral_reasoning_effort(m, Some("low")).as_deref(),
            Some("low")
        );
        assert_eq!(
            resolve_mistral_reasoning_effort(m, Some("medium")).as_deref(),
            Some("medium")
        );
        assert_eq!(
            resolve_mistral_reasoning_effort(m, Some("high")).as_deref(),
            Some("high")
        );
        assert_eq!(
            resolve_mistral_reasoning_effort(m, Some("xhigh")).as_deref(),
            Some("high")
        );
        assert_eq!(
            resolve_mistral_reasoning_effort(m, Some("max")).as_deref(),
            Some("high")
        );
        assert_eq!(
            resolve_mistral_reasoning_effort(m, Some("custom_budget")).as_deref(),
            Some("custom_budget")
        );
        assert!(takes_reasoning_input(m, None));
    }

    #[test]
    fn fits_mistral_medium_latest() {
        let model = find_known_model("mistral-medium-latest");
        let m = model.as_ref();

        assert_eq!(
            resolve_mistral_reasoning_effort(m, Some("off")).as_deref(),
            Some("none")
        );
        assert_eq!(
            resolve_mistral_reasoning_effort(m, Some("none")).as_deref(),
            Some("none")
        );
        assert_eq!(
            resolve_mistral_reasoning_effort(m, Some("low")).as_deref(),
            Some("high")
        );
        assert_eq!(
            resolve_mistral_reasoning_effort(m, Some("medium")).as_deref(),
            Some("high")
        );
        assert_eq!(
            resolve_mistral_reasoning_effort(m, Some("high")).as_deref(),
            Some("high")
        );
        assert_eq!(
            resolve_mistral_reasoning_effort(m, Some("max")).as_deref(),
            Some("high")
        );
        assert!(takes_reasoning_input(m, Some("none")));
    }

    #[test]
    fn omits_for_non_reasoning_models() {
        for id in [
            "mistral-large-2512",
            "mistral-vibe-cli-fast",
            "codestral-latest",
        ] {
            let model = find_known_model(id);
            let m = model.as_ref();
            assert_eq!(resolve_mistral_reasoning_effort(m, Some("high")), None);
            assert_eq!(resolve_mistral_reasoning_effort(m, Some("none")), None);
            assert_eq!(resolve_mistral_reasoning_effort(m, Some("off")), None);
            assert!(!takes_reasoning_input(m, Some("high")));
            assert!(!takes_reasoning_input(m, None));
        }
    }

    #[test]
    fn fits_zai_glm_5_3_and_deepseek_v4_1() {
        let glm = find_known_model("zai-glm-5-3");
        assert_eq!(
            resolve_mistral_reasoning_effort(glm.as_ref(), Some("max")).as_deref(),
            Some("max")
        );
        assert_eq!(
            resolve_mistral_reasoning_effort(glm.as_ref(), Some("off")).as_deref(),
            Some("low")
        );
        assert_eq!(
            resolve_mistral_reasoning_effort(glm.as_ref(), Some("medium")).as_deref(),
            Some("low")
        );
        assert_eq!(
            resolve_mistral_reasoning_effort(glm.as_ref(), Some("xhigh")).as_deref(),
            Some("high")
        );

        let glm_flash_eu = find_known_model("mistral/zai-glm-5-3-flash-eu").unwrap();
        assert_eq!(glm_flash_eu.id, "zai-glm-5-3-flash-eu");
        assert_eq!(glm_flash_eu.context_window, 1_048_576);
        assert!(glm_flash_eu.supports_vision);
        assert_eq!(
            resolve_mistral_reasoning_effort(Some(&glm_flash_eu), Some("off")).as_deref(),
            Some("low")
        );

        let ds = find_known_model("deepseek-v4-1-flash-1017");
        assert_eq!(
            resolve_mistral_reasoning_effort(ds.as_ref(), Some("xhigh")).as_deref(),
            Some("xhigh")
        );
        assert_eq!(
            resolve_mistral_reasoning_effort(ds.as_ref(), Some("off")).as_deref(),
            Some("none")
        );
        assert_eq!(
            resolve_mistral_reasoning_effort(ds.as_ref(), Some("medium")).as_deref(),
            Some("low")
        );
        assert_eq!(
            resolve_mistral_reasoning_effort(ds.as_ref(), Some("max")).as_deref(),
            Some("max")
        );
    }

    #[test]
    fn handles_unknown_model_conservatively() {
        assert_eq!(resolve_mistral_reasoning_effort(None, Some("off")), None);
        assert_eq!(resolve_mistral_reasoning_effort(None, Some("none")), None);
        assert_eq!(
            resolve_mistral_reasoning_effort(None, Some("minimal")).as_deref(),
            Some("low")
        );
        assert_eq!(
            resolve_mistral_reasoning_effort(None, Some("HIGH")).as_deref(),
            Some("high")
        );
        assert!(!takes_reasoning_input(None, None));
        assert!(!takes_reasoning_input(None, Some("none")));
        assert!(takes_reasoning_input(None, Some("high")));
    }
}
