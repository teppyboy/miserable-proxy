#![forbid(unsafe_code)]

//! Native desktop and WebAssembly management console for `miserable-proxy` built with Rune.

pub mod api;
pub mod state;
pub mod theme;
pub mod views;

use rune::{App, AppSpec, ColorScheme};

use crate::state::{AppState, NavSection};

fn scene_accounts(s: &mut AppState) {
    s.apply_demo_fixture();
    s.nav = NavSection::Accounts;
}

fn scene_add_account(s: &mut AppState) {
    s.apply_demo_fixture();
    s.nav = NavSection::Accounts;
    s.open_add_account();
    s.account_form.label = rune::TextEdit::new("EU Research Cluster");
    s.account_form.proxy_url = rune::TextEdit::new("socks5h://proxy-user:secret@10.42.0.5:1080");
    s.account_form.priority = rune::TextEdit::new("15");
    s.account_form.weight = rune::TextEdit::new("2");
}

fn scene_models(s: &mut AppState) {
    s.apply_demo_fixture();
    s.nav = NavSection::Models;
}

fn scene_pi_setup(s: &mut AppState) {
    s.apply_demo_fixture();
    s.nav = NavSection::PiSetup;
}

fn scene_settings(s: &mut AppState) {
    s.apply_demo_fixture();
    s.nav = NavSection::Settings;
}

pub fn app_spec() -> AppSpec<AppState> {
    AppSpec {
        min_size: Some((960.0, 620.0)),
        scenes: &[
            ("accounts", scene_accounts),
            ("add-account", scene_add_account),
            ("models", scene_models),
            ("pi-setup", scene_pi_setup),
            ("settings", scene_settings),
        ],
        poll: Some(|s: &mut AppState, now, tx| s.poll_tick(now, tx)),
        ..AppSpec::new("Miserable Proxy", (1280.0, 820.0), AppState::default, views::view)
    }
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen::prelude::wasm_bindgen(start))]
pub fn start() {
    #[cfg(not(target_arch = "wasm32"))]
    rune::set_app_id("dev.miserable.proxy.ui");

    let app = App::new(app_spec()).color_scheme(ColorScheme::System);
    let handle = app.handle();
    let init_handle = handle.clone();
    let ready_handle = handle.clone();

    app.init(move || AppState::with_handle(init_handle))
        .on_ready(move |_| {
            ready_handle.update(|s, tx| {
                tx.instant();
                s.refresh_all(true);
            });
        })
        .run();
}

#[cfg(test)]
mod tests {
    use rune::{ColorScheme, Env, Key, KeyEvent, Mods, Runtime, TextEdit};

    use crate::api::{
        AccountSummary, BrowserLoginStartRequest, ClientConfig, CreateAccountRequest,
        UpdateAccountRequest, WritePiConfigRequest, parse_api_key_arg, parse_server_arg,
        resolve_bearer_token, resolve_server_url,
    };
    use crate::state::{
        AccountDialogMode, AccountForm, AppState, NavSection, RoutingStrategy,
        apply_pi_api_key_to_preview,
    };
    use crate::views::view;

