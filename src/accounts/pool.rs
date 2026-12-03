//! Thread-safe multi-account pool, failover ordering, runtime telemetry, and per-account HTTP client cache.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::accounts::proxy::{redact_proxy_url, validate_proxy_url};
use crate::accounts::store::{
    generate_account_id, load_store, parse_env_account_list, save_store_atomic,
    validate_http_base_url, AccountAuth, AccountRecord, AccountStoreFile, RoutingStrategy,
    ACCOUNT_STORE_VERSION,
};
use crate::auth::{
    billing::{self, BillingRead},
    build_http_client_with_proxy, make_api_key_credential, whoami, AuthManager, CredentialKind,
    CredentialSource, ResolvedCredential,
};
use crate::config::ProxyConfig;
use crate::error::{parse_upstream_error_body, ProxyError};

/// Maximum cooldown duration applied on HTTP 429 (`Retry-After`).
const MAX_RATE_LIMIT_COOLDOWN: Duration = Duration::from_secs(300);

/// Default cooldown duration applied on HTTP 429 when `Retry-After` is absent.
const DEFAULT_RATE_LIMIT_COOLDOWN: Duration = Duration::from_secs(30);

/// Cooldown duration applied on HTTP 401/403 authentication errors.
const AUTH_ERROR_COOLDOWN: Duration = Duration::from_secs(60);

/// Maximum weight expansion per account in the round-robin selection wheel.
const MAX_WEIGHT_SLOTS: u32 = 100;

/// Live runtime telemetry and health state for a single account.
#[derive(Debug, Clone, Default)]
pub struct AccountMetrics {
    pub requests_ok: u64,
    pub requests_err: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub last_latency_ms: Option<u64>,
    pub last_status_code: Option<u16>,
    pub last_error: Option<String>,
    pub cooldown_until: Option<Instant>,
    pub auth_failed: bool,
    /// Set when upstream reported a key that can never recover (rotated/expired/revoked).
    pub permanent_failure_reason: Option<String>,
    pub consecutive_errors: u32,
}

impl AccountMetrics {
    /// Whether this account is currently in a cooldown window.
    pub fn is_in_cooldown(&self) -> bool {
        self.cooldown_until
            .is_some_and(|until| until > Instant::now())
    }

    /// Remaining cooldown seconds (0 if not cooling down).
    pub fn cooldown_remaining_secs(&self) -> u64 {
        let Some(until) = self.cooldown_until else {
            return 0;
        };
        let now = Instant::now();
        if until <= now {
            return 0;
        }
        let rem = until.duration_since(now);
        let secs = rem.as_secs();
        if rem.subsec_nanos() > 0 {
            secs.saturating_add(1)
        } else {
            secs
        }
    }

    /// Canonical health label for CLI and Admin UI.
    pub fn health_status(&self, enabled: bool) -> &'static str {
        if !enabled {
            return "disabled";
        }
        if self.auth_failed {
            return if self.permanent_failure_reason.is_some() {
                "permanent_failure"
            } else {
                "auth_error"
            };
        }
        if self.is_in_cooldown() {
            return "cooldown";
        }
        if self.requests_ok > 0
            || self
                .last_status_code
                .is_some_and(|code| (200..300).contains(&code))
        {
            return "healthy";
        }
        "untested"
    }

    /// Whether this account is eligible to receive normal traffic (enabled and not degraded).
    pub fn is_available(&self, enabled: bool) -> bool {
        enabled
            && !self.auth_failed
            && self.permanent_failure_reason.is_none()
            && !self.is_in_cooldown()
    }
}

/// Safe public view of an account returned by `/api/admin/accounts` and CLI commands.
/// Never contains raw API keys or unredacted proxy passwords.
#[derive(Debug, Clone, Serialize, Deserialize)]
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
    /// Reason the account was permanently disabled (rotated/expired/revoked API key).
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

/// Aggregate pool telemetry returned in `/api/admin/overview`.
#[derive(Debug, Clone, Copy, Default)]
pub struct PoolStats {
    pub routing_strategy: RoutingStrategy,
    pub accounts_total: usize,
    pub accounts_enabled: usize,
    pub accounts_healthy: usize,
    /// Enabled accounts that are not permanently failed (rotated/expired/revoked keys).
    pub accounts_usable: usize,
    pub total_requests: u64,
    pub total_errors: u64,
    pub total_prompt_tokens: u64,
    pub total_completion_tokens: u64,
}

/// Selected account candidate returned by [`AccountPool::select_candidates`].
#[derive(Clone)]
pub struct SelectedAccount {
    pub id: String,
    pub label: String,
    pub auth: AccountAuth,
    pub proxy_url: Option<String>,
    pub api_base: Option<String>,
    pub console_base_url: Option<String>,
}

impl fmt::Debug for SelectedAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SelectedAccount")
            .field("id", &self.id)
            .field("label", &self.label)
            .field("auth", &self.auth)
            .field(
                "proxy_url",
                &self.proxy_url.as_deref().map(redact_proxy_url),
            )
            .field("api_base", &self.api_base)
            .field("console_base_url", &self.console_base_url)
            .finish()
    }
}

/// Input parameters for creating a new persisted account in the pool.
#[derive(Clone)]
pub struct NewAccountInput {
    pub label: String,
    pub api_key: String,
    pub proxy_url: Option<String>,
    pub api_base: Option<String>,
    pub console_base_url: Option<String>,
    pub priority: Option<u32>,
    pub weight: Option<u32>,
    pub enabled: Option<bool>,
    pub plan: Option<String>,
    pub workspace_name: Option<String>,
    pub email: Option<String>,
}

impl fmt::Debug for NewAccountInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewAccountInput")
            .field("label", &self.label)
            .field("api_key", &"[REDACTED]")
            .field(
                "proxy_url",
                &self.proxy_url.as_deref().map(redact_proxy_url),
            )
            .field("api_base", &self.api_base)
            .field("console_base_url", &self.console_base_url)
            .field("priority", &self.priority)
            .field("weight", &self.weight)
            .field("enabled", &self.enabled)
            .finish()
    }
}

/// Input parameters for updating an existing account.
///
/// Passing `Some("")` (or whitespace) for `proxy_url`, `api_base`, or `console_base_url`
/// clears the field back to `None`.
#[derive(Clone, Default)]
pub struct UpdateAccountInput {
    pub label: Option<String>,
    pub api_key: Option<String>,
    pub proxy_url: Option<String>,
    pub api_base: Option<String>,
    pub console_base_url: Option<String>,
    pub priority: Option<u32>,
    pub weight: Option<u32>,
    pub enabled: Option<bool>,
    pub clear_cooldown: Option<bool>,
}

impl fmt::Debug for UpdateAccountInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpdateAccountInput")
            .field("label", &self.label)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field(
                "proxy_url",
                &self.proxy_url.as_deref().map(redact_proxy_url),
            )
            .field("api_base", &self.api_base)
            .field("console_base_url", &self.console_base_url)
            .field("priority", &self.priority)
            .field("weight", &self.weight)
            .field("enabled", &self.enabled)
            .field("clear_cooldown", &self.clear_cooldown)
            .finish()
    }
}

/// Result of testing a single account through its configured proxy.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountTestResult {
    pub ok: bool,
    pub latency_ms: u64,
    pub status_code: Option<u16>,
    pub plan: Option<String>,
    pub api_base_url: Option<String>,
    pub error: Option<String>,
    pub account: AccountSummary,
}

#[derive(Debug)]
struct AccountEntry {
    record: AccountRecord,
    metrics: AccountMetrics,
}

#[derive(Debug)]
struct PoolInner {
    routing_strategy: RoutingStrategy,
    entries: Vec<AccountEntry>,
}

