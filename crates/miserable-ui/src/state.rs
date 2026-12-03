//! Application state, user actions, API orchestration, and deterministic scene fixtures.

use std::fmt;

use rune::{AppHandle, ColorScheme, TextEdit, Tx};

use crate::api::{
    self, AccountSummary, AccountsListResponse, AdminOverviewResponse, BrowserLoginStartRequest,
    BrowserLoginStartResponse, BrowserLoginStatusResponse, ClientConfig, CreateAccountRequest,
    DeleteAccountResponse, HttpMethod, ModelEntry, ModelsListResponse, ModelsRefreshResponse,
    PiConfigResponse, TestAccountResponse, UpdateAccountRequest, UpdateSettingsRequest,
    UsageBudget, UsageResponse, WritePiConfigRequest, WritePiConfigResponse,
};

/// How often the background tick re-reads the plan allowance.
const USAGE_POLL_SECS: f64 = 60.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavSection {
    Accounts,
    Models,
    PiSetup,
    Settings,
}

impl NavSection {
    pub const ALL: [NavSection; 4] = [
        NavSection::Accounts,
        NavSection::Models,
        NavSection::PiSetup,
        NavSection::Settings,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Self::Accounts => "Accounts & Proxies",
            Self::Models => "Model Catalog",
            Self::PiSetup => "Pi Integration",
            Self::Settings => "Connection & Settings",
        }
    }

    pub fn nav_label(self) -> &'static str {
        match self {
            Self::Accounts => "Accounts",
            Self::Models => "Models",
            Self::PiSetup => "Pi Setup",
            Self::Settings => "Settings",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Accounts => "nav-accounts",
            Self::Models => "nav-models",
            Self::PiSetup => "nav-pi-setup",
            Self::Settings => "nav-settings",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoutingStrategy {
    RoundRobin,
    PriorityFailover,
    LeastUsed,
}

impl RoutingStrategy {
    pub const LABELS: [&'static str; 3] = ["Round Robin", "Priority Failover", "Least Used"];

    pub fn from_api(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "priority_failover" | "priority-failover" | "priority" => Self::PriorityFailover,
            "least_used" | "least-used" => Self::LeastUsed,
            _ => Self::RoundRobin,
        }
    }

    pub fn as_api(self) -> &'static str {
        match self {
            Self::RoundRobin => "round_robin",
            Self::PriorityFailover => "priority_failover",
            Self::LeastUsed => "least_used",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::RoundRobin => "Round Robin",
            Self::PriorityFailover => "Priority Failover",
            Self::LeastUsed => "Least Used",
        }
    }

    pub fn index(self) -> usize {
        match self {
            Self::RoundRobin => 0,
            Self::PriorityFailover => 1,
            Self::LeastUsed => 2,
        }
    }

    pub fn from_index(index: usize) -> Self {
        match index {
            1 => Self::PriorityFailover,
            2 => Self::LeastUsed,
            _ => Self::RoundRobin,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectionState {
    Connecting,
    Online,
    Offline(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BannerKind {
    Success,
    Error,
    Info,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Banner {
    pub kind: BannerKind,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AccountDialogMode {
    Create,
    Edit(String),
}

#[derive(Clone)]
pub struct AccountForm {
    pub mode: AccountDialogMode,
    pub label: TextEdit,
    pub api_key: TextEdit,
    pub proxy_url: TextEdit,
    /// Redacted proxy display string loaded when opening Edit, used to avoid overwriting
    /// stored proxy credentials with literal `***` when the user leaves the proxy field untouched.
    pub initial_proxy_display: Option<String>,
    pub api_base: TextEdit,
    pub console_base_url: TextEdit,
    pub priority: TextEdit,
    pub weight: TextEdit,
    pub enabled: bool,
    pub error: Option<String>,
    pub submitting: bool,
}

impl fmt::Debug for AccountForm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccountForm")
            .field("mode", &self.mode)
            .field("label", &self.label.text)
            .field("api_key", &"[REDACTED]")
            .field("proxy_url", &"[REDACTED]")
            .field("initial_proxy_display", &self.initial_proxy_display)
            .field("api_base", &self.api_base.text)
            .field("console_base_url", &self.console_base_url.text)
            .field("priority", &self.priority.text)
            .field("weight", &self.weight.text)
            .field("enabled", &self.enabled)
            .field("error", &self.error)
            .field("submitting", &self.submitting)
            .finish()
    }
}

impl AccountForm {
    pub fn new_create() -> Self {
        Self {
            mode: AccountDialogMode::Create,
            label: TextEdit::new(""),
            api_key: TextEdit::new(""),
            proxy_url: TextEdit::new(""),
            initial_proxy_display: None,
            api_base: TextEdit::new(""),
            console_base_url: TextEdit::new(""),
            priority: TextEdit::new("100"),
            weight: TextEdit::new("1"),
            enabled: true,
            error: None,
            submitting: false,
        }
    }

    pub fn new_edit(account: &AccountSummary) -> Self {
        let initial_proxy = account.proxy_url_display.clone();
        Self {
            mode: AccountDialogMode::Edit(account.id.clone()),
            label: TextEdit::new(&account.label),
            api_key: TextEdit::new(""),
            proxy_url: TextEdit::new(initial_proxy.as_deref().unwrap_or("")),
            initial_proxy_display: initial_proxy,
            api_base: TextEdit::new(account.api_base.as_deref().unwrap_or("")),
            console_base_url: TextEdit::new(account.console_base_url.as_deref().unwrap_or("")),
            priority: TextEdit::new(account.priority.to_string()),
            weight: TextEdit::new(account.weight.to_string()),
            enabled: account.enabled,
            error: None,
            submitting: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BrowserLoginState {
    Idle,
    Starting,
    Waiting {
        session_id: String,
        sign_in_url: String,
        expires_in_secs: u64,
        poll_in_flight: bool,
        next_poll_due: Option<u64>,
    },
    Failed(String),
}

pub struct AppState {
    pub nav: NavSection,
    pub appearance: ColorScheme,
    pub handle: Option<AppHandle<AppState>>,
    pub server_url: TextEdit,
    pub proxy_api_key: TextEdit,
    pub connection: ConnectionState,
    pub overview: AdminOverviewResponse,
    pub accounts: Vec<AccountSummary>,
    pub models: Vec<ModelEntry>,
    pub model_search: TextEdit,
    pub pi_provider: TextEdit,
    pub pi_base_url: TextEdit,
    pub pi_api_key: TextEdit,
    pub pi_dynamic: bool,
    pub pi_default_path: String,
    pub pi_pretty_json: String,
    pub default_model_input: TextEdit,
    pub account_dialog_open: bool,
    pub account_form: AccountForm,
    pub delete_confirm: Option<(String, String)>,
    pub testing_account_id: Option<String>,
    pub refreshing: bool,
    pub refreshing_models: bool,
    pub writing_pi: bool,
    pub saving_settings: bool,
    pub browser_login: BrowserLoginState,
    pub banner: Option<Banner>,
    pub request_seq: u64,
    pub poll_clock_secs: f64,
    pub usage: Option<UsageResponse>,
    pub usage_loading: bool,
    pub usage_error: Option<String>,
    pub usage_due_secs: f64,
}

impl Default for AppState {
    fn default() -> Self {
        let server = api::default_server_url();
        let bearer = api::default_bearer_token();
        let openai_base = format!("{}/v1", server.trim_end_matches('/'));
        let mut state = Self {
            nav: NavSection::Accounts,
            appearance: ColorScheme::System,
            handle: None,
            server_url: TextEdit::new(&server),
            proxy_api_key: TextEdit::new(&bearer),
            connection: ConnectionState::Connecting,
            overview: AdminOverviewResponse {
                service: "miserable-proxy".into(),
                version: "0.1.0".into(),
                vibe_version: String::new(),
                license: "Apache-2.0".into(),
                listen_url: server.clone(),
                openai_base_url: openai_base.clone(),
                default_api_base: "https://api.mistral.ai".into(),
                routing_strategy: "round_robin".into(),
                normalize_tool_call_ids: true,
                ..AdminOverviewResponse::default()
            },
            accounts: Vec::new(),
            models: Vec::new(),
            model_search: TextEdit::new(""),
            pi_provider: TextEdit::new("mistral-vibe"),
            pi_base_url: TextEdit::new(&openai_base),
            pi_api_key: TextEdit::new("miserable-proxy"),
            pi_dynamic: false,
            pi_default_path: "~/.pi/agent/models.json".into(),
            pi_pretty_json: String::new(),
            default_model_input: TextEdit::new(""),
            account_dialog_open: false,
            account_form: AccountForm::new_create(),
            delete_confirm: None,
            testing_account_id: None,
            refreshing: false,
            refreshing_models: false,
            writing_pi: false,
            saving_settings: false,
            browser_login: BrowserLoginState::Idle,
            banner: None,
            request_seq: 0,
            poll_clock_secs: 0.0,
            usage: None,
            usage_loading: false,
            usage_error: None,
            usage_due_secs: 0.0,
        };
        state.rebuild_local_pi_preview();
        state
    }
}

impl AppState {
    pub fn with_handle(handle: AppHandle<AppState>) -> Self {
        Self {
            handle: Some(handle),
            ..Self::default()
        }
    }

    pub fn client_config(&self) -> ClientConfig {
        ClientConfig {
            base_url: self.server_url.text.trim().trim_end_matches('/').to_owned(),
            bearer_token: self.proxy_api_key.text.trim().to_owned(),
        }
    }

    pub fn routing_strategy(&self) -> RoutingStrategy {
        RoutingStrategy::from_api(&self.overview.routing_strategy)
    }

    pub fn set_banner(&mut self, kind: BannerKind, message: impl Into<String>) {
        self.banner = Some(Banner {
            kind,
            message: message.into(),
        });
    }

    pub fn clear_banner(&mut self) {
        self.banner = None;
    }

    pub fn set_appearance(&mut self, scheme: ColorScheme, tx: &mut Tx) {
        self.appearance = scheme;
        tx.set_color_scheme(scheme);
        if let Some(handle) = &self.handle {
            handle.set_color_scheme(scheme);
        }
    }

    pub fn select_nav(&mut self, section: NavSection) {
        self.nav = section;
        if section == NavSection::PiSetup && self.handle.is_some() {
            self.fetch_pi_config();
        }
    }

    pub fn open_add_account(&mut self) {
        self.account_form = AccountForm::new_create();
        self.account_dialog_open = true;
        self.browser_login = BrowserLoginState::Idle;
    }

    pub fn open_edit_account(&mut self, id: &str) {
        if let Some(acc) = self.accounts.iter().find(|a| a.id == id) {
            self.account_form = AccountForm::new_edit(acc);
            self.account_dialog_open = true;
            self.browser_login = BrowserLoginState::Idle;
        }
    }

    pub fn close_account_dialog(&mut self) {
        self.account_dialog_open = false;
        self.account_form = AccountForm::new_create();
        self.browser_login = BrowserLoginState::Idle;
    }

    pub fn request_delete_account(&mut self, id: String, label: String) {
        self.delete_confirm = Some((id, label));
    }

    pub fn cancel_delete_account(&mut self) {
        self.delete_confirm = None;
    }

    pub fn total_tokens(&self) -> u64 {
        self.overview
            .total_prompt_tokens
            .saturating_add(self.overview.total_completion_tokens)
    }

    pub fn filtered_models(&self) -> Vec<&ModelEntry> {
        let q = self.model_search.text.trim().to_ascii_lowercase();
        if q.is_empty() {
            return self.models.iter().collect();
        }
        self.models
            .iter()
            .filter(|m| {
                m.id.to_ascii_lowercase().contains(&q)
                    || m.display_name.to_ascii_lowercase().contains(&q)
                    || m.publisher.to_ascii_lowercase().contains(&q)
                    || m.aliases
                        .iter()
                        .any(|a| a.to_ascii_lowercase().contains(&q))
            })
            .collect()
    }

    pub fn rebuild_local_pi_preview(&mut self) {
        let provider = {
            let t = self.pi_provider.text.trim();
            if t.is_empty() { "mistral-vibe" } else { t }
        };
        let base_url = {
            let t = self.pi_base_url.text.trim().trim_end_matches('/');
            if t.is_empty() {
                "http://127.0.0.1:8787/v1"
            } else {
                t
            }
        };
        let api_key = {
            let t = self.pi_api_key.text.trim();
            if t.is_empty() { "miserable-proxy" } else { t }
        };

        let val = if self.pi_dynamic {
            serde_json::json!({
                "providers": {
                    provider: {
                        "baseUrl": base_url,
                        "api": "openai-completions",
                        "apiKey": api_key
                    }
                }
            })
        } else {
            let models_json: Vec<serde_json::Value> =
                self.models.iter().map(build_local_pi_model_json).collect();
            serde_json::json!({
                "providers": {
                    provider: {
                        "baseUrl": base_url,
                        "api": "openai-completions",
                        "apiKey": api_key,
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
                        "models": models_json
                    }
                }
            })
        };

        self.pi_pretty_json =
            serde_json::to_string_pretty(&val).unwrap_or_else(|_| "{}".to_owned());
    }

    pub fn refresh_all(&mut self, initial: bool) {
        let Some(handle) = self.handle.clone() else {
            return;
        };
        self.request_seq = self.request_seq.wrapping_add(1);
        let seq = self.request_seq;
        self.refreshing = true;
        if initial {
            self.connection = ConnectionState::Connecting;
        }
        let cfg = self.client_config();

        api::dispatch_json::<AppState, AdminOverviewResponse>(
            handle.clone(),
            cfg.clone(),
            HttpMethod::Get,
            "/api/admin/overview".into(),
            None,
            move |s, tx, res| {
                if s.request_seq != seq {
                    return false;
                }
                s.refreshing = false;
                match res {
                    Ok(ov) => {
                        s.connection = ConnectionState::Online;
                        if !ov.openai_base_url.is_empty()
                            && (s.pi_base_url.text.trim().is_empty() || initial)
                        {
                            s.pi_base_url = TextEdit::new(&ov.openai_base_url);
                        }
                        s.default_model_input =
                            TextEdit::new(ov.default_model.as_deref().unwrap_or(""));
                        s.overview = ov;
                        if s.banner
                            .as_ref()
                            .is_some_and(|b| b.kind == BannerKind::Error)
                        {
                            s.clear_banner();
                        }
                    }
                    Err(err) => {
                        s.connection = ConnectionState::Offline(err.clone());
                        if is_http_unauthorized(&err) {
                            s.overview.auth_required = true;
                            s.nav = NavSection::Settings;
                            s.set_banner(
                                BannerKind::Error,
                                "Proxy authentication required — enter your Proxy Bearer Token in Settings and click Reconnect.",
                            );
                        } else if !initial {
                            s.set_banner(BannerKind::Error, format!("Refresh failed: {err}"));
                        }
                    }
                }
                if initial {
                    tx.instant();
                }
                true
            },
        );

        api::dispatch_json::<AppState, AccountsListResponse>(
            handle.clone(),
            cfg.clone(),
            HttpMethod::Get,
            "/api/admin/accounts".into(),
            None,
            move |s, tx, res| {
                if s.request_seq != seq {
                    return false;
                }
                if let Ok(list) = res {
                    s.overview.routing_strategy = list.routing_strategy;
                    s.accounts = list.accounts;
                    s.recompute_account_counts();
                }
                if initial {
                    tx.instant();
                }
                true
            },
        );

        api::dispatch_json::<AppState, ModelsListResponse>(
            handle.clone(),
            cfg,
            HttpMethod::Get,
            "/api/admin/models".into(),
            None,
            move |s, tx, res| {
                if s.request_seq != seq {
                    return false;
                }
                if let Ok(list) = res {
                    s.overview.models_count = list.models.len();
                    s.models = list.models;
                    s.rebuild_local_pi_preview();
                }
                if initial {
                    tx.instant();
                }
                true
            },
        );

        self.fetch_pi_config();
        self.load_usage();
    }

    /// Refresh the plan/allowance panel; billing reads are org-wide, so no account is passed.
    pub fn load_usage(&mut self) {
        self.usage_due_secs = self.poll_clock_secs + USAGE_POLL_SECS;
        let Some(handle) = self.handle.clone() else {
            return;
        };
        self.usage_loading = true;
        let cfg = self.client_config();
        api::dispatch_json::<AppState, UsageResponse>(
            handle,
            cfg,
            HttpMethod::Get,
            "/api/admin/usage".into(),
            None,
            |s, tx, res| {
                s.usage_loading = false;
                match res {
                    Ok(usage) => {
                        s.usage = Some(usage);
                        s.usage_error = None;
                    }
                    Err(err) => s.usage_error = Some(err),
                }
                tx.instant();
                true
            },
        );
    }

    pub fn refresh_models(&mut self) {
        let Some(handle) = self.handle.clone() else {
            self.set_banner(
                BannerKind::Info,
                format!("Catalog up to date ({} models).", self.models.len()),
            );
            return;
        };
        self.refreshing_models = true;
        let cfg = self.client_config();
        api::dispatch_json::<AppState, ModelsRefreshResponse>(
            handle,
            cfg,
            HttpMethod::Post,
            "/api/admin/models/refresh".into(),
            Some("{}".into()),
            |s, _, res| {
                s.refreshing_models = false;
                match res {
                    Ok(resp) => {
                        s.overview.models_count = resp.models.len();
                        s.models = resp.models;
                        s.rebuild_local_pi_preview();
                        if resp.refreshed {
                            s.set_banner(
                                BannerKind::Success,
                                format!("Refreshed catalog: {} models loaded.", s.models.len()),
                            );
                        } else {
                            s.set_banner(
                                BannerKind::Info,
                                "Upstream catalog refresh failed; showing cached models.",
                            );
                        }
                    }
                    Err(err) => {
                        s.set_banner(BannerKind::Error, format!("Model refresh failed: {err}"));
                    }
                }
                true
            },
        );
    }

    pub fn fetch_pi_config(&mut self) {
        let Some(handle) = self.handle.clone() else {
            self.rebuild_local_pi_preview();
            return;
        };
        let provider = {
            let t = self.pi_provider.text.trim();
            if t.is_empty() { "mistral-vibe" } else { t }
        };
        let base_url = self.pi_base_url.text.trim();
        let mut path = format!(
            "/api/admin/pi-config?provider={}&dynamic={}",
            api::encode_query_component(provider),
            if self.pi_dynamic { "true" } else { "false" }
        );
        if !base_url.is_empty() {
            path.push_str("&base_url=");
            path.push_str(&api::encode_query_component(base_url));
        }
        let cfg = self.client_config();
        api::dispatch_json::<AppState, PiConfigResponse>(
            handle,
            cfg,
            HttpMethod::Get,
            path,
            None,
            |s, _, res| {
                if let Ok(resp) = res {
                    if !resp.default_path.is_empty() {
                        s.pi_default_path = resp.default_path;
                    }
                    let local_api_key = s.pi_api_key.text.trim().to_owned();
                    let rendered = apply_pi_api_key_to_preview(
                        resp.json,
                        &resp.provider,
                        &local_api_key,
                        resp.pretty_json,
                    );
                    if !rendered.is_empty() {
                        s.pi_pretty_json = rendered;
                    }
                }
                true
            },
        );
    }

    pub fn write_pi_config(&mut self) {
        let provider = non_empty_opt(&self.pi_provider.text);
        let base_url = non_empty_opt(&self.pi_base_url.text);
        let api_key = non_empty_opt(&self.pi_api_key.text);
        let dynamic = Some(self.pi_dynamic);

        let Some(handle) = self.handle.clone() else {
            self.set_banner(
                BannerKind::Success,
                format!("Saved Pi config to {}", self.pi_default_path),
            );
            return;
        };

        self.writing_pi = true;
        let payload = WritePiConfigRequest {
            provider,
            base_url,
            api_key,
            dynamic,
        };
        let body = serde_json::to_string(&payload).ok();
        let cfg = self.client_config();
        api::dispatch_json::<AppState, WritePiConfigResponse>(
            handle,
            cfg,
            HttpMethod::Post,
            "/api/admin/pi-config/write".into(),
            body,
            |s, _, res| {
                s.writing_pi = false;
                match res {
                    Ok(resp) => {
                        s.set_banner(
                            BannerKind::Success,
                            format!("Saved Pi config to {}", resp.path),
                        );
                    }
                    Err(err) => {
                        s.set_banner(
                            BannerKind::Error,
                            format!("Failed writing Pi config: {err}"),
                        );
                    }
                }
                true
            },
        );
    }

    pub fn set_routing_strategy(&mut self, strategy: RoutingStrategy) {
        if self.routing_strategy() == strategy {
            return;
        }
        self.overview.routing_strategy = strategy.as_api().to_owned();
        let Some(handle) = self.handle.clone() else {
            self.set_banner(
                BannerKind::Info,
                format!("Routing strategy set to {}", strategy.label()),
            );
            return;
        };
        let req = UpdateSettingsRequest {
            routing_strategy: Some(strategy.as_api().to_owned()),
            ..UpdateSettingsRequest::default()
        };
        let body = serde_json::to_string(&req).ok();
        let cfg = self.client_config();
        api::dispatch_json::<AppState, AdminOverviewResponse>(
            handle,
            cfg,
            HttpMethod::Patch,
            "/api/admin/settings".into(),
            body,
            move |s, _, res| {
                match res {
                    Ok(ov) => {
                        s.overview = ov;
                        s.set_banner(
                            BannerKind::Success,
                            format!("Routing strategy updated: {}", strategy.label()),
                        );
                    }
                    Err(err) => {
                        s.set_banner(
                            BannerKind::Error,
                            format!("Failed updating routing strategy: {err}"),
                        );
                    }
                }
                true
            },
        );
    }

    pub fn toggle_normalize_tool_call_ids(&mut self) {
        let next = !self.overview.normalize_tool_call_ids;
        self.overview.normalize_tool_call_ids = next;
        let Some(handle) = self.handle.clone() else {
            return;
        };
        let req = UpdateSettingsRequest {
            normalize_tool_call_ids: Some(next),
            ..UpdateSettingsRequest::default()
        };
        let body = serde_json::to_string(&req).ok();
        let cfg = self.client_config();
        api::dispatch_json::<AppState, AdminOverviewResponse>(
            handle,
            cfg,
            HttpMethod::Patch,
            "/api/admin/settings".into(),
            body,
            |s, _, res| {
                match res {
                    Ok(ov) => {
                        s.overview = ov;
                        s.set_banner(BannerKind::Success, "Runtime settings updated.");
                    }
                    Err(err) => {
                        s.overview.normalize_tool_call_ids = !s.overview.normalize_tool_call_ids;
                        s.set_banner(BannerKind::Error, format!("Settings update failed: {err}"));
                    }
                }
                true
            },
        );
    }

    pub fn save_default_model(&mut self) {
        let value = self.default_model_input.text.trim().to_owned();
        self.overview.default_model = if value.is_empty() {
            None
        } else {
            Some(value.clone())
        };
        let Some(handle) = self.handle.clone() else {
            self.set_banner(BannerKind::Success, "Default model updated.");
            return;
        };
        self.saving_settings = true;
        let req = UpdateSettingsRequest {
            default_model: Some(value),
            ..UpdateSettingsRequest::default()
        };
        let body = serde_json::to_string(&req).ok();
        let cfg = self.client_config();
        api::dispatch_json::<AppState, AdminOverviewResponse>(
            handle,
            cfg,
            HttpMethod::Patch,
            "/api/admin/settings".into(),
            body,
            |s, _, res| {
                s.saving_settings = false;
                match res {
                    Ok(ov) => {
                        s.default_model_input =
                            TextEdit::new(ov.default_model.as_deref().unwrap_or(""));
                        s.overview = ov;
                        s.set_banner(BannerKind::Success, "Default model saved.");
                    }
                    Err(err) => {
                        s.set_banner(BannerKind::Error, format!("Failed saving settings: {err}"));
                    }
                }
                true
            },
        );
    }

    pub fn toggle_account_enabled(&mut self, id: String) {
        let Some(acc) = self.accounts.iter_mut().find(|a| a.id == id) else {
            return;
        };
        let next = !acc.enabled;
        acc.enabled = next;
        self.recompute_account_counts();

        let Some(handle) = self.handle.clone() else {
            return;
        };
        let req = UpdateAccountRequest {
            enabled: Some(next),
            ..UpdateAccountRequest::default()
        };
        let body = serde_json::to_string(&req).ok();
        let cfg = self.client_config();
        let path = format!("/api/admin/accounts/{}", api::encode_query_component(&id));
        api::dispatch_json::<AppState, AccountSummary>(
            handle,
            cfg,
            HttpMethod::Patch,
            path,
            body,
            move |s, _, res| {
                match res {
                    Ok(updated) => {
                        s.upsert_account(updated);
                    }
                    Err(err) => {
                        if let Some(a) = s.accounts.iter_mut().find(|a| a.id == id) {
                            a.enabled = !next;
                        }
                        s.recompute_account_counts();
                        s.set_banner(BannerKind::Error, format!("Toggle account failed: {err}"));
                    }
                }
                true
            },
        );
    }

    pub fn clear_account_cooldown(&mut self, id: String) {
        let Some(handle) = self.handle.clone() else {
            let mut cleared_label = None;
            if let Some(acc) = self.accounts.iter_mut().find(|a| a.id == id) {
                acc.cooldown_remaining_secs = 0;
                acc.last_error = None;
                acc.health = "healthy".into();
                cleared_label = Some(acc.label.clone());
            }
            if let Some(label) = cleared_label {
                self.recompute_account_counts();
                self.set_banner(
                    BannerKind::Success,
                    format!("Cleared cooldown for \"{label}\"."),
                );
            }
            return;
        };

        let req = UpdateAccountRequest {
            clear_cooldown: Some(true),
            ..UpdateAccountRequest::default()
        };
        let body = serde_json::to_string(&req).ok();
        let cfg = self.client_config();
        let path = format!("/api/admin/accounts/{}", api::encode_query_component(&id));
        api::dispatch_json::<AppState, AccountSummary>(
            handle,
            cfg,
            HttpMethod::Patch,
            path,
            body,
            move |s, _, res| {
                match res {
                    Ok(updated) => {
                        let label = updated.label.clone();
                        s.upsert_account(updated);
                        s.set_banner(
                            BannerKind::Success,
                            format!("Cleared cooldown for \"{label}\"."),
                        );
                    }
                    Err(err) => {
                        s.set_banner(BannerKind::Error, format!("Reset account failed: {err}"));
                    }
                }
                true
            },
        );
    }

    pub fn test_account(&mut self, id: String) {
        let Some(handle) = self.handle.clone() else {
            self.set_banner(BannerKind::Success, "Account tested: Pro (186 ms)");
            return;
        };
        self.testing_account_id = Some(id.clone());
        let cfg = self.client_config();
        let path = format!(
            "/api/admin/accounts/{}/test",
            api::encode_query_component(&id)
        );
        api::dispatch_json::<AppState, TestAccountResponse>(
            handle,
            cfg,
            HttpMethod::Post,
            path,
            Some("{}".into()),
            |s, _, res| {
                s.testing_account_id = None;
                match res {
                    Ok(resp) => {
                        if let Some(acc) = resp.account {
                            s.upsert_account(acc);
                        }
                        if resp.ok {
                            let plan = resp.plan.as_deref().unwrap_or("Verified");
                            s.set_banner(
                                BannerKind::Success,
                                format!("Account tested: {plan} ({} ms)", resp.latency_ms),
                            );
                        } else {
                            let err = resp.error.as_deref().unwrap_or("Upstream check failed");
                            s.set_banner(
                                BannerKind::Error,
                                format!("Account test failed ({} ms): {err}", resp.latency_ms),
                            );
                        }
                    }
                    Err(err) => {
                        s.set_banner(BannerKind::Error, format!("Test request failed: {err}"));
                    }
                }
                true
            },
        );
    }

    pub fn confirm_delete_account(&mut self) {
        let Some((id, label)) = self.delete_confirm.take() else {
            return;
        };
        let Some(handle) = self.handle.clone() else {
            self.accounts.retain(|a| a.id != id);
            self.recompute_account_counts();
            self.set_banner(BannerKind::Info, format!("Removed account \"{label}\"."));
            return;
        };
        let cfg = self.client_config();
        let path = format!("/api/admin/accounts/{}", api::encode_query_component(&id));
        api::dispatch_json::<AppState, DeleteAccountResponse>(
            handle,
            cfg,
            HttpMethod::Delete,
            path,
            None,
            move |s, _, res| {
                match res {
                    Ok(_) => {
                        s.accounts.retain(|a| a.id != id);
                        s.recompute_account_counts();
                        s.set_banner(BannerKind::Success, format!("Deleted account \"{label}\"."));
                    }
                    Err(err) => {
                        s.set_banner(BannerKind::Error, format!("Delete failed: {err}"));
                    }
                }
                true
            },
        );
    }

    pub fn validate_account_form(form: &AccountForm) -> Result<(u32, u32), String> {
        let label = form.label.text.trim();
        if label.is_empty() {
            return Err("Label is required.".into());
        }
        if matches!(form.mode, AccountDialogMode::Create) && form.api_key.text.trim().is_empty() {
            return Err("Mistral API key is required for new accounts.".into());
        }
        let proxy = form.proxy_url.text.trim();
        if !proxy.is_empty() {
            let ok_scheme = proxy.starts_with("http://")
                || proxy.starts_with("https://")
                || proxy.starts_with("socks5://")
                || proxy.starts_with("socks5h://");
            if !ok_scheme {
                return Err(
                    "Proxy URL must start with http://, https://, socks5://, or socks5h://.".into(),
                );
            }
        }
        let api_base = form.api_base.text.trim();
        if !api_base.is_empty()
            && !(api_base.starts_with("http://") || api_base.starts_with("https://"))
        {
            return Err("Custom API base must start with http:// or https://.".into());
        }
        let priority = if form.priority.text.trim().is_empty() {
            100
        } else {
            form.priority
                .text
                .trim()
                .parse::<u32>()
                .map_err(|_| "Priority must be a non-negative integer (e.g. 100).".to_owned())?
        };
        let weight = if form.weight.text.trim().is_empty() {
            1
        } else {
            let w = form
                .weight
                .text
                .trim()
                .parse::<u32>()
                .map_err(|_| "Weight must be a positive integer (e.g. 1).".to_owned())?;
            if w == 0 {
                return Err("Weight must be at least 1.".into());
            }
            w
        };
        Ok((priority, weight))
    }

    pub fn build_update_account_request(
        form: &AccountForm,
        priority: u32,
        weight: u32,
    ) -> UpdateAccountRequest {
        let label = form.label.text.trim().to_owned();
        let api_key = form.api_key.text.trim().to_owned();
        let proxy_url = form.proxy_url.text.trim().to_owned();
        let api_base = form.api_base.text.trim().to_owned();
        let console_base_url = form.console_base_url.text.trim().to_owned();
        let proxy_unchanged = form.initial_proxy_display.as_deref().map(str::trim)
            == Some(proxy_url.as_str())
            && !proxy_url.is_empty();
        UpdateAccountRequest {
            label: Some(label),
            api_key: (!api_key.is_empty()).then_some(api_key),
            proxy_url: if proxy_unchanged {
                None
            } else {
                Some(proxy_url)
            },
            api_base: Some(api_base),
            console_base_url: (!console_base_url.is_empty()).then_some(console_base_url),
            priority: Some(priority),
            weight: Some(weight),
            enabled: Some(form.enabled),
            clear_cooldown: None,
        }
    }

    pub fn submit_account_form(&mut self) {
        if !self.account_dialog_open {
            return;
        }
        let (priority, weight) = match Self::validate_account_form(&self.account_form) {
            Ok(v) => v,
            Err(msg) => {
                self.account_form.error = Some(msg);
                return;
            }
        };
        self.account_form.error = None;

        let mode = self.account_form.mode.clone();
        let label = self.account_form.label.text.trim().to_owned();
        let api_key = self.account_form.api_key.text.trim().to_owned();
        let proxy_url = self.account_form.proxy_url.text.trim().to_owned();
        let api_base = self.account_form.api_base.text.trim().to_owned();
        let console_base_url = self.account_form.console_base_url.text.trim().to_owned();
        let enabled = self.account_form.enabled;

        let Some(handle) = self.handle.clone() else {
            // Local / headless fallback so tests and offline scenes exercise full submission.
            match mode {
                AccountDialogMode::Create => {
                    let preview = mask_key_preview(&api_key);
                    let id = format!("acc-local-{}", self.accounts.len() + 1);
                    self.accounts.push(AccountSummary {
                        id,
                        label: label.clone(),
                        kind: "api_key".into(),
                        enabled,
                        priority,
                        weight,
                        key_preview: preview,
                        proxy_url_display: (!proxy_url.is_empty()).then_some(proxy_url.clone()),
                        has_proxy: !proxy_url.is_empty(),
                        api_base: (!api_base.is_empty()).then_some(api_base),
                        console_base_url: (!console_base_url.is_empty())
                            .then_some(console_base_url),
                        source: "manual".into(),
                        plan: Some("API Key".into()),
                        health: "healthy".into(),
                        ..AccountSummary::default()
                    });
                    self.recompute_account_counts();
                    self.close_account_dialog();
                    self.set_banner(BannerKind::Success, format!("Added account \"{label}\"."));
                }
                AccountDialogMode::Edit(id) => {
                    if let Some(acc) = self.accounts.iter_mut().find(|a| a.id == id) {
                        acc.label = label.clone();
                        if !api_key.is_empty() {
                            acc.key_preview = mask_key_preview(&api_key);
                        }
                        acc.has_proxy = !proxy_url.is_empty();
                        acc.proxy_url_display = (!proxy_url.is_empty()).then_some(proxy_url);
                        acc.api_base = (!api_base.is_empty()).then_some(api_base);
                        acc.priority = priority;
                        acc.weight = weight;
                        acc.enabled = enabled;
                    }
                    self.recompute_account_counts();
                    self.close_account_dialog();
                    self.set_banner(BannerKind::Success, format!("Updated account \"{label}\"."));
                }
            }
            return;
        };

        self.account_form.submitting = true;
        let cfg = self.client_config();
        match mode {
            AccountDialogMode::Create => {
                let req = CreateAccountRequest {
                    label: label.clone(),
                    api_key,
                    proxy_url: (!proxy_url.is_empty()).then_some(proxy_url),
                    api_base: (!api_base.is_empty()).then_some(api_base),
                    console_base_url: (!console_base_url.is_empty()).then_some(console_base_url),
                    priority: Some(priority),
                    weight: Some(weight),
                    enabled: Some(enabled),
                };
                let body = serde_json::to_string(&req).ok();
                api::dispatch_json::<AppState, AccountSummary>(
                    handle,
                    cfg,
                    HttpMethod::Post,
                    "/api/admin/accounts".into(),
                    body,
                    move |s, _, res| {
                        match res {
                            Ok(created) => {
                                s.upsert_account(created);
                                s.close_account_dialog();
                                s.set_banner(
                                    BannerKind::Success,
                                    format!("Added account \"{label}\"."),
                                );
                            }
                            Err(err) => {
                                if s.account_dialog_open {
                                    s.account_form.submitting = false;
                                    s.account_form.error = Some(err);
                                }
                            }
                        }
                        true
                    },
                );
            }
            AccountDialogMode::Edit(id) => {
                let req = Self::build_update_account_request(&self.account_form, priority, weight);
                let body = serde_json::to_string(&req).ok();
                let path = format!("/api/admin/accounts/{}", api::encode_query_component(&id));
                api::dispatch_json::<AppState, AccountSummary>(
                    handle,
                    cfg,
                    HttpMethod::Patch,
                    path,
                    body,
                    move |s, _, res| {
                        match res {
                            Ok(updated) => {
                                s.upsert_account(updated);
                                s.close_account_dialog();
                                s.set_banner(
                                    BannerKind::Success,
                                    format!("Updated account \"{label}\"."),
                                );
                            }
                            Err(err) => {
                                if s.account_dialog_open {
                                    s.account_form.submitting = false;
                                    s.account_form.error = Some(err);
                                }
                            }
                        }
                        true
                    },
                );
            }
        }
    }

    pub fn start_browser_login(&mut self, tx: &mut Tx) {
        let (label, proxy_url, console_base_url) = if self.account_dialog_open {
            (
                non_empty_opt(&self.account_form.label.text),
                non_empty_opt(&self.account_form.proxy_url.text),
                non_empty_opt(&self.account_form.console_base_url.text),
            )
        } else {
            (None, None, None)
        };

        let Some(handle) = self.handle.clone() else {
            self.browser_login = BrowserLoginState::Waiting {
                session_id: "demo-pkce-01".into(),
                sign_in_url: "https://console.mistral.ai/vibe-auth?code_challenge=demo_pkce_flow"
                    .into(),
                expires_in_secs: 300,
                poll_in_flight: false,
                next_poll_due: None,
            };
            return;
        };

        self.browser_login = BrowserLoginState::Starting;
        let req = BrowserLoginStartRequest {
            label,
            proxy_url,
            console_base_url,
        };
        let body = serde_json::to_string(&req).ok();
        let cfg = self.client_config();
        let now_secs = self.poll_clock_secs.max(0.0) as u64;
        api::dispatch_json::<AppState, BrowserLoginStartResponse>(
            handle,
            cfg,
            HttpMethod::Post,
            "/api/admin/accounts/browser-login/start".into(),
            body,
            move |s, tx, res| {
                match res {
                    Ok(resp) => {
                        let _ = tx.open_url(&resp.sign_in_url);
                        let due = (s.poll_clock_secs.max(now_secs as f64) + 2.0) as u64;
                        s.browser_login = BrowserLoginState::Waiting {
                            session_id: resp.session_id,
                            sign_in_url: resp.sign_in_url,
                            expires_in_secs: resp.expires_in_secs,
                            poll_in_flight: false,
                            next_poll_due: Some(due),
                        };
                        tx.wake_at(due as f64);
                    }
                    Err(err) => {
                        s.browser_login = BrowserLoginState::Failed(err);
                    }
                }
                true
            },
        );
        tx.wake_at(self.poll_clock_secs + 2.0);
    }

    pub fn poll_tick(&mut self, now_secs: f64, tx: &mut Tx) -> bool {
        self.poll_clock_secs = now_secs;
        if now_secs >= self.usage_due_secs && !self.usage_loading {
            self.load_usage();
        }
        let session_to_poll = match &mut self.browser_login {
            BrowserLoginState::Waiting {
                session_id,
                poll_in_flight,
                next_poll_due,
                ..
            } => {
                if !*poll_in_flight
                    && let Some(due) = *next_poll_due
                    && now_secs >= due as f64
                {
                    *poll_in_flight = true;
                    *next_poll_due = None;
                    Some(session_id.clone())
                } else {
                    None
                }
            }
            _ => None,
        };

        let Some(session_id) = session_to_poll else {
            return false;
        };
        let Some(handle) = self.handle.clone() else {
            return false;
        };

        let cfg = self.client_config();
        let path = format!(
            "/api/admin/accounts/browser-login/{}",
            api::encode_query_component(&session_id)
        );
        api::dispatch_json::<AppState, BrowserLoginStatusResponse>(
            handle,
            cfg,
            HttpMethod::Get,
            path,
            None,
            move |s, tx, res| {
                match res {
                    Ok(status) => match status.status.as_str() {
                        "completed" | "complete" | "success" => {
                            if let Some(acc) = status.account {
                                let label = acc.label.clone();
                                s.upsert_account(acc);
                                s.set_banner(
                                    BannerKind::Success,
                                    format!("Browser sign-in completed: \"{label}\"."),
                                );
                            } else {
                                s.set_banner(
                                    BannerKind::Success,
                                    "Browser sign-in completed. Refreshing accounts…",
                                );
                                s.refresh_all(false);
                            }
                            s.close_account_dialog();
                        }
                        "failed" | "error" | "expired" => {
                            let msg = status
                                .error
                                .unwrap_or_else(|| format!("Browser sign-in {}", status.status));
                            s.browser_login = BrowserLoginState::Failed(msg);
                        }
                        _ => {
                            if let BrowserLoginState::Waiting {
                                poll_in_flight,
                                next_poll_due,
                                ..
                            } = &mut s.browser_login
                            {
                                *poll_in_flight = false;
                                let next = s.poll_clock_secs + 2.0;
                                *next_poll_due = Some(next.ceil() as u64);
                                tx.wake_at(next);
                            }
                        }
                    },
                    Err(err) => {
                        s.browser_login = BrowserLoginState::Failed(err);
                    }
                }
                true
            },
        );
        tx.wake_at(now_secs + 2.0);
        true
    }

    pub fn upsert_account(&mut self, account: AccountSummary) {
        if let Some(slot) = self.accounts.iter_mut().find(|a| a.id == account.id) {
            *slot = account;
        } else {
            self.accounts.push(account);
        }
        self.recompute_account_counts();
    }

    pub fn recompute_account_counts(&mut self) {
        self.overview.accounts_total = self.accounts.len();
        self.overview.accounts_enabled = self.accounts.iter().filter(|a| a.enabled).count();
        self.overview.accounts_healthy = self
            .accounts
            .iter()
            .filter(|a| {
                a.enabled
                    && a.cooldown_remaining_secs == 0
                    && (a.health.eq_ignore_ascii_case("healthy")
                        || a.health.eq_ignore_ascii_case("untested"))
            })
            .count();
    }

    /// Populate rich deterministic state for headless `--snap` scenes and unit tests.
    pub fn apply_demo_fixture(&mut self) {
        self.connection = ConnectionState::Online;
        self.server_url = TextEdit::new("http://127.0.0.1:8787");
        self.overview = AdminOverviewResponse {
            service: "miserable-proxy".into(),
            version: "0.1.0".into(),
            vibe_version: "3.2.0".into(),
            license: "Apache-2.0".into(),
            uptime_secs: 14_820,
            listen_url: "http://127.0.0.1:8787".into(),
            openai_base_url: "http://127.0.0.1:8787/v1".into(),
            default_api_base: "https://api.mistral.ai".into(),
            routing_strategy: "round_robin".into(),
            default_model: Some("mistral-large-4-0".into()),
            normalize_tool_call_ids: true,
            auth_required: false,
            accounts_total: 3,
            accounts_enabled: 3,
            accounts_healthy: 2,
            models_count: 5,
            total_requests: 1_284,
            total_errors: 7,
            total_prompt_tokens: 4_820_400,
            total_completion_tokens: 912_350,
        };
        self.default_model_input = TextEdit::new("mistral-large-4-0");
        self.usage = Some(UsageResponse {
            available: true,
            account_label: Some("Campus EDU Primary".into()),
            plan: Some("Student".into()),
            plan_name: Some("EDU".into()),
            payg_enabled: Some(false),
            vibe_payg_enabled: Some(false),
            vibe_budget: Some(UsageBudget {
                usage_percentage: 4.2,
                initial_budget: 150.0,
                currency: Some("USD".into()),
                reset_at: Some("2027-01-01T00:00:00Z".into()),
                payg_enabled: Some(false),
            }),
            api_budget: Some(UsageBudget {
                usage_percentage: 54.7,
                initial_budget: 15.0,
                currency: Some("USD".into()),
                reset_at: Some("2027-01-01T00:00:00Z".into()),
                payg_enabled: Some(false),
            }),
            fetched_at_unix: 1_796_000_000,
            ..UsageResponse::default()
        });
        self.accounts = vec![
            AccountSummary {
                id: "acc-edu-01".into(),
                label: "Campus EDU Primary".into(),
                kind: "vibe_oauth".into(),
                enabled: true,
                priority: 10,
                weight: 2,
                key_preview: "mv8k…49xQ".into(),
                proxy_url_display: None,
                has_proxy: false,
                api_base: None,
                console_base_url: None,
                source: "browser_pkce".into(),
                plan: Some("Student".into()),
                workspace_name: Some("university-lab".into()),
                email: Some("alex@edu.example".into()),
                health: "healthy".into(),
                cooldown_remaining_secs: 0,
                permanent_failure_reason: None,
                last_error: None,
                last_status_code: Some(200),
                last_latency_ms: Some(194),
                requests_ok: 742,
                requests_err: 1,
                prompt_tokens: 2_890_100,
                completion_tokens: 541_200,
                created_at: "2026-11-20T09:12:00Z".into(),
            },
            AccountSummary {
                id: "acc-work-02".into(),
                label: "Work Studio EU-West".into(),
                kind: "api_key".into(),
                enabled: true,
                priority: 20,
                weight: 2,
                key_preview: "wk3p…82zM".into(),
                proxy_url_display: Some("socks5h://egress:***@10.24.0.8:1080".into()),
                has_proxy: true,
                api_base: None,
                console_base_url: None,
                source: "manual".into(),
                plan: Some("Pro".into()),
                workspace_name: Some("acme-eng".into()),
                email: Some("ops@acme.dev".into()),
                health: "healthy".into(),
                cooldown_remaining_secs: 0,
                permanent_failure_reason: None,
                last_error: None,
                last_status_code: Some(200),
                last_latency_ms: Some(238),
                requests_ok: 498,
                requests_err: 2,
                prompt_tokens: 1_760_300,
                completion_tokens: 334_950,
                created_at: "2026-11-22T14:40:00Z".into(),
            },
            AccountSummary {
                id: "acc-backup-03".into(),
                label: "Overflow Backup JP".into(),
                kind: "api_key".into(),
                enabled: true,
                priority: 50,
                weight: 1,
                key_preview: "bk7n…11rT".into(),
                proxy_url_display: Some("http://relay:***@proxy-jp.internal:8080".into()),
                has_proxy: true,
                api_base: Some("https://api.mistral.ai".into()),
                console_base_url: None,
                source: "env_import".into(),
                plan: Some("PAYG API".into()),
                workspace_name: Some("backup-pool".into()),
                email: None,
                health: "cooldown".into(),
                cooldown_remaining_secs: 42,
                permanent_failure_reason: None,
                last_error: Some("HTTP 429 Too Many Requests — rate limit bucket exhausted".into()),
                last_status_code: Some(429),
                last_latency_ms: Some(612),
                requests_ok: 44,
                requests_err: 4,
                prompt_tokens: 170_000,
                completion_tokens: 36_200,
                created_at: "2026-11-25T19:05:00Z".into(),
            },
        ];
        self.models = vec![
            ModelEntry {
                id: "mistral-large-4-0".into(),
                display_name: "Mistral Large 4".into(),
                publisher: "mistral".into(),
                recommended: true,
                context_window: 1_048_576,
                max_output_tokens: Some(65_536),
                supports_vision: true,
                reasoning_levels: vec!["low".into(), "medium".into(), "high".into()],
                can_turn_off_reasoning: false,
                aliases: vec![
                    "mistral-large-4".into(),
                    "mistral-large-4-0-3".into(),
                    "mistral-large-latest".into(),
                ],
            },
            ModelEntry {
                id: "mistral-medium-latest".into(),
                display_name: "Mistral Medium 3.5".into(),
                publisher: "mistral".into(),
                recommended: false,
                context_window: 262_144,
                max_output_tokens: Some(32_768),
                supports_vision: true,
                reasoning_levels: vec!["high".into()],
                can_turn_off_reasoning: true,
                aliases: vec![
                    "mistral-medium".into(),
                    "mistral-vibe-cli-latest".into(),
                    "magistral-medium-latest".into(),
                ],
            },
            ModelEntry {
                id: "zai-glm-5-3".into(),
                display_name: "GLM 5.3 (Mistral Hosted)".into(),
                publisher: "zai".into(),
                recommended: false,
                context_window: 1_048_576,
                max_output_tokens: Some(65_536),
                supports_vision: false,
                reasoning_levels: vec!["low".into(), "high".into(), "max".into()],
                can_turn_off_reasoning: false,
                aliases: vec![
                    "glm-5-3".into(),
                    "zai-glm-5".into(),
                    "zai-glm-latest".into(),
                ],
            },
            ModelEntry {
                id: "deepseek-v4-1-flash-1017".into(),
                display_name: "DeepSeek V4.1 Flash (Mistral Hosted)".into(),
                publisher: "deepseek".into(),
                recommended: false,
                context_window: 1_048_576,
                max_output_tokens: Some(65_536),
                supports_vision: true,
                reasoning_levels: vec!["low".into(), "high".into(), "xhigh".into(), "max".into()],
                can_turn_off_reasoning: true,
                aliases: vec![],
            },
            ModelEntry {
                id: "codestral-latest".into(),
                display_name: "Codestral Latest".into(),
                publisher: "mistral".into(),
                recommended: false,
                context_window: 256_000,
                max_output_tokens: Some(32_768),
                supports_vision: false,
                reasoning_levels: vec![],
                can_turn_off_reasoning: false,
                aliases: vec!["codestral-2508".into()],
            },
        ];
        self.pi_provider = TextEdit::new("mistral-vibe");
        self.pi_base_url = TextEdit::new("http://127.0.0.1:8787/v1");
        self.pi_api_key = TextEdit::new("miserable-proxy");
        self.pi_default_path = "~/.pi/agent/models.json".into();
        self.recompute_account_counts();
        self.rebuild_local_pi_preview();
    }
}

fn is_http_unauthorized(err: &str) -> bool {
    let trimmed = err.trim();
    trimmed == "HTTP 401" || trimmed.starts_with("HTTP 401:")
}

pub fn apply_pi_api_key_to_preview(
    mut json: serde_json::Value,
    provider: &str,
    api_key: &str,
    fallback_pretty: String,
) -> String {
    let key = api_key.trim();
    if key.is_empty() {
        return fallback_pretty;
    }
    if json.is_null()
        && let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&fallback_pretty)
    {
        json = parsed;
    }
    if let Some(providers) = json.get_mut("providers").and_then(|v| v.as_object_mut()) {
        let entry = if !provider.is_empty() && providers.contains_key(provider) {
            providers.get_mut(provider)
        } else {
            providers.values_mut().next()
        };
        if let Some(obj) = entry.and_then(|v| v.as_object_mut()) {
            obj.insert(
                "apiKey".to_owned(),
                serde_json::Value::String(key.to_owned()),
            );
            if let Ok(pretty) = serde_json::to_string_pretty(&json) {
                return pretty;
            }
        }
    }
    fallback_pretty
}

fn build_local_pi_model_json(model: &ModelEntry) -> serde_json::Value {
    let input = if model.supports_vision {
        serde_json::json!(["text", "image"])
    } else {
        serde_json::json!(["text"])
    };

    let mut obj = serde_json::Map::new();
    obj.insert("id".to_owned(), serde_json::json!(model.id));
    obj.insert("name".to_owned(), serde_json::json!(model.display_name));
    obj.insert(
        "reasoning".to_owned(),
        serde_json::json!(!model.reasoning_levels.is_empty()),
    );

    if !model.reasoning_levels.is_empty() {
        obj.insert(
            "thinkingLevelMap".to_owned(),
            build_local_thinking_level_map(&model.reasoning_levels, model.can_turn_off_reasoning),
        );
    }

    obj.insert("input".to_owned(), input);
    if model.supports_vision {
        obj.insert(
            "inputLimits".to_owned(),
            serde_json::json!({ "images": { "maxPerRequest": 8 } }),
        );
    }
    obj.insert(
        "contextWindow".to_owned(),
        serde_json::json!(model.context_window),
    );
    obj.insert(
        "maxTokens".to_owned(),
        serde_json::json!(model.max_output_tokens.unwrap_or(16_384)),
    );
    obj.insert(
        "cost".to_owned(),
        serde_json::json!({ "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 }),
    );

    serde_json::Value::Object(obj)
}

fn build_local_thinking_level_map(levels: &[String], can_turn_off: bool) -> serde_json::Value {
    const PI_LEVELS: [&str; 6] = ["minimal", "low", "medium", "high", "xhigh", "max"];

    let mut map = serde_json::Map::new();
    let off_val = if can_turn_off {
        serde_json::Value::String("none".to_owned())
    } else {
        serde_json::Value::Null
    };
    map.insert("off".to_owned(), off_val);

    let mut matched_any = false;
    for level in PI_LEVELS {
        if levels.iter().any(|l| l.eq_ignore_ascii_case(level)) {
            map.insert(
                level.to_owned(),
                serde_json::Value::String(level.to_owned()),
            );
            matched_any = true;
        } else {
            map.insert(level.to_owned(), serde_json::Value::Null);
        }
    }

    if !matched_any && let Some(fallback) = levels.last() {
        map.insert(
            "high".to_owned(),
            serde_json::Value::String(fallback.clone()),
        );
    }

    serde_json::Value::Object(map)
}

fn non_empty_opt(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_owned())
    }
}

fn mask_key_preview(raw: &str) -> String {
    let chars: Vec<char> = raw.trim().chars().collect();
    if chars.len() <= 8 {
        "••••".into()
    } else {
        let head: String = chars[..4].iter().collect();
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("{head}…{tail}")
    }
}

pub fn format_compact_number(n: u64) -> String {
    if n >= 1_000_000_000 {
        format!("{:.1}B", n as f64 / 1_000_000_000.0)
    } else if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

pub fn format_context_window(tokens: u64) -> String {
    if tokens >= 1_048_576 {
        format!("{}M", tokens / 1_048_576)
    } else if tokens >= 1024 {
        format!("{}k", (tokens as f64 / 1024.0).round() as u64)
    } else {
        tokens.to_string()
    }
}