    fn demo_runtime() -> Runtime<AppState> {
        let mut state = AppState::default();
        state.apply_demo_fixture();
        let mut rt = Runtime::new(state, view, (1280.0, 820.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt
    }

    fn click_key(rt: &mut Runtime<AppState>, key: &str) {
        let (x, y) = rt
            .find(key)
            .unwrap_or_else(|| panic!("expected element with key `{key}`"));
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
    }

    #[test]
    fn tab_switching_navigates_across_all_four_sections() {
        let mut rt = demo_runtime();
        assert_eq!(rt.state.nav, NavSection::Accounts);
        assert!(rt.find("accounts-view").is_some());

        click_key(&mut rt, "nav-models");
        assert_eq!(rt.state.nav, NavSection::Models);
        assert!(rt.find("models-view").is_some());

        click_key(&mut rt, "nav-pi-setup");
        assert_eq!(rt.state.nav, NavSection::PiSetup);
        assert!(rt.find("pi-setup-view").is_some());

        click_key(&mut rt, "nav-settings");
        assert_eq!(rt.state.nav, NavSection::Settings);
        assert!(rt.find("settings-view").is_some());

        click_key(&mut rt, "nav-accounts");
        assert_eq!(rt.state.nav, NavSection::Accounts);
    }

    #[test]
    fn add_account_dialog_opens_and_dismisses_on_cancel_and_escape() {
        let mut rt = demo_runtime();
        assert!(!rt.state.account_dialog_open);
        assert!(rt.find("account-dialog").is_none());

        // Open via primary toolbar button
        click_key(&mut rt, "primary-add-account");
        assert!(rt.state.account_dialog_open);
        assert!(rt.find("account-dialog").is_some());

        // Dismiss via Escape key
        rt.key(KeyEvent {
            key: Key::Escape,
            mods: Mods::default(),
        });
        rt.frame(1.0 / 60.0);
        assert!(!rt.state.account_dialog_open);
        assert!(rt.find("account-dialog").is_none());

        // Reopen and dismiss via Cancel button
        click_key(&mut rt, "primary-add-account");
        assert!(rt.state.account_dialog_open);
        click_key(&mut rt, "form-cancel");
        assert!(!rt.state.account_dialog_open);
    }

    #[test]
    fn routing_strategy_segmented_control_updates_state() {
        let mut rt = demo_runtime();
        assert_eq!(rt.state.routing_strategy(), RoutingStrategy::RoundRobin);

        // Click "Priority Failover" segment (segment1 inside routing-strategy-control)
        let (x, y) = rt
            .find("routing-strategy-control")
            .expect("routing segmented control");
        // Width is 372: center is Priority Failover (index 1), right third is Least Used (index 2).
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert_eq!(
            rt.state.routing_strategy(),
            RoutingStrategy::PriorityFailover
        );

        rt.pointer_down(x + 120.0, y);
        rt.pointer_up(x + 120.0, y);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.routing_strategy(), RoutingStrategy::LeastUsed);
    }

    #[test]
    fn theme_switcher_updates_color_scheme() {
        let mut rt = demo_runtime();
        assert_eq!(rt.state.appearance, ColorScheme::System);

        // Navigate to Settings and click Light (middle) then Dark (right) on settings-theme-segmented
        click_key(&mut rt, "nav-settings");
        let (x, y) = rt
            .find("settings-theme-segmented")
            .expect("theme segmented control");
        // Width 246: center = Light, right third = Dark, left third = System
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.appearance, ColorScheme::Light);

        rt.pointer_down(x + 80.0, y);
        rt.pointer_up(x + 80.0, y);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.appearance, ColorScheme::Dark);