/// Thread-safe multi-account pool with failover, telemetry, persistence, and per-proxy HTTP client cache.
pub struct AccountPool {
    config: ProxyConfig,
    auth: Arc<AuthManager>,
    inner: RwLock<PoolInner>,
    save_lock: Mutex<()>,
    rr_counter: AtomicUsize,
    client_cache: RwLock<HashMap<(Option<String>, bool), reqwest::Client>>,
}

impl fmt::Debug for AccountPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let stats = self.stats();
        f.debug_struct("AccountPool")
            .field("accounts_file", &self.config.accounts_file)
            .field("routing_strategy", &stats.routing_strategy)
            .field("accounts_total", &stats.accounts_total)
            .field("accounts_enabled", &stats.accounts_enabled)
            .finish()
    }
}

impl AccountPool {
    /// Load persisted accounts from `config.accounts_file`, or if empty, seed ephemeral
    /// in-memory account(s) from environment variables or `AuthManager` without writing
    /// `.env`/env/keyring secrets back to `accounts.json`.
    pub async fn load_or_seed(
        config: ProxyConfig,
        auth: Arc<AuthManager>,
    ) -> Result<Self, ProxyError> {
        let stored = load_store(&config.accounts_file)?;
        let routing_strategy = stored
            .as_ref()
            .map_or(RoutingStrategy::default(), |s| s.routing_strategy);

        let mut records: Vec<AccountRecord> = stored.map(|s| s.accounts).unwrap_or_default();

        if records.is_empty() {
            records = seed_ephemeral_accounts(&config, &auth).await;
        }

        Ok(Self::from_records(config, auth, routing_strategy, records))
    }

    /// Load ONLY persisted accounts from `config.accounts_file` (no env/`.env` auto-seeding).
    pub fn from_store_only(
        config: ProxyConfig,
        auth: Arc<AuthManager>,
    ) -> Result<Self, ProxyError> {
        let stored = load_store(&config.accounts_file)?;
        let routing_strategy = stored
            .as_ref()
            .map_or(RoutingStrategy::default(), |s| s.routing_strategy);
        let records = stored.map(|s| s.accounts).unwrap_or_default();
        Ok(Self::from_records(config, auth, routing_strategy, records))
    }

    /// Construct an empty in-memory pool (without reading disk or env).
    pub fn empty(config: ProxyConfig, auth: Arc<AuthManager>) -> Self {
        Self::from_records(config, auth, RoutingStrategy::default(), Vec::new())
    }

    fn from_records(
        config: ProxyConfig,
        auth: Arc<AuthManager>,
        routing_strategy: RoutingStrategy,
        records: Vec<AccountRecord>,
    ) -> Self {
        let entries = records
            .into_iter()
            .map(|mut record| {
                record.normalize();
                AccountEntry {
                    record,
                    metrics: AccountMetrics::default(),
                }
            })
            .collect();

        Self {
            config,
            auth,
            inner: RwLock::new(PoolInner {
                routing_strategy,
                entries,
            }),
            save_lock: Mutex::new(()),
            rr_counter: AtomicUsize::new(0),
            client_cache: RwLock::new(HashMap::new()),
        }
    }

    /// Return the configured `accounts.json` path.
    pub fn store_path(&self) -> &std::path::Path {
        &self.config.accounts_file
    }

    /// Current routing strategy.
    pub fn routing_strategy(&self) -> RoutingStrategy {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard.routing_strategy
    }

    /// Update the routing strategy and persist to `accounts.json`.
    pub fn set_routing_strategy(&self, strategy: RoutingStrategy) -> Result<(), ProxyError> {
        let _save_guard = self.save_lock.lock().unwrap_or_else(|e| e.into_inner());
        let store_snapshot = {
            let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
            guard.routing_strategy = strategy;
            build_persisted_store_snapshot(&guard)
        };
        save_store_atomic(&self.config.accounts_file, &store_snapshot)
    }

    /// Number of currently enabled accounts.
    pub fn enabled_count(&self) -> usize {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard.entries.iter().filter(|e| e.record.enabled).count()
    }

    /// Aggregate pool counts and request/token totals.
    pub fn stats(&self) -> PoolStats {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let mut stats = PoolStats {
            routing_strategy: guard.routing_strategy,
            accounts_total: guard.entries.len(),
            ..PoolStats::default()
        };
        for entry in &guard.entries {
            if entry.record.enabled {
                stats.accounts_enabled += 1;
                if entry.metrics.is_available(true) {
                    stats.accounts_healthy += 1;
                }
                if entry.metrics.permanent_failure_reason.is_none() {
                    stats.accounts_usable += 1;
                }
            }
            stats.total_requests = stats
                .total_requests
                .saturating_add(entry.metrics.requests_ok)
                .saturating_add(entry.metrics.requests_err);
            stats.total_errors = stats
                .total_errors
                .saturating_add(entry.metrics.requests_err);
            stats.total_prompt_tokens = stats
                .total_prompt_tokens
                .saturating_add(entry.metrics.prompt_tokens);
            stats.total_completion_tokens = stats
                .total_completion_tokens
                .saturating_add(entry.metrics.completion_tokens);
        }
        stats
    }

