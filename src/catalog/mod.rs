//! Mistral Vibe model catalog, known model profiles, and reasoning-effort rules.

pub mod known_models;
pub mod reasoning;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use reqwest::header::{HeaderMap, HeaderName, HeaderValue, USER_AGENT};
use serde_json::Value;

use crate::config::ProxyConfig;
use crate::error::ProxyError;

use self::known_models::{builtin_default_models, find_known_model, DEFAULT_MODEL_CREATED};

const CATALOG_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_CONTEXT_WINDOW: u32 = 128_000;
const DEFAULT_MAX_OUTPUT_TOKENS: u32 = 32_768;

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
    /// Output modalities only when confirmed (upstream field or known profile); `None` = unknown.
    pub output_modalities: Option<Vec<String>>,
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

/// Tolerant ADR-0014 parser for `GET {api_base}/model-catalog?surface=vibe-code`.
///
/// Skips individual malformed entries, models without `capabilities.function_calling == true`,
/// models with non-null `requires` (not runnable by the current plan or unknown gating),
/// and entries whose `provider` is present and not `"mistral"`.
pub fn parse_model_catalog_response(val: &Value) -> Option<Vec<ModelInfo>> {
    let entries = val
        .get("models")
        .and_then(Value::as_array)
        .or_else(|| val.get("data").and_then(Value::as_array))
        .or_else(|| val.as_array())?;

    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        if let Some(model) = parse_catalog_entry(entry) {
            out.push(model);
        }
    }
    Some(out)
}