        rt.pointer_down(x - 80.0, y);
        rt.pointer_up(x - 80.0, y);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.appearance, ColorScheme::System);
    }

    #[test]
    fn account_form_validation_rejects_missing_fields_and_invalid_proxy_then_accepts_valid() {
        let mut rt = demo_runtime();
        let initial_count = rt.state.accounts.len();

        click_key(&mut rt, "primary-add-account");
        assert!(rt.state.account_dialog_open);
        assert_eq!(rt.state.account_form.mode, AccountDialogMode::Create);

        // Empty label should fail validation
        click_key(&mut rt, "form-submit");
        assert!(
            rt.state
                .account_form
                .error
                .as_deref()
                .is_some_and(|e| e.contains("Label"))
        );

        // Label present, missing API key should fail
        rt.update(|s, _| {
            s.account_form.label = TextEdit::new("Singapore Proxy Node");
        });
        rt.frame(1.0 / 60.0);
        click_key(&mut rt, "form-submit");
        assert!(
            rt.state
                .account_form
                .error
                .as_deref()
                .is_some_and(|e| e.contains("API key"))
        );

        // Invalid proxy URL scheme should fail
        rt.update(|s, _| {
            s.account_form.api_key = TextEdit::new("sk-mistral-valid-test-key-123456");
            s.account_form.proxy_url = TextEdit::new("ftp://bad-proxy.local:21");
        });
        rt.frame(1.0 / 60.0);
        click_key(&mut rt, "form-submit");
        assert!(
            rt.state
                .account_form
                .error
                .as_deref()
                .is_some_and(|e| e.contains("Proxy URL"))
        );

        // Valid socks5h proxy should succeed and close the dialog
        rt.update(|s, _| {
            s.account_form.proxy_url = TextEdit::new("socks5h://user:pass@127.0.0.1:1080");
        });
        rt.frame(1.0 / 60.0);
        click_key(&mut rt, "form-submit");
        assert!(!rt.state.account_dialog_open);
        assert_eq!(rt.state.accounts.len(), initial_count + 1);
        assert!(rt.state.accounts.last().is_some_and(|a| a.has_proxy));
    }

    #[test]
    fn model_search_and_pi_dynamic_mode_update_cleanly() {
        let mut rt = demo_runtime();
        click_key(&mut rt, "nav-models");
        assert_eq!(rt.state.filtered_models().len(), 5);

        rt.update(|s, _| s.model_search = TextEdit::new("deepseek"));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.filtered_models().len(), 1);
        assert_eq!(rt.state.filtered_models()[0].id, "deepseek-v4-1-flash-1017");

        click_key(&mut rt, "nav-pi-setup");
        assert!(!rt.state.pi_dynamic);
        assert!(rt.state.pi_pretty_json.contains("mistral-large-4-0"));
        assert!(rt.state.pi_pretty_json.contains("\"compat\""));

        let (x, y) = rt
            .find("pi-mode-segmented")
            .expect("pi mode segmented control");
        // Right half = Dynamic Discovery
        rt.pointer_down(x + 80.0, y);
        rt.pointer_up(x + 80.0, y);
        rt.frame(1.0 / 60.0);
        assert!(rt.state.pi_dynamic);
        assert!(!rt.state.pi_pretty_json.contains("\"models\""));
    }

    #[test]
    fn debug_redacts_secrets_on_all_sensitive_structs() {
        let api_secret = "sk-super-secret-mistral-999";
        let proxy_secret = "socks5h://user:topsecretpass@10.0.0.5:1080";
        let bearer_secret = "proxy-bearer-secret-xyz";

        let create_req = CreateAccountRequest {
            label: "Primary".into(),
            api_key: api_secret.into(),
            proxy_url: Some(proxy_secret.into()),
            ..CreateAccountRequest::default()
        };
        let create_dbg = format!("{create_req:?}");
        assert!(!create_dbg.contains(api_secret));
        assert!(!create_dbg.contains(proxy_secret));
        assert!(create_dbg.contains("[REDACTED]"));

        let update_req = UpdateAccountRequest {
            label: Some("Updated".into()),
            api_key: Some(api_secret.into()),
            proxy_url: Some(proxy_secret.into()),
            ..UpdateAccountRequest::default()
        };
        let update_dbg = format!("{update_req:?}");
        assert!(!update_dbg.contains(api_secret));
        assert!(!update_dbg.contains(proxy_secret));
        assert!(update_dbg.contains("[REDACTED]"));

        let browser_req = BrowserLoginStartRequest {
            label: Some("PKCE".into()),
            proxy_url: Some(proxy_secret.into()),
            console_base_url: None,
        };
        let browser_dbg = format!("{browser_req:?}");
        assert!(!browser_dbg.contains(proxy_secret));
        assert!(browser_dbg.contains("[REDACTED]"));

        let pi_req = WritePiConfigRequest {
            provider: Some("mistral-vibe".into()),
            base_url: Some("http://127.0.0.1:8787/v1".into()),
            api_key: Some(api_secret.into()),
            dynamic: Some(false),
        };
        let pi_dbg = format!("{pi_req:?}");
        assert!(!pi_dbg.contains(api_secret));
        assert!(pi_dbg.contains("[REDACTED]"));

        let client_cfg = ClientConfig {
            base_url: "http://127.0.0.1:8787".into(),
            bearer_token: bearer_secret.into(),
        };
        let cfg_dbg = format!("{client_cfg:?}");
        assert!(!cfg_dbg.contains(bearer_secret));
        assert!(cfg_dbg.contains("[REDACTED]"));

        let mut form = AccountForm::new_create();
        form.api_key = TextEdit::new(api_secret);
        form.proxy_url = TextEdit::new(proxy_secret);
        let form_dbg = format!("{form:?}");
        assert!(!form_dbg.contains(api_secret));
        assert!(!form_dbg.contains(proxy_secret));
        assert!(form_dbg.contains("[REDACTED]"));
    }

    #[test]
    fn edit_untouched_redacted_proxy_sends_none_while_clear_or_change_sends_some() {
        let existing = AccountSummary {
            id: "acc-1".into(),
            label: "EU Proxy".into(),
            enabled: true,
            priority: 10,
            weight: 2,
            has_proxy: true,
            proxy_url_display: Some("socks5h://egress:***@10.24.0.8:1080".into()),
            ..AccountSummary::default()
        };

        // Untouched redacted proxy URL must send proxy_url: None so backend credentials aren't clobbered.
        let untouched = AccountForm::new_edit(&existing);
        let req_untouched = AppState::build_update_account_request(&untouched, 10, 2);
        assert_eq!(req_untouched.proxy_url, None);

        // Clearing proxy URL sends Some("") to remove proxy.
        let mut cleared = AccountForm::new_edit(&existing);
        cleared.proxy_url = TextEdit::new("");
        let req_cleared = AppState::build_update_account_request(&cleared, 10, 2);
        assert_eq!(req_cleared.proxy_url.as_deref(), Some(""));

        // Changing proxy URL sends Some(new_url).
        let mut changed = AccountForm::new_edit(&existing);
        changed.proxy_url = TextEdit::new("http://new-user:new-pass@10.0.0.2:8080");
        let req_changed = AppState::build_update_account_request(&changed, 10, 2);
        assert_eq!(
            req_changed.proxy_url.as_deref(),
            Some("http://new-user:new-pass@10.0.0.2:8080")
        );
    }

    #[test]
    fn untested_account_with_zero_cooldown_is_active_without_cooldown_banner_or_reset() {
        let mut state = AppState {
            accounts: vec![
                AccountSummary {
                    id: "acc-untested".into(),
                    label: "Fresh Key".into(),
                    enabled: true,
                    priority: 100,
                    weight: 1,
                    health: "untested".into(),
                    cooldown_remaining_secs: 0,
                    ..AccountSummary::default()
                },
                AccountSummary {
                    id: "acc-cool".into(),
                    label: "Rate Limited".into(),
                    enabled: true,
                    priority: 100,
                    weight: 1,
                    health: "cooldown".into(),
                    cooldown_remaining_secs: 30,
                    last_error: Some("HTTP 429".into()),
                    ..AccountSummary::default()
                },
            ],
            ..AppState::default()
        };
        state.recompute_account_counts();
        assert_eq!(state.overview.accounts_total, 2);
        assert_eq!(state.overview.accounts_enabled, 2);
        assert_eq!(state.overview.accounts_healthy, 1);

        let mut rt = Runtime::new(state, view, (1280.0, 820.0), Env::new(true, 1.0));
        rt.frame(0.0);

        assert!(rt.find("degraded-acc-untested").is_none());
        assert!(rt.find("reset-acc-untested").is_none());
        assert!(rt.find("degraded-acc-cool").is_some());
        assert!(rt.find("reset-acc-cool").is_some());

        // Clicking Reset on the cooldown account clears its cooldown and marks it healthy.
        click_key(&mut rt, "reset-acc-cool");
        assert_eq!(rt.state.accounts[1].cooldown_remaining_secs, 0);
        assert_eq!(rt.state.overview.accounts_healthy, 2);
        assert!(rt.find("reset-acc-cool").is_none());
    }

    #[test]
    fn local_pi_preview_emits_compat_in_explicit_mode_and_omits_models_in_dynamic_mode() {
        let mut state = AppState::default();
        state.apply_demo_fixture();

        // Explicit mode
        state.pi_dynamic = false;
        state.rebuild_local_pi_preview();
        let explicit: serde_json::Value =
            serde_json::from_str(&state.pi_pretty_json).expect("valid explicit pi json");
        let prov = &explicit["providers"]["mistral-vibe"];
        assert_eq!(prov["apiKey"], "miserable-proxy");
        assert_eq!(prov["compat"]["supportsStore"], false);
        assert_eq!(prov["compat"]["supportsDeveloperRole"], false);
        assert_eq!(prov["compat"]["supportsReasoningEffort"], true);
        assert_eq!(prov["compat"]["supportsUsageInStreaming"], true);
        assert_eq!(prov["compat"]["maxTokensField"], "max_tokens");
        assert_eq!(prov["compat"]["requiresToolResultName"], true);
        assert_eq!(prov["compat"]["supportsStrictMode"], false);
        assert_eq!(prov["compat"]["sendSessionAffinityHeaders"], true);

        let models = prov["models"].as_array().expect("models array");
        assert_eq!(models.len(), 5);
        assert_eq!(models[0]["id"], "mistral-large-4-0");
        assert_eq!(models[0]["inputLimits"]["images"]["maxPerRequest"], 8);
        assert_eq!(models[0]["thinkingLevelMap"]["off"], serde_json::Value::Null);
        assert_eq!(models[0]["thinkingLevelMap"]["high"], "high");
        assert_eq!(models[1]["thinkingLevelMap"]["off"], "none");

        // Dynamic mode omits models and compat
        state.pi_dynamic = true;
        state.rebuild_local_pi_preview();
        let dynamic: serde_json::Value =
            serde_json::from_str(&state.pi_pretty_json).expect("valid dynamic pi json");
        let dyn_prov = dynamic["providers"]["mistral-vibe"]
            .as_object()
            .expect("dynamic provider object");
        assert!(!dyn_prov.contains_key("models"));
        assert_eq!(dyn_prov["api"], "openai-completions");
        assert_eq!(dyn_prov["apiKey"], "miserable-proxy");

        // Local api_key injection updates preview without sending api_key in query string
        let updated = apply_pi_api_key_to_preview(
            dynamic,
            "mistral-vibe",
            "custom-token-123",
            String::new(),
        );
        let parsed: serde_json::Value =
            serde_json::from_str(&updated).expect("valid patched preview");
        assert_eq!(
            parsed["providers"]["mistral-vibe"]["apiKey"],
            "custom-token-123"
        );
    }

    #[test]
    fn parse_server_and_api_key_args_and_env_precedence() {
        assert_eq!(parse_server_arg(&[]), None);
        assert_eq!(
            parse_server_arg(&["--server".into(), "http://127.0.0.1:9000/".into()]),
            Some("http://127.0.0.1:9000".into())
        );
        assert_eq!(
            parse_server_arg(&["--server=https://proxy.example.com/".into()]),
            Some("https://proxy.example.com".into())
        );

        assert_eq!(parse_api_key_arg(&[]), None);
        assert_eq!(
            parse_api_key_arg(&["--api-key".into(), "tok-abc".into()]),
            Some("tok-abc".into())
        );
        assert_eq!(
            parse_api_key_arg(&["--api-key=tok-xyz".into()]),
            Some("tok-xyz".into())
        );

        // CLI flag takes precedence over env var, which takes precedence over default
        assert_eq!(
            resolve_server_url(
                &["--server=http://cli:8080/".into()],
                Some("http://env:9090/")
            ),
            "http://cli:8080"
        );
        assert_eq!(
            resolve_server_url(&[], Some("http://env:9090/")),
            "http://env:9090"
        );
        assert_eq!(resolve_server_url(&[], None), "http://127.0.0.1:8787");

        assert_eq!(
            resolve_bearer_token(&["--api-key=cli-key".into()], Some("env-key")),
            "cli-key"
        );
        assert_eq!(resolve_bearer_token(&[], Some("env-key")), "env-key");
        assert_eq!(resolve_bearer_token(&[], None), "");
    }
}