    /// List redacted summaries of all accounts in the pool.
    pub fn list_summaries(&self) -> Vec<AccountSummary> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard.entries.iter().map(entry_to_summary).collect()
    }

    /// Get a single redacted account summary by `id`.
    pub fn get_summary(&self, id: &str) -> Option<AccountSummary> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard
            .entries
            .iter()
            .find(|e| e.record.id == id)
            .map(entry_to_summary)
    }

    /// Add a new persisted API-key account and save `accounts.json` atomically.
    pub fn add_account(&self, input: NewAccountInput) -> Result<AccountSummary, ProxyError> {
        let label = input.label.trim().to_owned();
        if label.is_empty() {
            return Err(ProxyError::InvalidRequest(
                "Account label cannot be empty".to_owned(),
            ));
        }

        let api_key = input.api_key.trim().to_owned();
        if api_key.is_empty() {
            return Err(ProxyError::InvalidRequest(
                "API key cannot be empty".to_owned(),
            ));
        }

        let proxy_url = normalize_optional_proxy(input.proxy_url)?;
        let api_base = normalize_optional_http_url(input.api_base, "api_base")?;
        let console_base_url =
            normalize_optional_http_url(input.console_base_url, "console_base_url")?;

        let record = AccountRecord {
            id: generate_account_id(),
            label,
            auth: AccountAuth::ApiKey { api_key },
            enabled: input.enabled.unwrap_or(true),
            priority: input.priority.unwrap_or(100),
            weight: input.weight.unwrap_or(1).max(1),
            proxy_url,
            api_base,
            console_base_url,
            source: "store".to_owned(),
            plan: input.plan,
            workspace_name: input.workspace_name,
            email: input.email,
            created_at: Utc::now().to_rfc3339(),
        };

        let _save_guard = self.save_lock.lock().unwrap_or_else(|e| e.into_inner());
        let (summary, store_snapshot) = {
            let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
            let entry = AccountEntry {
                record,
                metrics: AccountMetrics::default(),
            };
            let summary = entry_to_summary(&entry);
            guard.entries.push(entry);
            let snapshot = build_persisted_store_snapshot(&guard);
            (summary, snapshot)
        };

        save_store_atomic(&self.config.accounts_file, &store_snapshot)?;
        Ok(summary)
    }

    /// Update fields on an existing account by `id`, persisting to `accounts.json` when
    /// persisted accounts are modified (ephemeral `.env`/env/keyring accounts stay ephemeral
    /// unless a new `api_key` is explicitly supplied).
    pub fn update_account(
        &self,
        id: &str,
        patch: UpdateAccountInput,
    ) -> Result<AccountSummary, ProxyError> {
        let validated_proxy = match patch.proxy_url {
            None => None,
            Some(raw) if raw.trim().is_empty() => Some(None),
            Some(raw) => Some(Some(validate_proxy_url(&raw)?)),
        };

        let validated_api_base = match patch.api_base {
            None => None,
            Some(raw) if raw.trim().is_empty() => Some(None),
            Some(raw) => Some(Some(validate_http_base_url(&raw, "api_base")?)),
        };

        let validated_console_base = match patch.console_base_url {
            None => None,
            Some(raw) if raw.trim().is_empty() => Some(None),
            Some(raw) => Some(Some(validate_http_base_url(&raw, "console_base_url")?)),
        };

        let _save_guard = self.save_lock.lock().unwrap_or_else(|e| e.into_inner());
        let (summary, store_snapshot, active_proxies) = {
            let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
            let entry = guard
                .entries
                .iter_mut()
                .find(|e| e.record.id == id)
                .ok_or_else(|| ProxyError::NotFound(format!("Account `{id}` not found")))?;

            if let Some(label) = patch.label {
                let trimmed = label.trim();
                if trimmed.is_empty() {
                    return Err(ProxyError::InvalidRequest(
                        "Account label cannot be empty".to_owned(),
                    ));
                }
                entry.record.label = trimmed.to_owned();
            }

            let mut promoted_to_store = false;
            if let Some(api_key) = patch.api_key {
                let trimmed = api_key.trim();
                if trimmed.is_empty() {
                    return Err(ProxyError::InvalidRequest(
                        "API key cannot be empty".to_owned(),
                    ));
                }
                entry.record.auth = AccountAuth::ApiKey {
                    api_key: trimmed.to_owned(),
                };
                entry.metrics.auth_failed = false;
                entry.metrics.permanent_failure_reason = None;
                entry.metrics.cooldown_until = None;
                entry.metrics.last_error = None;
                if !entry.record.is_persisted() {
                    entry.record.source = "store".to_owned();
                    promoted_to_store = true;
                }
            }

            if let Some(proxy_opt) = validated_proxy {
                let keep_existing = match (&proxy_opt, entry.record.proxy_url.as_deref()) {
                    (Some(new_url), Some(existing_url)) => {
                        url::Url::parse(new_url)
                            .ok()
                            .is_some_and(|u| u.password() == Some("***"))
                            && new_url.trim() == redact_proxy_url(existing_url)
                    }
                    _ => false,
                };
                if !keep_existing {
                    entry.record.proxy_url = proxy_opt;
                }
            }
            if let Some(api_opt) = validated_api_base {
                entry.record.api_base = api_opt;
            }
            if let Some(console_opt) = validated_console_base {
                entry.record.console_base_url = console_opt;
            }
            if let Some(priority) = patch.priority {
                entry.record.priority = priority;
            }
            if let Some(weight) = patch.weight {
                entry.record.weight = weight.max(1);
            }
            if let Some(enabled) = patch.enabled {
                entry.record.enabled = enabled;
                if enabled {
                    // Re-enabling is an admin override for a permanently failed key.
                    entry.metrics.auth_failed = false;
                    entry.metrics.permanent_failure_reason = None;
                    entry.metrics.cooldown_until = None;
                }
            }
            if patch.clear_cooldown == Some(true) {
                entry.metrics.cooldown_until = None;
                entry.metrics.auth_failed = false;
                entry.metrics.permanent_failure_reason = None;
                entry.metrics.consecutive_errors = 0;
                entry.metrics.last_error = None;
            }

            let is_persisted = entry.record.is_persisted();
            let summary = entry_to_summary(entry);
            let snapshot = if is_persisted || promoted_to_store {
                Some(build_persisted_store_snapshot(&guard))
            } else {
                None
            };
            let active_proxies: HashSet<String> = guard
                .entries
                .iter()
                .filter_map(|e| e.record.proxy_url.clone())
                .collect();
            (summary, snapshot, active_proxies)
        };

        if let Some(snapshot) = store_snapshot {
            save_store_atomic(&self.config.accounts_file, &snapshot)?;
        }
        drop(_save_guard);
        self.prune_unused_proxy_clients(&active_proxies);
        Ok(summary)
    }

    /// Delete an account by `id` and persist `accounts.json`.
    pub fn delete_account(&self, id: &str) -> Result<bool, ProxyError> {
        let _save_guard = self.save_lock.lock().unwrap_or_else(|e| e.into_inner());
        let (removed_was_persisted, store_snapshot, active_proxies) = {
            let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
            let Some(pos) = guard.entries.iter().position(|e| e.record.id == id) else {
                return Err(ProxyError::NotFound(format!("Account `{id}` not found")));
            };
            let removed = guard.entries.remove(pos);
            let snapshot = build_persisted_store_snapshot(&guard);
            let active_proxies: HashSet<String> = guard
                .entries
                .iter()
                .filter_map(|e| e.record.proxy_url.clone())
                .collect();
            (removed.record.is_persisted(), snapshot, active_proxies)
        };

        if removed_was_persisted || self.config.accounts_file.exists() {
            save_store_atomic(&self.config.accounts_file, &store_snapshot)?;
        }
        drop(_save_guard);
        self.prune_unused_proxy_clients(&active_proxies);
        Ok(true)
    }

    fn prune_unused_proxy_clients(&self, active_proxies: &HashSet<String>) {
        let mut cache = self.client_cache.write().unwrap_or_else(|e| e.into_inner());
        cache.retain(|(proxy_opt, _), _| match proxy_opt {
            None => true,
            Some(url) => active_proxies.contains(url),
        });
    }

    /// Pick the highest-priority available account without advancing the round-robin counter
    /// (intended for background metadata requests such as model catalog refreshes).
    pub fn peek_healthiest_candidate(&self) -> Option<SelectedAccount> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let mut eligible: Vec<&AccountEntry> = guard
            .entries
            .iter()
            .filter(|e| e.metrics.is_available(e.record.enabled))
            .collect();
        eligible.sort_by(|a, b| {
            a.record
                .priority
                .cmp(&b.record.priority)
                .then_with(|| a.record.created_at.cmp(&b.record.created_at))
                .then_with(|| a.record.id.cmp(&b.record.id))
        });
        eligible.first().copied().map(entry_to_selected)
    }

    /// Select ordered candidate accounts for background metadata operations (such as model
    /// catalog refreshes) without advancing the round-robin counter.
    pub fn peek_candidates(&self) -> Result<Vec<SelectedAccount>, ProxyError> {
        self.select_candidates_inner(None, false)
    }

    /// Select ordered candidate accounts for an outbound request.
    ///
    /// - When `requested_account` is `Some`, matches strictly by `id` or case-insensitive `label`.
    /// - Otherwise orders eligible enabled accounts by `routing_strategy`.
    /// - If all enabled accounts are in cooldown (and none are healthy), returns cooled-down
    ///   accounts ordered by soonest cooldown expiry as a last-resort fallback.
    /// - If all enabled accounts have `auth_error` and their cooldown has expired, allows them
    ///   into last-resort fallback; otherwise returns `ProxyError::AuthFailed`.
    pub fn select_candidates(
        &self,
        requested_account: Option<&str>,
    ) -> Result<Vec<SelectedAccount>, ProxyError> {
        self.select_candidates_inner(requested_account, true)
    }

    fn select_candidates_inner(
        &self,
        requested_account: Option<&str>,
        advance_rr: bool,
    ) -> Result<Vec<SelectedAccount>, ProxyError> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());

        if let Some(target) = requested_account.map(str::trim).filter(|s| !s.is_empty()) {
            let entry = guard
                .entries
                .iter()
                .find(|e| e.record.id == target || e.record.label.eq_ignore_ascii_case(target))
                .ok_or_else(|| {
                    ProxyError::InvalidRequest(format!("Requested account `{target}` not found"))
                })?;
            if !entry.record.enabled {
                return Err(ProxyError::InvalidRequest(format!(
                    "Requested account `{}` is disabled",
                    entry.record.id
                )));
            }
            return Ok(vec![entry_to_selected(entry)]);
        }

        let enabled: Vec<&AccountEntry> =
            guard.entries.iter().filter(|e| e.record.enabled).collect();

        if enabled.is_empty() {
            return Err(ProxyError::AuthRequired(
                "No enabled Mistral accounts configured. Add an account via `miserable-proxy accounts add`, \
                 the Admin UI, or set `MISTRAL_VIBE_API_KEY`."
                    .to_owned(),
            ));
        }

        let now = Instant::now();
        let mut eligible: Vec<&AccountEntry> = Vec::new();
        let mut cooled_down: Vec<(&AccountEntry, Instant)> = Vec::new();
        let mut expired_auth_failed: Vec<&AccountEntry> = Vec::new();

        for entry in enabled {
            // Rotated/expired/revoked keys never recover, so they are skipped entirely rather
            // than retried through cooldown or last-resort fallback.
            if entry.metrics.permanent_failure_reason.is_some() {
                continue;
            }
            if entry.metrics.auth_failed {
                if entry
                    .metrics
                    .cooldown_until
                    .is_none_or(|until| now >= until)
                {
                    expired_auth_failed.push(entry);
                }
                continue;
            }
            if let Some(until) = entry.metrics.cooldown_until {
                if until > now {
                    cooled_down.push((entry, until));
                    continue;
                }
            }
            eligible.push(entry);
        }

        if !eligible.is_empty() {
            let ordered = match guard.routing_strategy {
                RoutingStrategy::RoundRobin => {
                    eligible.sort_by(|a, b| {
                        a.record
                            .priority
                            .cmp(&b.record.priority)
                            .then_with(|| a.record.created_at.cmp(&b.record.created_at))
                            .then_with(|| a.record.id.cmp(&b.record.id))
                    });
                    if advance_rr {
                        select_weighted_round_robin(&eligible, &self.rr_counter)
                    } else {
                        eligible.into_iter().map(entry_to_selected).collect()
                    }
                }
                RoutingStrategy::PriorityFailover => {
                    eligible.sort_by(|a, b| {
                        a.record
                            .priority
                            .cmp(&b.record.priority)
                            .then_with(|| a.record.created_at.cmp(&b.record.created_at))
                            .then_with(|| a.record.id.cmp(&b.record.id))
                    });
                    eligible.into_iter().map(entry_to_selected).collect()
                }
                RoutingStrategy::LeastUsed => {
                    eligible.sort_by(|a, b| {
                        let a_total = a.metrics.requests_ok.saturating_add(a.metrics.requests_err);
                        let b_total = b.metrics.requests_ok.saturating_add(b.metrics.requests_err);
                        a_total
                            .cmp(&b_total)
                            .then_with(|| a.record.priority.cmp(&b.record.priority))
                            .then_with(|| a.record.id.cmp(&b.record.id))
                    });
                    eligible.into_iter().map(entry_to_selected).collect()
                }
            };
            return Ok(ordered);
        }

        if !cooled_down.is_empty() {
            cooled_down.sort_by_key(|(_, until)| *until);
            return Ok(cooled_down
                .into_iter()
                .map(|(entry, _)| entry_to_selected(entry))
                .collect());
        }

        if !expired_auth_failed.is_empty() {
            expired_auth_failed.sort_by(|a, b| {
                a.record
                    .priority
                    .cmp(&b.record.priority)
                    .then_with(|| a.record.created_at.cmp(&b.record.created_at))
                    .then_with(|| a.record.id.cmp(&b.record.id))
            });
            return Ok(expired_auth_failed
                .into_iter()
                .map(entry_to_selected)
                .collect());
        }

        if guard
            .entries
            .iter()
            .any(|e| e.record.enabled && e.metrics.permanent_failure_reason.is_some())
        {
            return Err(ProxyError::AuthFailed(
                "All enabled Mistral accounts failed permanently (rotated/expired/revoked API keys). \
                 Update the account API key or re-enable the account."
                    .to_owned(),
            ));
        }

        Err(ProxyError::AuthFailed(
            "All enabled Mistral accounts have authentication errors. Update account API keys or clear cooldowns."
                .to_owned(),
        ))
    }

    /// Read the plan and budgets from `/v1/billing/*` for `account_id` (default: first enabled
    /// account). Billing is organization-wide, so one account represents the pool.
    pub async fn fetch_billing(
        &self,
        account_id: Option<&str>,
    ) -> Result<(AccountSummary, BillingRead), ProxyError> {
        let selected = {
            let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
            let entry = match account_id {
                Some(id) => guard.entries.iter().find(|e| e.record.id == id),
                None => guard.entries.iter().find(|e| e.record.enabled),
            }
            .ok_or_else(|| ProxyError::NotFound("No enabled Mistral account".to_owned()))?;
            entry_to_selected(entry)
        };

        let api_base = selected
            .api_base
            .clone()
            .unwrap_or_else(|| self.config.api_base.clone());
        let cred = self
            .resolve_account_credential(&selected, &api_base)
            .await?;
        let client = self.http_client_for(selected.proxy_url.as_deref(), cred.follow_redirects)?;
        let read = tokio::time::timeout(
            Duration::from_secs(10),
            billing::fetch_billing(&client, &api_base, &cred, &self.config.user_agent),
        )
        .await
        .map_err(|_| ProxyError::UpstreamTransport("billing read timed out".to_owned()))??;
        let summary = self
            .get_summary(&selected.id)
            .ok_or_else(|| ProxyError::NotFound(format!("Account `{}` not found", selected.id)))?;
        Ok((summary, read))
    }

    /// Resolve a `ResolvedCredential` for a selected account.
    pub async fn resolve_account_credential(
        &self,
        selected: &SelectedAccount,
        target_url: &str,
    ) -> Result<ResolvedCredential, ProxyError> {
        match &selected.auth {
            AccountAuth::ApiKey { api_key } => {
                Ok(make_api_key_credential(api_key, CredentialSource::CliFlag))
            }
            AccountAuth::OidcSession => self.auth.resolve_oidc(target_url).await,
        }
    }

    /// Notify an account of HTTP 401; refreshes OIDC sessions when applicable.
    pub async fn on_account_unauthorized(
        &self,
        selected: &SelectedAccount,
        observed_revision: &str,
    ) -> Result<bool, ProxyError> {
        match &selected.auth {
            AccountAuth::ApiKey { .. } => Ok(false),
            AccountAuth::OidcSession => self.auth.on_unauthorized(observed_revision).await,
        }
    }

    /// Record a successful upstream request on `account_id`.
    pub fn record_success(
        &self,
        account_id: &str,
        latency_ms: u64,
        status_code: u16,
        prompt_tokens: u64,
        completion_tokens: u64,
    ) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.entries.iter_mut().find(|e| e.record.id == account_id) {
            entry.metrics.requests_ok = entry.metrics.requests_ok.saturating_add(1);
            entry.metrics.prompt_tokens = entry.metrics.prompt_tokens.saturating_add(prompt_tokens);
            entry.metrics.completion_tokens = entry
                .metrics
                .completion_tokens
                .saturating_add(completion_tokens);
            entry.metrics.last_latency_ms = Some(latency_ms);
            entry.metrics.last_status_code = Some(status_code);
            entry.metrics.last_error = None;
            entry.metrics.cooldown_until = None;
            entry.metrics.auth_failed = false;
            entry.metrics.permanent_failure_reason = None;
            entry.metrics.consecutive_errors = 0;
        }
    }

    /// Add observed prompt/completion token counts onto `account_id` (e.g. after SSE completes).
    pub fn record_tokens(&self, account_id: &str, prompt_tokens: u64, completion_tokens: u64) {
        if prompt_tokens == 0 && completion_tokens == 0 {
            return;
        }
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.entries.iter_mut().find(|e| e.record.id == account_id) {
            entry.metrics.prompt_tokens = entry.metrics.prompt_tokens.saturating_add(prompt_tokens);
            entry.metrics.completion_tokens = entry
                .metrics
                .completion_tokens
                .saturating_add(completion_tokens);
        }
    }

    /// Record a failed upstream request on `account_id` and update cooldown / auth_failed state.
    pub fn record_failure(
        &self,
        account_id: &str,
        status_code: Option<u16>,
        retry_after: Option<Duration>,
        is_auth_error: bool,
        message: String,
    ) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.entries.iter_mut().find(|e| e.record.id == account_id) {
            let permanent =
                is_auth_error && status_code == Some(401) && is_permanent_key_failure(&message);

            entry.metrics.requests_err = entry.metrics.requests_err.saturating_add(1);
            entry.metrics.consecutive_errors = entry.metrics.consecutive_errors.saturating_add(1);
            entry.metrics.last_status_code = status_code;
            entry.metrics.last_error = Some(message);
            if permanent {
                entry.metrics.permanent_failure_reason = entry.metrics.last_error.clone();
            }

            let cooldown = if is_auth_error || status_code == Some(401) {
                entry.metrics.auth_failed = true;
                AUTH_ERROR_COOLDOWN
            } else if status_code == Some(429) {
                retry_after
                    .map(|d| d.max(Duration::from_secs(1)))
                    .unwrap_or(DEFAULT_RATE_LIMIT_COOLDOWN)
                    .min(MAX_RATE_LIMIT_COOLDOWN)
            } else {
                let exp = entry.metrics.consecutive_errors.saturating_sub(1).min(4);
                let secs = 5u64.saturating_mul(1u64 << exp).min(60);
                Duration::from_secs(secs)
            };

            entry.metrics.cooldown_until = Some(Instant::now() + cooldown);
        }
    }

    /// Clear any active cooldown or auth error state on `account_id`.
    pub fn clear_cooldown(&self, account_id: &str) -> Result<(), ProxyError> {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let entry = guard
            .entries
            .iter_mut()
            .find(|e| e.record.id == account_id)
            .ok_or_else(|| ProxyError::NotFound(format!("Account `{account_id}` not found")))?;
        entry.metrics.cooldown_until = None;
        entry.metrics.auth_failed = false;
        entry.metrics.permanent_failure_reason = None;
        entry.metrics.consecutive_errors = 0;
        entry.metrics.last_error = None;
        Ok(())
    }

    /// Return a cached `reqwest::Client` configured for `(proxy_url, follow_redirects)`.
    pub fn http_client_for(
        &self,
        proxy_url: Option<&str>,
        follow_redirects: bool,
    ) -> Result<reqwest::Client, ProxyError> {
        let key = (proxy_url.map(str::to_owned), follow_redirects);
        {
            let cache = self.client_cache.read().unwrap_or_else(|e| e.into_inner());
            if let Some(client) = cache.get(&key) {
                return Ok(client.clone());
            }
        }

        let client = build_http_client_with_proxy(
            self.config.timeout,
            &self.config,
            follow_redirects,
            proxy_url,
        )?;

        let mut cache = self.client_cache.write().unwrap_or_else(|e| e.into_inner());
        cache.insert(key, client.clone());
        Ok(client)
    }

    /// Test an account's credential and per-account proxy live against `/api/vibe/whoami`
    /// (falling back to `GET {api_base}/models`).
    pub async fn test_account(&self, id: &str) -> Result<AccountTestResult, ProxyError> {
        let selected = {
            let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
            let entry = guard
                .entries
                .iter()
                .find(|e| e.record.id == id)
                .ok_or_else(|| ProxyError::NotFound(format!("Account `{id}` not found")))?;
            entry_to_selected(entry)
        };

        let api_base = selected
            .api_base
            .clone()
            .unwrap_or_else(|| self.config.api_base.clone());
        let console_base = selected
            .console_base_url
            .clone()
            .unwrap_or_else(|| self.config.console_base_url.clone());

        let cred = self
            .resolve_account_credential(&selected, &api_base)
            .await?;
        let client = self.http_client_for(selected.proxy_url.as_deref(), cred.follow_redirects)?;

        let started = Instant::now();
        let whoami_res = tokio::time::timeout(
            Duration::from_secs(15),
            whoami::fetch_whoami(&client, &console_base, &cred, &self.config.user_agent),
        )
        .await;

        match whoami_res {
            Ok(Ok(info)) => {
                let latency_ms = started.elapsed().as_millis() as u64;
                let plan = format_whoami_plan(&info);
                self.update_account_metadata_after_whoami(
                    &selected.id,
                    plan.clone(),
                    info.workspace_name.clone(),
                    info.email.clone(),
                );
                self.record_success(&selected.id, latency_ms, 200, 0, 0);
                let account = self
                    .get_summary(&selected.id)
                    .ok_or_else(|| ProxyError::NotFound(format!("Account `{id}` not found")))?;
                return Ok(AccountTestResult {
                    ok: true,
                    latency_ms,
                    status_code: Some(200),
                    plan,
                    api_base_url: info.api_base_url,
                    error: None,
                    account,
                });
            }
            Ok(Err(
                ProxyError::UpstreamAuth { status, message }
                | ProxyError::UpstreamHttp {
                    status: status @ 403,
                    message,
                    ..
                },
            )) => {
                let latency_ms = started.elapsed().as_millis() as u64;
                // A refused account-context read does not invalidate the credential.
                if status == 401 {
                    self.record_failure(&selected.id, Some(status), None, true, message.clone());
                }
                let account = self
                    .get_summary(&selected.id)
                    .ok_or_else(|| ProxyError::NotFound(format!("Account `{id}` not found")))?;
                return Ok(AccountTestResult {
                    ok: false,
                    latency_ms,
                    status_code: Some(status),
                    plan: None,
                    api_base_url: None,
                    error: Some(message),
                    account,
                });
            }
            Ok(Err(whoami_err)) => {
                tracing::debug!(
                    account_id = %selected.id,
                    error = %whoami_err,
                    "whoami failed during account test; falling back to /v1/models"
                );
            }
            Err(_) => {
                tracing::debug!(
                    account_id = %selected.id,
                    "whoami timed out during account test; falling back to /v1/models"
                );
            }
        }

        // Fallback: probe `GET {api_base}/models` through the exact same per-account proxy client.
        let models_url = format!("{}/models", api_base.trim_end_matches('/'));
        let mut req = client
            .get(&models_url)
            .bearer_auth(&cred.bearer_token)
            .header(reqwest::header::USER_AGENT, &self.config.user_agent)
            .timeout(Duration::from_secs(15));
        for (k, v) in &cred.extra_headers {
            req = req.header(k.as_str(), v.as_str());
        }

        let probe_started = Instant::now();
        match req.send().await {
            Ok(resp) => {
                let latency_ms = probe_started.elapsed().as_millis() as u64;
                let status = resp.status();
                if status.is_success() {
                    self.record_success(&selected.id, latency_ms, status.as_u16(), 0, 0);
                    let account = self
                        .get_summary(&selected.id)
                        .ok_or_else(|| ProxyError::NotFound(format!("Account `{id}` not found")))?;
                    Ok(AccountTestResult {
                        ok: true,
                        latency_ms,
                        status_code: Some(status.as_u16()),
                        plan: account.plan.clone(),
                        api_base_url: Some(api_base),
                        error: None,
                        account,
                    })
                } else {
                    let body = resp.text().await.unwrap_or_default();
                    let (msg, _, _) = parse_upstream_error_body(&body);
                    let is_auth = status.as_u16() == 401;
                    self.record_failure(
                        &selected.id,
                        Some(status.as_u16()),
                        None,
                        is_auth,
                        msg.clone(),
                    );
                    let account = self
                        .get_summary(&selected.id)
                        .ok_or_else(|| ProxyError::NotFound(format!("Account `{id}` not found")))?;
                    Ok(AccountTestResult {
                        ok: false,
                        latency_ms,
                        status_code: Some(status.as_u16()),
                        plan: None,
                        api_base_url: None,
                        error: Some(msg),
                        account,
                    })
                }
            }
            Err(err) => {
                let latency_ms = probe_started.elapsed().as_millis() as u64;
                let msg = format!("Connection failed: {err}");
                self.record_failure(&selected.id, None, None, false, msg.clone());
                let account = self
                    .get_summary(&selected.id)
                    .ok_or_else(|| ProxyError::NotFound(format!("Account `{id}` not found")))?;
                Ok(AccountTestResult {
                    ok: false,
                    latency_ms,
                    status_code: None,
                    plan: None,
                    api_base_url: None,
                    error: Some(msg),
                    account,
                })
            }
        }
    }

    fn update_account_metadata_after_whoami(
        &self,
        id: &str,
        plan: Option<String>,
        workspace_name: Option<String>,
        email: Option<String>,
    ) {
        let _save_guard = self.save_lock.lock().unwrap_or_else(|e| e.into_inner());
        let persist_snapshot = {
            let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = guard.entries.iter_mut().find(|e| e.record.id == id) else {
                return;
            };
            let mut changed = false;
            if plan.is_some() && entry.record.plan != plan {
                entry.record.plan = plan;
                changed = true;
            }
            if workspace_name.is_some() && entry.record.workspace_name != workspace_name {
                entry.record.workspace_name = workspace_name;
                changed = true;
            }
            if email.is_some() && entry.record.email != email {
                entry.record.email = email;
                changed = true;
            }
            if changed && entry.record.is_persisted() {
                Some(build_persisted_store_snapshot(&guard))
            } else {
                None
            }
        };

        if let Some(snapshot) = persist_snapshot {
            if let Err(err) = save_store_atomic(&self.config.accounts_file, &snapshot) {
                tracing::debug!(error = %err, "failed to persist whoami metadata update");
            }
        }
    }
}