fn parse_catalog_entry(entry: &Value) -> Option<ModelInfo> {
    let obj = entry.as_object()?;

    let id = obj
        .get("id")
        .or_else(|| obj.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_owned();

    // Skip non-Mistral providers when `provider` is specified.
    if let Some(provider_val) = obj.get("provider").filter(|v| !v.is_null()) {
        let provider = provider_val.as_str()?;
        if !provider.eq_ignore_ascii_case("mistral") {
            return None;
        }
    }

    // Skip models with non-null `requires` gating (e.g. higher_plan or unknown future constraints).
    if let Some(req) = obj.get("requires") {
        if !req.is_null() {
            return None;
        }
    }

    let caps = obj.get("capabilities").and_then(Value::as_object)?;
    if caps.get("function_calling").and_then(Value::as_bool) != Some(true) {
        return None;
    }

    let known = find_known_model(&id);

    let supports_vision = caps
        .get("vision")
        .or_else(|| caps.get("vision_input"))
        .and_then(Value::as_bool)
        .unwrap_or_else(|| known.as_ref().is_some_and(|k| k.supports_vision));

    let display_name = obj
        .get("display_name")
        .or_else(|| obj.get("label"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| known.as_ref().map(|k| k.display_name.clone()))
        .unwrap_or_else(|| id.clone());

    let aliases = collect_aliases(obj.get("aliases"), &id, known.as_ref());

    let description = obj
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| known.as_ref().and_then(|k| k.description.clone()));

    let publisher = obj
        .get("publisher")
        .or_else(|| obj.get("owned_by"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| known.as_ref().map(|k| k.publisher.clone()))
        .unwrap_or_else(|| infer_publisher(&id));

    let recommended = obj
        .get("recommended")
        .or_else(|| obj.get("default"))
        .and_then(Value::as_bool)
        .unwrap_or_else(|| known.as_ref().is_some_and(|k| k.recommended));

    let context_window = obj
        .get("context_window")
        .or_else(|| obj.get("max_context_length"))
        .and_then(value_as_u32)
        .or_else(|| known.as_ref().map(|k| k.context_window))
        .unwrap_or(DEFAULT_CONTEXT_WINDOW);

    let max_output_tokens = obj
        .get("max_output_tokens")
        .and_then(value_as_u32)
        .or_else(|| known.as_ref().map(|k| k.max_output_tokens))
        .unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS);

    let params = obj.get("parameters").and_then(Value::as_object);

    let default_temperature = params
        .and_then(|p| p.get("temperature"))
        .or_else(|| obj.get("default_temperature"))
        .and_then(Value::as_f64)
        .or_else(|| known.as_ref().and_then(|k| k.default_temperature));

    let auto_compact_threshold = obj
        .get("auto_compact_threshold")
        .or_else(|| params.and_then(|p| p.get("auto_compact_threshold")))
        .and_then(value_as_u32)
        .or_else(|| known.as_ref().and_then(|k| k.auto_compact_threshold));

    let reasoning = parse_reasoning_support(
        params
            .and_then(|p| p.get("reasoning"))
            .or_else(|| obj.get("reasoning")),
    )
    .or_else(|| known.as_ref().and_then(|k| k.reasoning.clone()));

    let pricing = obj.get("pricing").and_then(Value::as_object);
    let input_price = pricing
        .and_then(|p| p.get("input").or_else(|| p.get("input_price")))
        .or_else(|| obj.get("input_price"))
        .and_then(Value::as_f64)
        .or_else(|| known.as_ref().map(|k| k.input_price))
        .unwrap_or(0.0);

    let output_price = pricing
        .and_then(|p| p.get("output").or_else(|| p.get("output_price")))
        .or_else(|| obj.get("output_price"))
        .and_then(Value::as_f64)
        .or_else(|| known.as_ref().map(|k| k.output_price))
        .unwrap_or(0.0);

    let cached_input_price = pricing
        .and_then(|p| {
            p.get("cached_input")
                .or_else(|| p.get("cached_input_price"))
                .or_else(|| p.get("cache_read"))
        })
        .or_else(|| obj.get("cached_input_price"))
        .and_then(Value::as_f64)
        .or_else(|| known.as_ref().and_then(|k| k.cached_input_price));

    let created = obj
        .get("created")
        .and_then(Value::as_i64)
        .or_else(|| known.as_ref().map(|k| k.created))
        .unwrap_or(DEFAULT_MODEL_CREATED);

    Some(ModelInfo {
        id,
        display_name,
        aliases,
        description,
        publisher,
        recommended,
        context_window,
        max_output_tokens,
        supports_vision,
        supports_function_calling: true,
        default_temperature,
        auto_compact_threshold,
        reasoning,
        input_price,
        output_price,
        cached_input_price,
        created,
        output_modalities: parse_output_modalities(obj.get("output_modalities"))
            .or_else(|| known.as_ref().and_then(|k| k.output_modalities.clone())),
    })
}

/// Tolerant parser for `GET {api_base}/models` (Mistral `/v1/models`).
///
/// Keeps chat models with `capabilities.function_calling == true` and skips
/// embedding/moderation/OCR-only models. Enriches entries with known model profiles.
pub fn parse_v1_models_response(val: &Value) -> Option<Vec<ModelInfo>> {
    let entries = val
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| val.as_array())?;

    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        if let Some(model) = parse_v1_model_entry(entry) {
            out.push(model);
        }
    }
    Some(out)
}

