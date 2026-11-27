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
    if let Some(form) = s.account_dialog.as_mut() {
        form.label = rune::TextEdit::new("EU Research Cluster");
        form.proxy_url = rune::TextEdit::new("socks5h://proxy-user:secret@10.42.0.5:1080");
        form.priority = rune::TextEdit::new("15");
        form.weight = rune::TextEdit::new("2");
    }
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

    use crate::api::parse_server_arg;
    use crate::state::{AccountDialogMode, AppState, NavSection, RoutingStrategy};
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
        assert!(rt.state.account_dialog.is_none());
        assert!(rt.find("account-dialog").is_none());

        // Open via primary toolbar button
        click_key(&mut rt, "primary-add-account");
        assert!(rt.state.account_dialog.is_some());
        assert!(rt.find("account-dialog").is_some());

        // Dismiss via Escape key
        rt.key(KeyEvent {
            key: Key::Escape,
            mods: Mods::default(),
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.state.account_dialog.is_none());
        assert!(rt.find("account-dialog").is_none());

        // Reopen and dismiss via Cancel button
        click_key(&mut rt, "primary-add-account");
        assert!(rt.state.account_dialog.is_some());
        click_key(&mut rt, "form-cancel");
        assert!(rt.state.account_dialog.is_none());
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
        assert!(matches!(
            rt.state.account_dialog.as_ref().map(|f| &f.mode),
            Some(AccountDialogMode::Create)
        ));

        // Empty label should fail validation
        click_key(&mut rt, "form-submit");
        assert!(
            rt.state
                .account_dialog
                .as_ref()
                .and_then(|f| f.error.as_deref())
                .is_some_and(|e| e.contains("Label"))
        );

        // Label present, missing API key should fail
        rt.update(|s, _| {
            if let Some(f) = s.account_dialog.as_mut() {
                f.label = TextEdit::new("Singapore Proxy Node");
            }
        });
        rt.frame(1.0 / 60.0);
        click_key(&mut rt, "form-submit");
        assert!(
            rt.state
                .account_dialog
                .as_ref()
                .and_then(|f| f.error.as_deref())
                .is_some_and(|e| e.contains("API key"))
        );

        // Invalid proxy URL scheme should fail
        rt.update(|s, _| {
            if let Some(f) = s.account_dialog.as_mut() {
                f.api_key = TextEdit::new("sk-mistral-valid-test-key-123456");
                f.proxy_url = TextEdit::new("ftp://bad-proxy.local:21");
            }
        });
        rt.frame(1.0 / 60.0);
        click_key(&mut rt, "form-submit");
        assert!(
            rt.state
                .account_dialog
                .as_ref()
                .and_then(|f| f.error.as_deref())
                .is_some_and(|e| e.contains("Proxy URL"))
        );

        // Valid socks5h proxy should succeed and close the dialog
        rt.update(|s, _| {
            if let Some(f) = s.account_dialog.as_mut() {
                f.proxy_url = TextEdit::new("socks5h://user:pass@127.0.0.1:1080");
            }
        });
        rt.frame(1.0 / 60.0);
        click_key(&mut rt, "form-submit");
        assert!(rt.state.account_dialog.is_none());
        assert_eq!(rt.state.accounts.len(), initial_count + 1);
        assert!(rt.state.accounts.last().is_some_and(|a| a.has_proxy));
    }

    #[test]
    fn model_search_and_pi_dynamic_mode_update_cleanly() {
        let mut rt = demo_runtime();
        click_key(&mut rt, "nav-models");
        assert_eq!(rt.state.filtered_models().len(), 6);

        rt.update(|s, _| s.model_search = TextEdit::new("devstral"));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.filtered_models().len(), 1);
        assert_eq!(rt.state.filtered_models()[0].id, "devstral-2512");

        click_key(&mut rt, "nav-pi-setup");
        assert!(!rt.state.pi_dynamic);
        assert!(rt.state.pi_pretty_json.contains("mistral-large-latest"));

        let (x, y) = rt
            .find("pi-mode-segmented")
            .expect("pi mode segmented control");
        // Right half = Dynamic Discovery
        rt.pointer_down(x + 80.0, y);
        rt.pointer_up(x + 80.0, y);
        rt.frame(1.0 / 60.0);
        assert!(rt.state.pi_dynamic);
        assert!(rt.state.pi_pretty_json.contains("\"models\": []"));
    }

    #[test]
    fn parse_server_arg_extracts_server_url() {
        assert_eq!(parse_server_arg(&[]), None);
        assert_eq!(
            parse_server_arg(&["--server".into(), "http://127.0.0.1:9000/".into()]),
            Some("http://127.0.0.1:9000".into())
        );
        assert_eq!(
            parse_server_arg(&["--server=https://proxy.example.com/".into()]),
            Some("https://proxy.example.com".into())
        );
    }
}