fn select_weighted_round_robin(
    eligible: &[&AccountEntry],
    counter: &AtomicUsize,
) -> Vec<SelectedAccount> {
    let mut wheel: Vec<usize> = Vec::new();
    for (idx, entry) in eligible.iter().enumerate() {
        let slots = entry.record.weight.clamp(1, MAX_WEIGHT_SLOTS);
        for _ in 0..slots {
            wheel.push(idx);
        }
    }

    if wheel.is_empty() {
        return Vec::new();
    }

    let start = counter.fetch_add(1, Ordering::Relaxed) % wheel.len();
    let mut seen = HashSet::with_capacity(eligible.len());
    let mut ordered = Vec::with_capacity(eligible.len());

    for offset in 0..wheel.len() {
        let entry_idx = wheel[(start + offset) % wheel.len()];
        if seen.insert(entry_idx) {
            ordered.push(entry_to_selected(eligible[entry_idx]));
            if ordered.len() == eligible.len() {
                break;
            }
        }
    }

    ordered
}

fn entry_to_selected(entry: &AccountEntry) -> SelectedAccount {
    SelectedAccount {
        id: entry.record.id.clone(),
        label: entry.record.label.clone(),
        auth: entry.record.auth.clone(),
        proxy_url: entry.record.proxy_url.clone(),
        api_base: entry.record.api_base.clone(),
        console_base_url: entry.record.console_base_url.clone(),
    }
}