fn parse_v1_model_entry(entry: &Value) -> Option<ModelInfo> {
    let obj = entry.as_object()?;

    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_owned();

    let id_lower = id.to_ascii_lowercase();
    if id_lower.contains("embed") || id_lower.contains("moderation") || id_lower.contains("ocr") {
        return None;
    }

    let caps = obj.get("capabilities").and_then(Value::as_object)?;
    if caps.get("function_calling").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    if caps.get("completion_chat").and_then(Value::as_bool) == Some(false) {
        return None;
    }

    let known = find_known_model(&id);

    let supports_vision = caps
        .get("vision")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| known.as_ref().is_some_and(|k| k.supports_vision));

    let display_name = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case(&id))
        .map(ToOwned::to_owned)
        .or_else(|| known.as_ref().map(|k| k.display_name.clone()))
        .unwrap_or_else(|| id.clone());

    let aliases = collect_aliases(obj.get("aliases"), &id, known.as_ref());

    let description = obj
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| known.as_ref().and_then(|k| k.description.clone()));

    let publisher = known
        .as_ref()
        .map(|k| k.publisher.clone())
        .or_else(|| {
            obj.get("owned_by")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("mistralai"))
                .map(ToOwned::to_owned)
        })
        .unwrap_or_else(|| infer_publisher(&id));

    let context_window = obj
        .get("max_context_length")
        .or_else(|| obj.get("context_window"))
        .and_then(value_as_u32)
        .or_else(|| known.as_ref().map(|k| k.context_window))
        .unwrap_or(DEFAULT_CONTEXT_WINDOW);

    let max_output_tokens = obj
        .get("max_output_tokens")
        .and_then(value_as_u32)
        .or_else(|| known.as_ref().map(|k| k.max_output_tokens))
        .unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS);

    let created = obj
        .get("created")
        .and_then(Value::as_i64)
        .or_else(|| known.as_ref().map(|k| k.created))
        .unwrap_or(DEFAULT_MODEL_CREATED);

    Some(ModelInfo {
        id,
        display_name,
        aliases,
        description,
        publisher,
        recommended: known.as_ref().is_some_and(|k| k.recommended),
        context_window,
        max_output_tokens,
        supports_vision,
        supports_function_calling: true,
        default_temperature: known.as_ref().and_then(|k| k.default_temperature),
        auto_compact_threshold: known.as_ref().and_then(|k| k.auto_compact_threshold),
        reasoning: known.as_ref().and_then(|k| k.reasoning.clone()),
        input_price: known.as_ref().map_or(0.0, |k| k.input_price),
        output_price: known.as_ref().map_or(0.0, |k| k.output_price),
        cached_input_price: known.as_ref().and_then(|k| k.cached_input_price),
        created,
        output_modalities: parse_output_modalities(obj.get("output_modalities"))
            .or_else(|| known.as_ref().and_then(|k| k.output_modalities.clone())),
    })
}

fn parse_output_modalities(val: Option<&Value>) -> Option<Vec<String>> {
    let out: Vec<String> = val?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    (!out.is_empty()).then_some(out)
}

fn parse_reasoning_support(val: Option<&Value>) -> Option<ReasoningSupport> {
    let arr = val?.as_array()?;
    let mut levels = Vec::new();
    let mut can_turn_off = false;
    let mut seen = HashSet::new();

    for item in arr {
        let Some(raw) = item.as_str() else {
            continue;
        };
        let norm = raw.trim().to_ascii_lowercase();
        if norm.is_empty() {
            continue;
        }
        if norm == "none" || norm == "off" {
            can_turn_off = true;
            continue;
        }
        if seen.insert(norm.clone()) {
            levels.push(norm);
        }
    }

    if levels.is_empty() {
        // Explicit empty reasoning array means NO_REASONING.
        Some(ReasoningSupport {
            levels: Vec::new(),
            can_turn_off: false,
        })
    } else {
        Some(ReasoningSupport {
            levels,
            can_turn_off,
        })
    }
}

fn collect_aliases(
    val: Option<&Value>,
    canonical_id: &str,
    known: Option<&ModelInfo>,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    seen.insert(canonical_id.to_ascii_lowercase());

    if let Some(arr) = val.and_then(Value::as_array) {
        for item in arr {
            if let Some(alias) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                if seen.insert(alias.to_ascii_lowercase()) {
                    out.push(alias.to_owned());
                }
            }
        }
    }

    if let Some(k) = known {
        if k.id.eq_ignore_ascii_case(canonical_id) {
            for alias in &k.aliases {
                if seen.insert(alias.to_ascii_lowercase()) {
                    out.push(alias.clone());
                }
            }
        }
    }

    out
}

