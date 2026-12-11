//! Pi Coding Agent `models.json` generator and safe atomic merger
//! (compatible with Pi v1.7.0 and `pi-openai-model-discovery`).

use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::catalog::{ModelInfo, ReasoningSupport};
use crate::error::ProxyError;

/// Options controlling how a Pi provider entry is generated.
#[derive(Clone)]
pub struct PiProviderOptions {
    /// Provider key inside `models.json`'s `"providers"` map (e.g. `"mistral-vibe"`).
    pub provider_name: String,
    /// Base URL of the local `miserable-proxy` OpenAI-compatible endpoint (e.g. `"http://127.0.0.1:8787/v1"`).
    pub base_url: String,
    /// API key value (or env-var reference) stored in Pi's provider config.
    pub api_key: String,
    /// When true, emit minimal provider metadata for `pi-openai-model-discovery`.
    pub dynamic_discovery: bool,
}

impl fmt::Debug for PiProviderOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PiProviderOptions")
            .field("provider_name", &self.provider_name)
            .field("base_url", &self.base_url)
            .field("api_key", &"[REDACTED]")
            .field("dynamic_discovery", &self.dynamic_discovery)
            .finish()
    }
}

/// Build the JSON value for a single Pi provider entry under `"providers"`.
pub fn build_pi_provider_json(opts: &PiProviderOptions, models: &[ModelInfo]) -> Value {
    let base_url = opts.base_url.trim_end_matches('/');

    if opts.dynamic_discovery {
        return json!({
            "baseUrl": base_url,
            "api": "openai-completions",
            "apiKey": opts.api_key,
        });
    }

    let model_entries: Vec<Value> = models.iter().map(build_pi_model_json).collect();

    json!({
        "baseUrl": base_url,
        "api": "openai-completions",
        "apiKey": opts.api_key,
        "compat": {
            "supportsStore": false,
            "supportsDeveloperRole": false,
            "supportsReasoningEffort": true,
            "supportsUsageInStreaming": true,
            "maxTokensField": "max_tokens",
            "requiresToolResultName": true,
            "supportsStrictMode": false,
            "sendSessionAffinityHeaders": true
        },
        "models": model_entries,
    })
}

/// Wrap `build_pi_provider_json` into a complete `models.json` document:
/// `{"providers": { <provider_name>: ... }}`.
pub fn build_pi_models_file_json(opts: &PiProviderOptions, models: &[ModelInfo]) -> Value {
    let mut providers = Map::new();
    providers.insert(
        opts.provider_name.clone(),
        build_pi_provider_json(opts, models),
    );
    Value::Object(Map::from_iter([(
        "providers".to_owned(),
        Value::Object(providers),
    )]))
}

/// Read an existing Pi `models.json` (if present, tolerating `//` and `/* */` comments),
/// preserve all sibling providers and top-level fields untouched, upsert
/// `providers[opts.provider_name]`, and write pretty-printed JSON atomically.
pub fn merge_into_pi_models_file(
    path: &Path,
    opts: &PiProviderOptions,
    models: &[ModelInfo],
) -> Result<(), ProxyError> {
    let mut root_obj = if path.exists() {
        let raw = std::fs::read_to_string(path).map_err(|err| {
            ProxyError::Config(format!(
                "failed to read existing Pi models file `{}`: {err}",
                path.display()
            ))
        })?;
        let cleaned = strip_json_comments(&raw);
        let parsed: Value = serde_json::from_str(&cleaned).map_err(|err| {
            ProxyError::Config(format!(
                "failed to parse existing Pi models file `{}` as JSON: {err}",
                path.display()
            ))
        })?;
        match parsed {
            Value::Object(map) => map,
            _ => {
                return Err(ProxyError::Config(format!(
                    "existing Pi models file `{}` must have a JSON object root",
                    path.display()
                )));
            }
        }
    } else {
        Map::new()
    };

    let providers_val = root_obj
        .entry("providers".to_owned())
        .or_insert_with(|| Value::Object(Map::new()));

    let Some(providers_map) = providers_val.as_object_mut() else {
        return Err(ProxyError::Config(format!(
            "existing Pi models file `{}` has a non-object `providers` field",
            path.display()
        )));
    };

    providers_map.insert(
        opts.provider_name.clone(),
        build_pi_provider_json(opts, models),
    );

    let mut rendered = serde_json::to_string_pretty(&Value::Object(root_obj))
        .map_err(|err| ProxyError::Config(format!("failed to serialize Pi models JSON: {err}")))?;
    rendered.push('\n');

    write_file_atomically(path, rendered.as_bytes())
}