fn entry_to_summary(entry: &AccountEntry) -> AccountSummary {
    let r = &entry.record;
    let m = &entry.metrics;
    AccountSummary {
        id: r.id.clone(),
        label: r.label.clone(),
        kind: r.auth.kind_str().to_owned(),
        enabled: r.enabled,
        priority: r.priority,
        weight: r.weight.max(1),
        key_preview: r.auth.key_preview(),
        proxy_url_display: r.proxy_url.as_deref().map(redact_proxy_url),
        has_proxy: r.proxy_url.is_some(),
        api_base: r.api_base.clone(),
        console_base_url: r.console_base_url.clone(),
        source: r.source.clone(),
        plan: r.plan.clone(),
        workspace_name: r.workspace_name.clone(),
        email: r.email.clone(),
        health: m.health_status(r.enabled).to_owned(),
        cooldown_remaining_secs: m.cooldown_remaining_secs(),
        permanent_failure_reason: m.permanent_failure_reason.clone(),
        last_error: m.last_error.clone(),
        last_status_code: m.last_status_code,
        last_latency_ms: m.last_latency_ms,
        requests_ok: m.requests_ok,
        requests_err: m.requests_err,
        prompt_tokens: m.prompt_tokens,
        completion_tokens: m.completion_tokens,
        created_at: r.created_at.clone(),
    }
}