fn infer_publisher(id: &str) -> String {
    let lower = id.to_ascii_lowercase();
    if lower.starts_with("zai-") || lower.starts_with("glm-") {
        "zai".to_owned()
    } else if lower.starts_with("deepseek-") {
        "deepseek".to_owned()
    } else {
        "mistral".to_owned()
    }
}

fn value_as_u32(val: &Value) -> Option<u32> {
    val.as_u64().and_then(|n| u32::try_from(n).ok())
}

#[derive(Debug)]
struct CatalogState {
    models: Vec<ModelInfo>,
    id_index: HashMap<String, usize>,
    alias_index: HashMap<String, usize>,
    last_refreshed: Option<Instant>,
}

impl CatalogState {
    fn from_models(models: Vec<ModelInfo>, last_refreshed: Option<Instant>) -> Self {
        let mut id_index = HashMap::with_capacity(models.len());
        let mut alias_index = HashMap::new();

        for (idx, model) in models.iter().enumerate() {
            id_index.entry(model.id.to_ascii_lowercase()).or_insert(idx);
            for alias in &model.aliases {
                alias_index.entry(alias.to_ascii_lowercase()).or_insert(idx);
            }
        }

        Self {
            models,
            id_index,
            alias_index,
            last_refreshed,
        }
    }
}

/// Thread-safe, dynamically refreshable Mistral Vibe model catalog.
#[derive(Debug, Clone)]
pub struct ModelCatalog {
    state: Arc<RwLock<CatalogState>>,
    config: ProxyConfig,
    http: reqwest::Client,
    http_no_redirect: reqwest::Client,
}

impl ModelCatalog {
    /// Create a new catalog seeded with built-in default models.
    pub fn new(config: ProxyConfig, http: reqwest::Client) -> Result<Self, ProxyError> {
        let http_no_redirect =
            crate::auth::build_http_client(CATALOG_REQUEST_TIMEOUT, &config, false)?;
        let models = if config.enable_builtin_models {
            builtin_default_models()
        } else {
            Vec::new()
        };
        let initial = CatalogState::from_models(models, None);
        Ok(Self {
            state: Arc::new(RwLock::new(initial)),
            config,
            http,
            http_no_redirect,
        })
    }

    /// Return the configuration associated with this catalog.
    pub fn config(&self) -> &ProxyConfig {
        &self.config
    }

    /// Fetch `/model-catalog?surface=vibe-code` and `/models` from `api_base`, merging results.
    ///
    /// Fails open if network/HTTP errors occur, preserving the previous/built-in catalog.
    pub async fn refresh_with_headers(
        &self,
        api_base: &str,
        user_agent: &str,
        headers: &[(String, String)],
        follow_redirects: bool,
    ) -> Result<usize, ProxyError> {
        let client = if follow_redirects {
            &self.http
        } else {
            &self.http_no_redirect
        };
        self.refresh_with_client(client, api_base, user_agent, headers)
            .await
    }

    /// Fetch `/model-catalog?surface=vibe-code` and `/models` using an explicit HTTP client
    /// (allowing per-account proxy routing and redirect policy).
    ///
    /// Fails open if network/HTTP errors occur, preserving the previous/built-in catalog.
    pub async fn refresh_with_client(
        &self,
        client: &reqwest::Client,
        api_base: &str,
        user_agent: &str,
        headers: &[(String, String)],
    ) -> Result<usize, ProxyError> {
        match self
            .refresh_with_client_strict(client, api_base, user_agent, headers)
            .await
        {
            Ok(count) => Ok(count),
            Err(_) => {
                tracing::warn!(
                    api_base = api_base.trim_end_matches('/'),
                    "failed to refresh model catalog; keeping existing catalog"
                );
                let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
                Ok(guard.models.len())
            }
        }
    }