/// Resolve Pi's default `models.json` path: `$PI_CODING_AGENT_DIR/models.json`
/// or `~/.pi/agent/models.json`.
pub fn default_pi_models_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("PI_CODING_AGENT_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir).join("models.json");
    }
    crate::config::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".pi")
        .join("agent")
        .join("models.json")
}

fn build_pi_model_json(model: &ModelInfo) -> Value {
    let input = if model.supports_vision {
        json!(["text", "image"])
    } else {
        json!(["text"])
    };

    let mut obj = Map::new();
    obj.insert("id".to_owned(), json!(model.id));
    obj.insert("name".to_owned(), json!(model.display_name));
    obj.insert("reasoning".to_owned(), json!(model.supports_reasoning()));

    if let Some(support) = &model.reasoning {
        if !support.levels.is_empty() {
            obj.insert(
                "thinkingLevelMap".to_owned(),
                build_thinking_level_map(support),
            );
        }
    }

    obj.insert("input".to_owned(), input);
    if model.supports_vision {
        obj.insert(
            "inputLimits".to_owned(),
            json!({ "images": { "maxPerRequest": 8 } }),
        );
    }
    obj.insert("contextWindow".to_owned(), json!(model.context_window));
    obj.insert("maxTokens".to_owned(), json!(model.max_output_tokens));
    obj.insert(
        "cost".to_owned(),
        json!({
            "input": model.input_price,
            "output": model.output_price,
            "cacheRead": model.cached_input_price.unwrap_or(0.0),
            "cacheWrite": 0,
        }),
    );

    Value::Object(obj)
}

/// Build Pi's `thinkingLevelMap` for a reasoning-capable model.
///
/// Maps Pi's 7 levels (`off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`) to
/// Mistral wire `reasoning_effort` values, emitting `null` for unsupported levels so Pi
/// hides them.
fn build_thinking_level_map(support: &ReasoningSupport) -> Value {
    const PI_LEVELS: [&str; 6] = ["minimal", "low", "medium", "high", "xhigh", "max"];

    let mut map = Map::new();
    let off_val = if support.can_turn_off {
        Value::String("none".to_owned())
    } else {
        Value::Null
    };
    map.insert("off".to_owned(), off_val);

    let mut matched_any = false;
    for level in PI_LEVELS {
        if support.levels.iter().any(|l| l.eq_ignore_ascii_case(level)) {
            map.insert(level.to_owned(), Value::String(level.to_owned()));
            matched_any = true;
        } else {
            map.insert(level.to_owned(), Value::Null);
        }
    }

    // Fallback if a catalog model advertises only a non-standard reasoning level name.
    if !matched_any {
        if let Some(fallback) = support.levels.last() {
            map.insert("high".to_owned(), Value::String(fallback.clone()));
        }
    }

    Value::Object(map)
}

/// Strip `//` line comments and `/* ... */` block comments outside of JSON strings.
fn strip_json_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;

    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }

        if c == '"' {
            in_string = true;
            out.push(c);
            continue;
        }

        if c == '/' {
            match chars.peek() {
                Some('/') => {
                    chars.next();
                    for nc in chars.by_ref() {
                        if nc == '\n' {
                            out.push('\n');
                            break;
                        }
                    }
                    continue;
                }
                Some('*') => {
                    chars.next();
                    let mut prev = '\0';
                    for nc in chars.by_ref() {
                        if nc == '\n' {
                            out.push('\n');
                        }
                        if prev == '*' && nc == '/' {
                            break;
                        }
                        prev = nc;
                    }
                    continue;
                }
                _ => {}
            }
        }

        out.push(c);
    }

    out
}