/// Whether an upstream 401 body says the API key was rotated, expired, or revoked.
///
/// Those keys can never recover, so the account is permanently failed instead of retried.
pub fn is_permanent_key_failure(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    let mentions_key = lower.contains("key") || lower.contains("token");
    mentions_key
        && (lower.contains("rotated") || lower.contains("expired") || lower.contains("revoked"))
}

fn build_persisted_store_snapshot(inner: &PoolInner) -> AccountStoreFile {
    AccountStoreFile {
        version: ACCOUNT_STORE_VERSION,
        routing_strategy: inner.routing_strategy,
        accounts: inner
            .entries
            .iter()
            .filter(|e| e.record.is_persisted())
            .map(|e| e.record.clone())
            .collect(),
    }
}

fn normalize_optional_proxy(raw: Option<String>) -> Result<Option<String>, ProxyError> {
    match raw {
        None => Ok(None),
        Some(val) if val.trim().is_empty() => Ok(None),
        Some(val) => Ok(Some(validate_proxy_url(&val)?)),
    }
}

fn normalize_optional_http_url(
    raw: Option<String>,
    field_name: &str,
) -> Result<Option<String>, ProxyError> {
    match raw {
        None => Ok(None),
        Some(val) if val.trim().is_empty() => Ok(None),
        Some(val) => Ok(Some(validate_http_base_url(&val, field_name)?)),
    }
}

async fn seed_ephemeral_accounts(config: &ProxyConfig, auth: &AuthManager) -> Vec<AccountRecord> {
    // 1. Multi-key env vars (`MISERABLE_PROXY_ACCOUNTS` or `MISTRAL_VIBE_API_KEYS`).
    for var in ["MISERABLE_PROXY_ACCOUNTS", "MISTRAL_VIBE_API_KEYS"] {
        if let Ok(raw) = std::env::var(var) {
            let parsed = parse_env_account_list(&raw);
            if !parsed.is_empty() {
                return parsed
                    .into_iter()
                    .enumerate()
                    .map(|(idx, (api_key, proxy_url))| AccountRecord {
                        id: format!("env_{}", idx + 1),
                        label: format!("Env Account {}", idx + 1),
                        auth: AccountAuth::ApiKey { api_key },
                        enabled: true,
                        priority: 100 + u32::try_from(idx).unwrap_or(0),
                        weight: 1,
                        proxy_url,
                        api_base: None,
                        console_base_url: None,
                        source: "env_seed".to_owned(),
                        plan: None,
                        workspace_name: None,
                        email: None,
                        created_at: Utc::now().to_rfc3339(),
                    })
                    .collect();
            }
        }
    }

    // 2. Fallback to existing AuthManager resolution (CLI flag, env, .env, $VIBE_HOME/.env, keyring, OIDC).
    let Ok(cred) = auth.resolve(&config.api_base).await else {
        return Vec::new();
    };

    let source = match cred.source {
        CredentialSource::CliFlag | CredentialSource::EnvVar(_) => "env_seed",
        CredentialSource::LocalDotEnv { .. } | CredentialSource::VibeDotEnv { .. } => "dotenv_seed",
        CredentialSource::OsKeyring { .. } | CredentialSource::OidcSession => "keyring_seed",
    };

    let auth_entry = match cred.kind {
        CredentialKind::ApiKey => AccountAuth::ApiKey {
            api_key: cred.bearer_token,
        },
        CredentialKind::OidcIdToken => AccountAuth::OidcSession,
    };

    vec![AccountRecord {
        id: "default".to_owned(),
        label: "Default".to_owned(),
        auth: auth_entry,
        enabled: true,
        priority: 100,
        weight: 1,
        proxy_url: None,
        api_base: None,
        console_base_url: None,
        source: source.to_owned(),
        plan: None,
        workspace_name: None,
        email: None,
        created_at: Utc::now().to_rfc3339(),
    }]
}