    /// Strict variant of [`Self::refresh_with_client`] that returns an error if neither
    /// `/model-catalog` nor `/models` yielded any models (without altering the existing catalog),
    /// enabling multi-account failover across pool candidates.
    pub async fn refresh_with_client_strict(
        &self,
        client: &reqwest::Client,
        api_base: &str,
        user_agent: &str,
        headers: &[(String, String)],
    ) -> Result<usize, ProxyError> {
        let mut header_map = HeaderMap::new();
        if let Ok(ua) = HeaderValue::from_str(user_agent) {
            header_map.insert(USER_AGENT, ua);
        }
        for (name, value) in self
            .config
            .extra_headers
            .iter()
            .chain(headers.iter().map(|(name, value)| (name, value)))
        {
            if let (Ok(hn), Ok(hv)) = (
                HeaderName::from_bytes(name.as_bytes()),
                HeaderValue::from_str(value),
            ) {
                header_map.insert(hn, hv);
            }
        }

        let base = api_base.trim_end_matches('/');
        let catalog_url = format!("{base}/model-catalog?surface=vibe-code");
        let models_url = format!("{base}/models");

        let (catalog_res, models_res) = tokio::join!(
            fetch_json_with_timeout(client, &catalog_url, &header_map),
            fetch_json_with_timeout(client, &models_url, &header_map),
        );

        let catalog_models = catalog_res.and_then(|v| parse_model_catalog_response(&v));
        let v1_models = models_res.and_then(|v| parse_v1_models_response(&v));

        let merged = merge_catalog_and_v1_models(catalog_models, v1_models);

        if merged.is_empty() {
            return Err(ProxyError::UpstreamTransport(format!(
                "model catalog refresh from `{base}` returned no models"
            )));
        }

        let count = merged.len();
        let new_state = CatalogState::from_models(merged, Some(Instant::now()));
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        *guard = new_state;
        Ok(count)
    }

    /// Return `true` if the catalog has never been refreshed or `ttl` has elapsed since last refresh.
    pub async fn is_stale(&self, ttl: Duration) -> bool {
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        match guard.last_refreshed {
            None => true,
            Some(at) => at.elapsed() >= ttl,
        }
    }

    /// Return a snapshot of all currently known models.
    pub async fn list_models(&self) -> Vec<ModelInfo> {
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        guard.models.clone()
    }

    /// Resolve a requested model ID or alias to `(canonical_id, Option<ModelInfo>)`.
    pub async fn resolve_model(&self, requested: &str) -> (String, Option<ModelInfo>) {
        let trimmed = requested.trim();
        if trimmed.is_empty() {
            return (String::new(), None);
        }

        let lower = trimmed.to_ascii_lowercase();
        let stripped_lower = trimmed
            .rsplit('/')
            .next()
            .map(str::trim)
            .filter(|seg| !seg.is_empty() && !seg.eq_ignore_ascii_case(trimmed))
            .map(str::to_ascii_lowercase);

        {
            let guard = self.state.read().unwrap_or_else(|e| e.into_inner());

            // 1. Canonical ID match (exact or provider-stripped).
            if let Some(&idx) = guard.id_index.get(&lower).or_else(|| {
                stripped_lower
                    .as_ref()
                    .and_then(|seg| guard.id_index.get(seg))
            }) {
                if let Some(info) = guard.models.get(idx) {
                    return (info.id.clone(), Some(info.clone()));
                }
            }

            // 2. Alias match (exact or provider-stripped).
            if let Some(&idx) = guard.alias_index.get(&lower).or_else(|| {
                stripped_lower
                    .as_ref()
                    .and_then(|seg| guard.alias_index.get(seg))
            }) {
                if let Some(info) = guard.models.get(idx) {
                    return (info.id.clone(), Some(info.clone()));
                }
            }
        }

        // 3. Built-in known models fallback.
        if self.config.enable_builtin_models {
            if let Some(known) = find_known_model(trimmed) {
                return (known.id.clone(), Some(known));
            }
        }

        (trimmed.to_owned(), None)
    }