fn write_file_atomically(path: &Path, content: &[u8]) -> Result<(), ProxyError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    std::fs::create_dir_all(parent).map_err(|err| {
        ProxyError::Config(format!(
            "failed to create directory `{}`: {err}",
            parent.display()
        ))
    })?;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("models.json");
    let tmp_path = parent.join(format!(".{file_name}.{}.tmp", Uuid::new_v4()));

    let write_res = (|| -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        file.write_all(content)?;
        file.sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(ProxyError::Config(format!(
            "failed to write temporary Pi models file `{}`: {err}",
            tmp_path.display()
        )));
    }

    if let Err(err) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(ProxyError::Config(format!(
            "failed to atomically replace `{}`: {err}",
            path.display()
        )));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_model(
        id: &str,
        display_name: &str,
        supports_vision: bool,
        reasoning: Option<ReasoningSupport>,
    ) -> ModelInfo {
        ModelInfo {
            id: id.to_owned(),
            display_name: display_name.to_owned(),
            aliases: Vec::new(),
            description: None,
            publisher: "mistral".to_owned(),
            recommended: false,
            context_window: 256_000,
            max_output_tokens: 32_768,
            supports_vision,
            supports_function_calling: true,
            default_temperature: Some(0.2),
            auto_compact_threshold: None,
            reasoning,
            input_price: 2.0,
            output_price: 6.0,
            cached_input_price: Some(0.5),
            created: 1_700_000_000,
            output_modalities: None,
        }
    }

    fn base_opts(dynamic_discovery: bool) -> PiProviderOptions {
        PiProviderOptions {
            provider_name: "mistral-vibe".to_owned(),
            base_url: "http://127.0.0.1:8787/v1/".to_owned(),
            api_key: "miserable-proxy-local".to_owned(),
            dynamic_discovery,
        }
    }

    #[test]
    fn dynamic_discovery_shape_is_minimal() {
        let opts = base_opts(true);
        let val = build_pi_provider_json(&opts, &[]);
        assert_eq!(
            val,
            json!({
                "baseUrl": "http://127.0.0.1:8787/v1",
                "api": "openai-completions",
                "apiKey": "miserable-proxy-local"
            })
        );
    }

    #[test]
    fn explicit_models_json_and_thinking_level_maps() {
        let models = vec![
            // mistral-large-4-0: multi-level reasoning including xhigh, can turn off
            sample_model(
                "mistral-large-4-0",
                "Mistral Large 4.0",
                true,
                Some(ReasoningSupport {
                    levels: vec![
                        "low".to_owned(),
                        "medium".to_owned(),
                        "high".to_owned(),
                        "xhigh".to_owned(),
                    ],
                    can_turn_off: true,
                }),
            ),
            // mistral-medium-latest: low/medium/high, can turn off, no xhigh/max
            sample_model(
                "mistral-medium-latest",
                "Mistral Medium",
                true,
                Some(ReasoningSupport {
                    levels: vec!["low".to_owned(), "medium".to_owned(), "high".to_owned()],
                    can_turn_off: true,
                }),
            ),
            // zai-glm-5-3: always-on single-level reasoning (cannot turn off)
            sample_model(
                "zai-glm-5-3",
                "GLM 5.3",
                false,
                Some(ReasoningSupport {
                    levels: vec!["high".to_owned()],
                    can_turn_off: false,
                }),
            ),
            // mistral-large-2512: explicitly non-reasoning
            sample_model(
                "mistral-large-2512",
                "Mistral Large 2512",
                true,
                Some(ReasoningSupport {
                    levels: Vec::new(),
                    can_turn_off: false,
                }),
            ),
        ];

        let provider = build_pi_provider_json(&base_opts(false), &models);
        assert_eq!(provider["baseUrl"], "http://127.0.0.1:8787/v1");
        assert_eq!(provider["api"], "openai-completions");
        assert_eq!(
            provider["compat"],
            json!({
                "supportsStore": false,
                "supportsDeveloperRole": false,
                "supportsReasoningEffort": true,
                "supportsUsageInStreaming": true,
                "maxTokensField": "max_tokens",
                "requiresToolResultName": true,
                "supportsStrictMode": false,
                "sendSessionAffinityHeaders": true
            })
        );

        let arr = provider["models"].as_array().expect("models array");
        assert_eq!(arr.len(), 4);

        // mistral-large-4-0
        assert_eq!(arr[0]["id"], "mistral-large-4-0");
        assert_eq!(arr[0]["reasoning"], true);
        assert_eq!(arr[0]["input"], json!(["text", "image"]));
        assert_eq!(
            arr[0]["thinkingLevelMap"],
            json!({
                "off": "none",
                "minimal": null,
                "low": "low",
                "medium": "medium",
                "high": "high",
                "xhigh": "xhigh",
                "max": null
            })
        );
        assert_eq!(
            arr[0]["cost"],
            json!({
                "input": 2.0,
                "output": 6.0,
                "cacheRead": 0.5,
                "cacheWrite": 0
            })
        );

        // mistral-medium-latest
        assert_eq!(arr[1]["id"], "mistral-medium-latest");
        assert_eq!(arr[1]["reasoning"], true);
        assert_eq!(
            arr[1]["thinkingLevelMap"],
            json!({
                "off": "none",
                "minimal": null,
                "low": "low",
                "medium": "medium",
                "high": "high",
                "xhigh": null,
                "max": null
            })
        );

        // zai-glm-5-3
        assert_eq!(arr[2]["id"], "zai-glm-5-3");
        assert_eq!(arr[2]["reasoning"], true);
        assert_eq!(arr[2]["input"], json!(["text"]));
        assert_eq!(
            arr[2]["thinkingLevelMap"],
            json!({
                "off": null,
                "minimal": null,
                "low": null,
                "medium": null,
                "high": "high",
                "xhigh": null,
                "max": null
            })
        );

        // mistral-large-2512 (non-reasoning)
        assert_eq!(arr[3]["id"], "mistral-large-2512");
        assert_eq!(arr[3]["reasoning"], false);
        assert!(arr[3].get("thinkingLevelMap").is_none());
    }

    #[test]
    fn merges_into_existing_models_json_with_comments_and_preserves_siblings() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("agent").join("models.json");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");

        let existing = r#"{
  // Existing Pi models configuration
  "providers": {
    "anthropic": {
      "baseUrl": "https://api.anthropic.com",
      "api": "anthropic-messages",
      "apiKey": "env:ANTHROPIC_API_KEY"
    },
    "mistral-vibe": {
      "baseUrl": "http://127.0.0.1:9999/v1",
      "api": "openai-completions",
      "apiKey": "stale"
    }
  }
}
"#;
        std::fs::write(&path, existing).expect("seed models.json");

        let model = sample_model("mistral-large-4-0", "Mistral Large 4.0", true, None);
        merge_into_pi_models_file(&path, &base_opts(false), &[model]).expect("merge succeeds");

        let merged_raw = std::fs::read_to_string(&path).expect("read merged");
        let merged: Value = serde_json::from_str(&merged_raw).expect("valid json");

        // Sibling provider preserved intact (including https:// URL!).
        assert_eq!(
            merged["providers"]["anthropic"]["baseUrl"],
            "https://api.anthropic.com"
        );
        assert_eq!(
            merged["providers"]["anthropic"]["apiKey"],
            "env:ANTHROPIC_API_KEY"
        );

        // Upserted mistral-vibe provider updated.
        assert_eq!(
            merged["providers"]["mistral-vibe"]["baseUrl"],
            "http://127.0.0.1:8787/v1"
        );
        assert_eq!(
            merged["providers"]["mistral-vibe"]["models"][0]["id"],
            "mistral-large-4-0"
        );
    }

    #[test]
    fn builds_full_models_file_wrapper() {
        let opts = base_opts(true);
        let file_json = build_pi_models_file_json(&opts, &[]);
        assert_eq!(
            file_json,
            json!({
                "providers": {
                    "mistral-vibe": {
                        "baseUrl": "http://127.0.0.1:8787/v1",
                        "api": "openai-completions",
                        "apiKey": "miserable-proxy-local"
                    }
                }
            })
        );
    }

    #[test]
    fn creates_new_models_file_and_parent_dirs_when_missing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nested").join("agent").join("models.json");
        assert!(!path.exists());

        merge_into_pi_models_file(&path, &base_opts(true), &[]).expect("create new file");
        assert!(path.exists());

        let parsed: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read")).expect("json");
        assert_eq!(
            parsed["providers"]["mistral-vibe"]["baseUrl"],
            "http://127.0.0.1:8787/v1"
        );
    }

    #[test]
    fn pi_provider_options_debug_redacts_api_key() {
        let opts = PiProviderOptions {
            provider_name: "mistral-vibe".to_owned(),
            base_url: "http://127.0.0.1:8787/v1".to_owned(),
            api_key: "sk-super-secret-pi-key".to_owned(),
            dynamic_discovery: false,
        };
        let dbg = format!("{opts:?}");
        assert!(!dbg.contains("sk-super-secret-pi-key"));
        assert!(dbg.contains("[REDACTED]"));
    }
}