/// Format a human-readable plan label from a `WhoAmIResult`.
pub fn format_whoami_plan(info: &whoami::WhoAmIResult) -> Option<String> {
    if let Some(user_plan) = info.user_plan.as_deref().filter(|s| !s.is_empty()) {
        return Some(user_plan.to_owned());
    }
    match (info.plan_type.as_deref(), info.plan_name.as_deref()) {
        (Some(pt), Some(pn)) => {
            whoami::derive_user_plan(pt, pn).or_else(|| Some(format!("{pt}/{pn}")))
        }
        (Some(pt), None) => whoami::derive_user_plan(pt, "").or_else(|| Some(pt.to_owned())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_pool_with_temp_store() -> (tempfile::TempDir, AccountPool) {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut cfg = ProxyConfig::load_default();
        cfg.vibe_home = dir.path().join("vibe_home");
        cfg.accounts_file = dir.path().join("accounts.json");
        cfg.explicit_api_key = None;
        cfg.env_file = None;
        cfg.oidc_enabled = false;
        let auth = Arc::new(AuthManager::new(cfg.clone()).expect("auth"));
        let pool = AccountPool::empty(cfg, auth);
        (dir, pool)
    }

    fn make_input(label: &str, key: &str, priority: u32, weight: u32) -> NewAccountInput {
        NewAccountInput {
            label: label.to_owned(),
            api_key: key.to_owned(),
            proxy_url: None,
            api_base: None,
            console_base_url: None,
            priority: Some(priority),
            weight: Some(weight),
            enabled: Some(true),
            plan: None,
            workspace_name: None,
            email: None,
        }
    }

    #[test]
    fn round_robin_priority_and_least_used_strategies_work() {
        let (_dir, pool) = test_pool_with_temp_store();
        let a = pool
            .add_account(make_input("Alpha", "sk-alpha-1111111111", 20, 1))
            .expect("add a");
        let b = pool
            .add_account(make_input("Beta", "sk-beta-2222222222", 10, 1))
            .expect("add b");
        let c = pool
            .add_account(make_input("Gamma", "sk-gamma-3333333333", 30, 1))
            .expect("add c");

        // RoundRobin rotates across sorted order (Beta(10), Alpha(20), Gamma(30))
        let first = pool.select_candidates(None).expect("rr1");
        let second = pool.select_candidates(None).expect("rr2");
        let third = pool.select_candidates(None).expect("rr3");
        assert_eq!(first[0].id, b.id);
        assert_eq!(second[0].id, a.id);
        assert_eq!(third[0].id, c.id);

        // PriorityFailover always picks lowest priority (Beta=10, Alpha=20, Gamma=30)
        pool.set_routing_strategy(RoutingStrategy::PriorityFailover)
            .expect("set priority");
        let pri = pool.select_candidates(None).expect("pri");
        assert_eq!(
            pri.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            vec![b.id.as_str(), a.id.as_str(), c.id.as_str()]
        );

        // LeastUsed picks account with fewest total requests
        pool.set_routing_strategy(RoutingStrategy::LeastUsed)
            .expect("set least");
        pool.record_success(&b.id, 10, 200, 5, 5);
        pool.record_success(&b.id, 10, 200, 5, 5);
        pool.record_success(&a.id, 10, 200, 5, 5);
        let lu = pool.select_candidates(None).expect("least used");
        assert_eq!(lu[0].id, c.id);
        assert_eq!(lu[1].id, a.id);
        assert_eq!(lu[2].id, b.id);

        // Explicit account header matches by id or case-insensitive label
        let by_id = pool.select_candidates(Some(&a.id)).expect("by id");
        assert_eq!(by_id.len(), 1);
        assert_eq!(by_id[0].id, a.id);

        let by_label = pool.select_candidates(Some("gamma")).expect("by label");
        assert_eq!(by_label.len(), 1);
        assert_eq!(by_label[0].id, c.id);
    }

    #[test]
    fn cooldown_and_auth_error_failover_and_last_resort_fallback() {
        let (_dir, pool) = test_pool_with_temp_store();
        pool.set_routing_strategy(RoutingStrategy::PriorityFailover)
            .expect("set");
        let a = pool
            .add_account(make_input("A", "sk-aaa-1111111111", 10, 1))
            .expect("add a");
        let b = pool
            .add_account(make_input("B", "sk-bbb-2222222222", 20, 1))
            .expect("add b");

        // Put A into 429 cooldown -> B becomes sole eligible candidate
        pool.record_failure(
            &a.id,
            Some(429),
            Some(Duration::from_secs(60)),
            false,
            "rate limited".to_owned(),
        );
        assert_eq!(pool.get_summary(&a.id).expect("a").health, "cooldown");
        let cands = pool.select_candidates(None).expect("cands");
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].id, b.id);

        // Put B into a shorter 429 cooldown -> last-resort fallback returns B first (expires sooner)
        pool.record_failure(
            &b.id,
            Some(429),
            Some(Duration::from_secs(5)),
            false,
            "rate limited".to_owned(),
        );
        let fallback = pool.select_candidates(None).expect("fallback");
        assert_eq!(fallback[0].id, b.id);

        // Mark both as auth_error -> clear AuthFailed error
        pool.record_failure(&a.id, Some(401), None, true, "bad key".to_owned());
        pool.record_failure(&b.id, Some(401), None, true, "bad key".to_owned());
        assert_eq!(pool.get_summary(&a.id).expect("a").health, "auth_error");
        assert!(matches!(
            pool.select_candidates(None),
            Err(ProxyError::AuthFailed(_))
        ));

        // Clearing cooldown restores A
        pool.clear_cooldown(&a.id).expect("clear");
        let restored = pool.select_candidates(None).expect("restored");
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].id, a.id);
    }

    #[tokio::test]
    async fn empty_store_seeds_ephemeral_account_without_writing_dotenv_secret() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dotenv_path = dir.path().join("custom.env");
        crate::auth::dotenv::upsert_dotenv_var(
            &dotenv_path,
            "MISTRAL_API_KEY",
            "sk-dotenv-secret-do-not-save",
        )
        .expect("write dotenv");

        let mut cfg = ProxyConfig::load_default();
        cfg.vibe_home = dir.path().join("vibe_home");
        cfg.accounts_file = dir.path().join("accounts.json");
        cfg.env_file = Some(dotenv_path);
        cfg.explicit_api_key = None;
        cfg.oidc_enabled = false;

        let auth = Arc::new(AuthManager::new(cfg.clone()).expect("auth"));
        // Use explicit key in config so ambient env vars cannot interfere with this unit test.
        let mut cfg_explicit = cfg.clone();
        cfg_explicit.explicit_api_key = Some("sk-ephemeral-seed-99999".to_owned());
        let auth_explicit = Arc::new(AuthManager::new(cfg_explicit.clone()).expect("auth"));

        let pool = AccountPool::load_or_seed(cfg_explicit.clone(), auth_explicit)
            .await
            .expect("load_or_seed");
        let list = pool.list_summaries();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "default");
        assert_eq!(list[0].source, "env_seed");
        assert!(!cfg_explicit.accounts_file.exists());

        // Even after changing routing strategy, ephemeral seed secret is NOT written to accounts.json!
        pool.set_routing_strategy(RoutingStrategy::LeastUsed)
            .expect("save strategy");
        let saved = std::fs::read_to_string(&cfg_explicit.accounts_file).expect("read saved");
        assert!(!saved.contains("sk-ephemeral-seed-99999"));
        assert!(!saved.contains("sk-dotenv-secret-do-not-save"));

        // Toggling or editing an ephemeral account without a new api_key must NOT leak its secret to disk!
        let toggled = pool
            .update_account(
                "default",
                UpdateAccountInput {
                    enabled: Some(false),
                    label: Some("Toggled Ephemeral".to_owned()),
                    ..UpdateAccountInput::default()
                },
            )
            .expect("toggle ephemeral");
        assert!(!toggled.enabled);
        assert_eq!(toggled.source, "env_seed");
        let saved_after_toggle =
            std::fs::read_to_string(&cfg_explicit.accounts_file).expect("read saved");
        assert!(!saved_after_toggle.contains("sk-ephemeral-seed-99999"));
        assert!(!saved_after_toggle.contains("Toggled Ephemeral"));

        // Explicitly supplying a new api_key promotes the account to the persisted store.
        let promoted = pool
            .update_account(
                "default",
                UpdateAccountInput {
                    api_key: Some("sk-explicit-new-persisted-key".to_owned()),
                    ..UpdateAccountInput::default()
                },
            )
            .expect("promote ephemeral");
        assert_eq!(promoted.source, "store");
        let saved_after_promote =
            std::fs::read_to_string(&cfg_explicit.accounts_file).expect("read saved");
        assert!(saved_after_promote.contains("sk-explicit-new-persisted-key"));
        assert!(!saved_after_promote.contains("sk-ephemeral-seed-99999"));
        drop(auth);
    }

    #[test]
    fn redacted_proxy_password_update_preserves_real_password_and_prunes_client_cache() {
        let (_dir, pool) = test_pool_with_temp_store();
        let real_proxy = "socks5h://alice:RealSecretPass42@127.0.0.1:1080";
        let acc = pool
            .add_account(NewAccountInput {
                label: "Proxied".to_owned(),
                api_key: "sk-proxied-1111111111".to_owned(),
                proxy_url: Some(real_proxy.to_owned()),
                api_base: None,
                console_base_url: None,
                priority: Some(10),
                weight: Some(1),
                enabled: Some(true),
                plan: None,
                workspace_name: None,
                email: None,
            })
            .expect("add");

        // Warm client cache for this proxy.
        let _ = pool
            .http_client_for(Some(real_proxy), true)
            .expect("client");
        assert!(pool
            .client_cache
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&(Some(real_proxy.to_owned()), true)));

        // Re-submitting the redacted display URL must keep the real password intact.
        let redacted = acc.proxy_url_display.clone().expect("redacted display");
        assert_eq!(redacted, "socks5h://alice:***@127.0.0.1:1080");
        pool.update_account(
            &acc.id,
            UpdateAccountInput {
                proxy_url: Some(redacted),
                ..UpdateAccountInput::default()
            },
        )
        .expect("update with redacted");

        let selected = pool.select_candidates(Some(&acc.id)).expect("select");
        assert_eq!(selected[0].proxy_url.as_deref(), Some(real_proxy));

        // Clearing proxy removes the old proxy entry from client_cache.
        pool.update_account(
            &acc.id,
            UpdateAccountInput {
                proxy_url: Some(String::new()),
                ..UpdateAccountInput::default()
            },
        )
        .expect("clear proxy");
        assert!(!pool
            .client_cache
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&(Some(real_proxy.to_owned()), true)));
    }

    #[test]
    fn auth_failed_account_recovers_as_last_resort_after_cooldown_expiry() {
        let (_dir, pool) = test_pool_with_temp_store();
        let a = pool
            .add_account(make_input("Solo", "sk-solo-1111111111", 10, 1))
            .expect("add");

        pool.record_failure(&a.id, Some(401), None, true, "unauthorized".to_owned());
        assert_eq!(
            pool.get_summary(&a.id).expect("summary").health,
            "auth_error"
        );
        // While active cooldown has not expired, selection returns AuthFailed.
        assert!(matches!(
            pool.select_candidates(None),
            Err(ProxyError::AuthFailed(_))
        ));

        // Simulate cooldown expiry: account becomes eligible as last-resort fallback.
        {
            let mut guard = pool.inner.write().unwrap_or_else(|e| e.into_inner());
            guard.entries[0].metrics.cooldown_until =
                Instant::now().checked_sub(Duration::from_secs(1));
        }

        let fallback = pool
            .select_candidates(None)
            .expect("expired auth_failed should enter last-resort fallback");
        assert_eq!(fallback.len(), 1);
        assert_eq!(fallback[0].id, a.id);

        // Recording success clears auth_failed and restores healthy status.
        pool.record_success(&a.id, 15, 200, 10, 5);
        let recovered = pool.get_summary(&a.id).expect("recovered");
        assert_eq!(recovered.health, "healthy");
        assert_eq!(recovered.cooldown_remaining_secs, 0);
    }

    #[test]
    fn rotated_key_permanently_fails_account_and_failover_skips_it() {
        let (_dir, pool) = test_pool_with_temp_store();
        pool.set_routing_strategy(RoutingStrategy::PriorityFailover)
            .expect("set");
        let a = pool
            .add_account(make_input("A", "sk-aaa-1111111111", 10, 1))
            .expect("add a");
        let b = pool
            .add_account(make_input("B", "sk-bbb-2222222222", 20, 1))
            .expect("add b");

        let rotated = "Your API key was rotated on 2026-11-27.";
        pool.record_failure(&a.id, Some(401), None, true, rotated.to_owned());

        let summary = pool.get_summary(&a.id).expect("a summary");
        assert_eq!(summary.health, "permanent_failure");
        assert_eq!(summary.permanent_failure_reason.as_deref(), Some(rotated));
        assert_eq!(pool.stats().accounts_usable, 1);

        // Failover skips the higher-priority permanently failed account.
        let candidates = pool.select_candidates(None).expect("candidates");
        assert_eq!(
            candidates.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            vec![b.id.as_str()]
        );

        // It is not offered as a last-resort fallback either.
        pool.record_failure(
            &b.id,
            Some(429),
            Some(Duration::from_secs(60)),
            false,
            "rate limited".to_owned(),
        );
        let fallback = pool.select_candidates(None).expect("fallback");
        assert_eq!(
            fallback.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            vec![b.id.as_str()]
        );

        // Updating the key clears the permanent failure.
        pool.update_account(
            &a.id,
            UpdateAccountInput {
                api_key: Some("sk-aaa-rotated-replacement".to_owned()),
                ..UpdateAccountInput::default()
            },
        )
        .expect("update key");
        let restored = pool.get_summary(&a.id).expect("a restored");
        assert_eq!(restored.health, "untested");
        assert!(restored.permanent_failure_reason.is_none());
        let candidates = pool.select_candidates(None).expect("restored candidates");
        assert!(candidates.iter().any(|c| c.id == a.id));
    }

    #[test]
    fn generic_401_still_uses_cooldown_instead_of_permanent_failure() {
        let (_dir, pool) = test_pool_with_temp_store();
        let a = pool
            .add_account(make_input("A", "sk-aaa-1111111111", 10, 1))
            .expect("add");

        pool.record_failure(&a.id, Some(401), None, true, "invalid api key".to_owned());
        let summary = pool.get_summary(&a.id).expect("summary");
        assert_eq!(summary.health, "auth_error");
        assert!(summary.permanent_failure_reason.is_none());
        assert!(summary.cooldown_remaining_secs > 0);

        // Expired cooldown brings the account back as last-resort fallback (legacy behavior).
        {
            let mut guard = pool.inner.write().unwrap_or_else(|e| e.into_inner());
            guard.entries[0].metrics.cooldown_until =
                Instant::now().checked_sub(Duration::from_secs(1));
        }
        let fallback = pool.select_candidates(None).expect("fallback");
        assert_eq!(fallback[0].id, a.id);
    }
}