    /// Replace the catalog contents directly (intended for unit/integration tests).
    pub fn set_models_for_test(&self, models: Vec<ModelInfo>) {
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        *guard = CatalogState::from_models(models, Some(Instant::now()));
    }
}

async fn fetch_json_with_timeout(
    client: &reqwest::Client,
    url: &str,
    headers: &HeaderMap,
) -> Option<Value> {
    let resp = match client
        .get(url)
        .headers(headers.clone())
        .timeout(CATALOG_REQUEST_TIMEOUT)
        .send()
        .await
    {
        Ok(r) => r,
        Err(err) => {
            tracing::debug!(url, error = %err, "catalog endpoint request failed");
            return None;
        }
    };

    if !resp.status().is_success() {
        tracing::debug!(url, status = %resp.status(), "catalog endpoint returned non-success");
        return None;
    }

    match resp.json::<Value>().await {
        Ok(val) => Some(val),
        Err(err) => {
            tracing::debug!(url, error = %err, "catalog endpoint returned invalid JSON");
            None
        }
    }
}

fn merge_catalog_and_v1_models(
    catalog_models: Option<Vec<ModelInfo>>,
    v1_models: Option<Vec<ModelInfo>>,
) -> Vec<ModelInfo> {
    let mut merged: Vec<ModelInfo> = Vec::new();
    let mut id_to_idx: HashMap<String, usize> = HashMap::new();
    let mut alias_to_idx: HashMap<String, usize> = HashMap::new();

    if let Some(catalog) = catalog_models {
        for model in catalog {
            let key = model.id.to_ascii_lowercase();
            if id_to_idx.contains_key(&key) {
                continue;
            }
            let idx = merged.len();
            id_to_idx.insert(key, idx);
            for alias in &model.aliases {
                alias_to_idx
                    .entry(alias.to_ascii_lowercase())
                    .or_insert(idx);
            }
            merged.push(model);
        }
    }

    if let Some(v1) = v1_models {
        for model in v1 {
            let key = model.id.to_ascii_lowercase();
            if let Some(&existing_idx) = id_to_idx.get(&key) {
                merge_aliases_into(
                    &mut merged[existing_idx],
                    &model.aliases,
                    &mut alias_to_idx,
                    existing_idx,
                );
                continue;
            }
            if let Some(&existing_idx) = alias_to_idx.get(&key) {
                // `/v1/models` exposes alias entries (e.g. `mistral-large-latest`) as standalone
                // objects; keep the canonical catalog entry and fold any extra aliases onto it.
                merge_aliases_into(
                    &mut merged[existing_idx],
                    &model.aliases,
                    &mut alias_to_idx,
                    existing_idx,
                );
                continue;
            }
            let idx = merged.len();
            id_to_idx.insert(key, idx);
            for alias in &model.aliases {
                alias_to_idx
                    .entry(alias.to_ascii_lowercase())
                    .or_insert(idx);
            }
            merged.push(model);
        }
    }

    merged
}

fn merge_aliases_into(
    target: &mut ModelInfo,
    new_aliases: &[String],
    alias_to_idx: &mut HashMap<String, usize>,
    target_idx: usize,
) {
    let mut existing: HashSet<String> = target
        .aliases
        .iter()
        .map(|a| a.to_ascii_lowercase())
        .collect();
    existing.insert(target.id.to_ascii_lowercase());

    for alias in new_aliases {
        let lower = alias.to_ascii_lowercase();
        if existing.insert(lower.clone()) {
            target.aliases.push(alias.clone());
            alias_to_idx.entry(lower).or_insert(target_idx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_model_catalog_tolerantly() {
        let payload = json!({
            "models": [
                "malformed_string_entry",
                {
                    "id": "",
                    "capabilities": { "function_calling": true }
                },
                {
                    "id": "no-fc-model",
                    "capabilities": { "function_calling": false, "vision": true }
                },
                {
                    "id": "external-provider-model",
                    "provider": "openai",
                    "capabilities": { "function_calling": true }
                },
                {
                    "id": "gated-higher-plan",
                    "provider": "mistral",
                    "requires": { "kind": "higher_plan" },
                    "capabilities": { "function_calling": true }
                },
                {
                    "id": "gated-unknown",
                    "requires": { "kind": "enterprise_only" },
                    "capabilities": { "function_calling": true }
                },
                {
                    "id": "mistral-large-4-0",
                    "display_name": "Mistral Large 4",
                    "provider": "mistral",
                    "requires": null,
                    "recommended": true,
                    "context_window": 1048576,
                    "aliases": ["mistral-large-latest", "mistral-large-4"],
                    "capabilities": { "function_calling": true, "vision": true },
                    "parameters": {
                        "temperature": 1.0,
                        "reasoning": ["low", "medium", "high"]
                    }
                },
                {
                    "id": "mistral-medium-live",
                    "display_name": "Mistral Medium Live",
                    "capabilities": { "function_calling": true, "vision": false },
                    "parameters": {
                        "reasoning": ["none", "high"]
                    }
                },
                {
                    "id": "non-reasoning-live",
                    "capabilities": { "function_calling": true },
                    "parameters": {
                        "reasoning": []
                    }
                }
            ]
        });

        let parsed = parse_model_catalog_response(&payload).expect("should parse");
        assert_eq!(parsed.len(), 3);

        let large = &parsed[0];
        assert_eq!(large.id, "mistral-large-4-0");
        assert!(large.recommended);
        assert!(large.supports_vision);
        // Enriched from known_models
        assert_eq!(large.max_output_tokens, 65_536);
        assert!((large.input_price - 0.7).abs() < f64::EPSILON);
        assert_eq!(
            large.reasoning,
            Some(ReasoningSupport {
                levels: vec!["low".into(), "medium".into(), "high".into()],
                can_turn_off: false,
            })
        );

        let medium = &parsed[1];
        assert_eq!(medium.id, "mistral-medium-live");
        assert_eq!(
            medium.reasoning,
            Some(ReasoningSupport {
                levels: vec!["high".into()],
                can_turn_off: true,
            })
        );

        let no_reason = &parsed[2];
        assert_eq!(no_reason.id, "non-reasoning-live");
        assert!(no_reason.is_explicitly_no_reasoning());
        assert!(!no_reason.supports_reasoning());
    }

    #[test]
    fn parses_v1_models_and_skips_non_chat() {
        let payload = json!({
            "object": "list",
            "data": [
                {
                    "id": "mistral-embed",
                    "capabilities": { "function_calling": false, "completion_chat": false }
                },
                {
                    "id": "mistral-moderation-latest",
                    "capabilities": { "function_calling": true }
                },
                {
                    "id": "mistral-ocr-latest",
                    "capabilities": { "function_calling": true }
                },
                {
                    "id": "mistral-large-2512",
                    "max_context_length": 262144,
                    "capabilities": { "function_calling": true, "vision": true, "completion_chat": true }
                }
            ]
        });

        let parsed = parse_v1_models_response(&payload).expect("should parse");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].id, "mistral-large-2512");
        assert!(parsed[0].is_explicitly_no_reasoning());
    }

    #[tokio::test]
    async fn self_hosted_catalog_can_disable_offline_models() {
        let mut config = ProxyConfig::load_default();
        config.enable_builtin_models = false;
        let catalog = ModelCatalog::new(config, reqwest::Client::new()).unwrap();
        assert!(catalog.list_models().await.is_empty());
        let (id, info) = catalog.resolve_model("mistral-large-latest").await;
        assert_eq!(id, "mistral-large-latest");
        assert!(info.is_none());

        let models = parse_v1_models_response(&json!({"data": [{
            "id": "mistral-large-4-0",
            "capabilities": { "function_calling": true }
        }]}))
        .unwrap();
        catalog.set_models_for_test(models);
        let (_, info) = catalog.resolve_model("mistral-large-latest").await;
        assert!(info.unwrap().supports_vision);
    }

    #[tokio::test]
    async fn catalog_resolves_aliases_and_merges() {
        let catalog = ModelCatalog::new(ProxyConfig::load_default(), reqwest::Client::new())
            .expect("catalog");
        assert!(catalog.is_stale(Duration::from_secs(60)).await);

        let (canon, info) = catalog.resolve_model("mistral-large-latest").await;
        assert_eq!(canon, "mistral-large-4-0");
        assert!(info.is_some());

        let (canon2, info2) = catalog.resolve_model("unknown-custom-model").await;
        assert_eq!(canon2, "unknown-custom-model");
        assert!(info2.is_none());

        // Set custom models for test
        let mut custom = builtin_default_models();
        custom.truncate(1);
        catalog.set_models_for_test(custom);
        assert!(!catalog.is_stale(Duration::from_secs(60)).await);
        assert_eq!(catalog.list_models().await.len(), 1);
    }

    #[tokio::test]
    async fn refresh_merges_catalog_and_v1_models_and_fails_open() {
        use axum::{routing::get, Json, Router};

        let app = Router::new()
            .route(
                "/v1/model-catalog",
                get(|headers: HeaderMap| async move {
                    assert_eq!(headers["x-project"], "configured-project");
                    assert_eq!(headers["authorization"], "Bearer test-key");
                    Json(json!({
                        "models": [
                            {
                                "id": "mistral-large-4-0",
                                "display_name": "Mistral Large 4",
                                "provider": "mistral",
                                "requires": null,
                                "recommended": true,
                                "context_window": 1048576,
                                "aliases": ["mistral-large-latest"],
                                "capabilities": { "function_calling": true, "vision": true },
                                "parameters": { "reasoning": ["low", "medium", "high"] }
                            }
                        ]
                    }))
                }),
            )
            .route(
                "/v1/models",
                get(|| async {
                    Json(json!({
                        "object": "list",
                        "data": [
                            {
                                "id": "mistral-large-latest",
                                "aliases": ["mistral-large-extra-alias"],
                                "capabilities": { "function_calling": true, "vision": true }
                            },
                            {
                                "id": "codestral-2501",
                                "max_context_length": 256000,
                                "capabilities": { "function_calling": true, "vision": false }
                            },
                            {
                                "id": "mistral-embed",
                                "capabilities": { "function_calling": false }
                            }
                        ]
                    }))
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut config = ProxyConfig::load_default();
        config.extra_headers = HashMap::from([
            ("x-project".to_owned(), "configured-project".to_owned()),
            ("Authorization".to_owned(), "Bearer ignored".to_owned()),
        ]);
        let catalog = ModelCatalog::new(config, reqwest::Client::new()).expect("catalog");
        let api_base = format!("http://{addr}/v1");
        let count = catalog
            .refresh_with_headers(
                &api_base,
                &crate::config::mistral_vibe_user_agent(),
                &[("Authorization".to_owned(), "Bearer test-key".to_owned())],
                false,
            )
            .await
            .expect("refresh");

        assert_eq!(count, 2);
        let list = catalog.list_models().await;
        assert_eq!(list[0].id, "mistral-large-4-0");
        assert_eq!(list[1].id, "codestral-2501");

        // Alias folded from `/v1/models` resolves to canonical catalog model
        let (canon, info) = catalog.resolve_model("mistral-large-extra-alias").await;
        assert_eq!(canon, "mistral-large-4-0");
        assert!(info.is_some());

        server.abort();

        // Fail-open: refreshing against closed port preserves previous 2 models
        let kept = catalog
            .refresh_with_headers(&api_base, "ua", &[], true)
            .await
            .expect("fail-open");
        assert_eq!(kept, 2);
        assert_eq!(catalog.list_models().await.len(), 2);
    }
}
