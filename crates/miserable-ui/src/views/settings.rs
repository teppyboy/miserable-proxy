//! Connection & Runtime Settings view: server URL, bearer token, live proxy settings, theme, and license metadata.

use rune::{ColorScheme, El, col, el, row, text};
use rune_kit::{
    Button, ButtonVariant, ControlSize, Divider, Field, SegmentedControl, Switch, TextInput,
};

use crate::state::{AppState, ConnectionState, RoutingStrategy};
use crate::theme::ConsoleTheme;
use crate::views::pill;

pub fn build_view(state: &AppState, t: &ConsoleTheme) -> El {
    let (conn_badge_label, conn_bg, conn_fg) = match &state.connection {
        ConnectionState::Online => ("Connected", t.ok_bg, t.ok),
        ConnectionState::Connecting => ("Connecting…", t.warn_bg, t.warn),
        ConnectionState::Offline(_) => ("Disconnected", t.err_bg, t.err),
    };

    // Section 1: Server Connection
    let mut conn_section = col()
        .key("settings-connection-panel")
        .w_full()
        .padding(20.0)
        .gap(16.0)
        .radius(10.0)
        .fill(t.panel)
        .border(1.0, t.border)
        .child(
            row()
                .w_full()
                .center_y()
                .justify_between()
                .child(
                    col()
                        .gap(2.0)
                        .child(
                            text("Proxy Server Connection")
                                .font(t.section_title)
                                .color(t.ink),
                        )
                        .child(
                            text("Connect this console to a local or remote miserable-proxy admin endpoint.")
                                .font(t.small)
                                .color(t.ink_muted),
                        ),
                )
                .child(pill(t, conn_badge_label, conn_bg, conn_fg, None)),
        )
        .child(
            row()
                .w_full()
                .gap(16.0)
                .items_start()
                .child(
                    col().grow(1.0).min_w(0.0).child(
                        Field::new()
                            .label("Server URL")
                            .control(
                                TextInput::new(&state.server_url)
                                    .label("Server URL")
                                    .placeholder("http://127.0.0.1:8787")
                                    .width(None)
                                    .on_edit(|s: &mut AppState| &mut s.server_url)
                                    .on_submit(|s: &mut AppState, _| s.refresh_all(false))
                                    .build(&t.kit)
                                    .key("settings-server-url"),
                            )
                            .suffix("Defaults to window.location.origin on WebAssembly, or --server / MISERABLE_PROXY_SERVER / 127.0.0.1:8787 on native.")
                            .build(&t.kit),
                    ),
                )
                .child(
                    col().grow(1.0).min_w(0.0).child(
                        Field::new()
                            .label("Proxy Bearer Token (optional)")
                            .control(
                                TextInput::new(&state.proxy_api_key)
                                    .label("Proxy Bearer Token")
                                    .placeholder("Required only if proxy auth is enabled")
                                    .width(None)
                                    .secure()
                                    .on_edit(|s: &mut AppState| &mut s.proxy_api_key)
                                    .on_submit(|s: &mut AppState, _| s.refresh_all(false))
                                    .build(&t.kit)
                                    .key("settings-bearer-token"),
                            )
                            .suffix("Sent as Authorization: Bearer <token> on admin API calls (also reads --api-key / MISERABLE_PROXY_API_KEY on native).")
                            .build(&t.kit),
                    ),
                ),
        )
        .child(
            row().w_full().justify_end().child(
                Button::new("Reconnect & Sync")
                    .variant(ButtonVariant::Contrast)
                    .control_size(ControlSize::Large)
                    .on_press(|s: &mut AppState| s.refresh_all(false))
                    .build(&t.kit)
                    .key("settings-reconnect-btn"),
            ),
        );

    if let ConnectionState::Offline(err) = &state.connection {
        conn_section = conn_section.child(
            row()
                .w_full()
                .px(12.0)
                .py(8.0)
                .radius(6.0)
                .fill(t.err_bg)
                .child(
                    text(format!("Last connection error: {err}"))
                        .font(t.small)
                        .color(t.err)
                        .w_full()
                        .wrap(),
                ),
        );
    }

    // Section 2: Runtime Proxy Behavior
    let strategy = state.routing_strategy();
    let runtime_section = col()
        .key("settings-runtime-panel")
        .w_full()
        .padding(20.0)
        .gap(16.0)
        .radius(10.0)
        .fill(t.panel)
        .border(1.0, t.border)
        .child(
            col()
                .gap(2.0)
                .child(
                    text("Proxy Runtime Controls")
                        .font(t.section_title)
                        .color(t.ink),
                )
                .child(
                    text("Changes apply live via PATCH /api/admin/settings without restarting the proxy.")
                        .font(t.small)
                        .color(t.ink_muted),
                ),
        )
        .child(
            row()
                .w_full()
                .center_y()
                .justify_between()
                .gap(16.0)
                .child(
                    col()
                        .gap(2.0)
                        .child(text("Routing Strategy").font(t.body_medium).color(t.ink))
                        .child(
                            text("How incoming chat completions are distributed across healthy accounts.")
                                .font(t.small)
                                .color(t.ink_muted),
                        ),
                )
                .child(
                    SegmentedControl::new(&RoutingStrategy::LABELS, Some(strategy.index()))
                        .label("Runtime routing strategy")
                        .width(Some(372.0))
                        .on_pick(|s: &mut AppState, idx, _| {
                            s.set_routing_strategy(RoutingStrategy::from_index(idx));
                        })
                        .build(&t.kit)
                        .key("settings-routing-segmented"),
                ),
        )
        .child(Divider::horizontal().build(&t.kit))
        .child(
            row()
                .w_full()
                .center_y()
                .justify_between()
                .gap(16.0)
                .child(
                    col()
                        .gap(2.0)
                        .grow(1.0)
                        .min_w(0.0)
                        .child(
                            text("Default Model Override")
                                .font(t.body_medium)
                                .color(t.ink),
                        )
                        .child(
                            text("Fallback model used when a client omits the model field (leave blank to pass through).")
                                .font(t.small)
                                .color(t.ink_muted),
                        ),
                )
                .child(
                    row()
                        .center_y()
                        .gap(8.0)
                        .child(
                            TextInput::new(&state.default_model_input)
                                .label("Default Model Override")
                                .placeholder("e.g. mistral-large-4-0")
                                .width(Some(240.0))
                                .on_edit(|s: &mut AppState| &mut s.default_model_input)
                                .on_submit(|s: &mut AppState, _| s.save_default_model())
                                .build(&t.kit)
                                .key("settings-default-model"),
                        )
                        .child(
                            Button::new(if state.saving_settings { "Saving…" } else { "Save" })
                                .variant(ButtonVariant::Neutral)
                                .control_size(ControlSize::Regular)
                                .disabled(state.saving_settings)
                                .on_press(|s: &mut AppState| s.save_default_model())
                                .build(&t.kit)
                                .key("settings-save-model"),
                        ),
                ),
        )
        .child(Divider::horizontal().build(&t.kit))
        .child(
            row()
                .w_full()
                .center_y()
                .justify_between()
                .gap(16.0)
                .child(
                    col()
                        .gap(2.0)
                        .grow(1.0)
                        .min_w(0.0)
                        .child(
                            text("Normalize 9-char Tool Call IDs")
                                .font(t.body_medium)
                                .color(t.ink),
                        )
                        .child(
                            text("Rewrites non-Mistral OpenAI tool_call_id values into Mistral's strict 9-character alphanumeric format.")
                                .font(t.small)
                                .color(t.ink_muted)
                                .w_full()
                                .wrap(),
                        ),
                )
                .child(
                    Switch::new(state.overview.normalize_tool_call_ids)
                        .label("Normalize 9-char Tool Call IDs")
                        .hide_label()
                        .flat()
                        .on_toggle(|s: &mut AppState| s.toggle_normalize_tool_call_ids())
                        .build(&t.kit)
                        .key("settings-normalize-switch"),
                ),
        );

    // Section 3: Appearance & Service Info
    let theme_idx = match state.appearance {
        ColorScheme::System => 0,
        ColorScheme::Light => 1,
        ColorScheme::Dark => 2,
    };
    let version = if state.overview.version.is_empty() {
        "0.1.0"
    } else {
        &state.overview.version
    };
    let vibe_ver = if state.overview.vibe_version.is_empty() {
        "3.1.5"
    } else {
        &state.overview.vibe_version
    };
    let license = if state.overview.license.is_empty() {
        "Apache-2.0"
    } else {
        &state.overview.license
    };
    let upstream = if state.overview.default_api_base.is_empty() {
        "https://api.mistral.ai"
    } else {
        &state.overview.default_api_base
    };

    let appearance_section = col()
        .key("settings-appearance-panel")
        .w_full()
        .padding(20.0)
        .gap(16.0)
        .radius(10.0)
        .fill(t.panel)
        .border(1.0, t.border)
        .child(
            row()
                .w_full()
                .center_y()
                .justify_between()
                .child(
                    col()
                        .gap(2.0)
                        .child(text("Appearance").font(t.section_title).color(t.ink))
                        .child(
                            text("Switch between system, warm-stone light, and deep graphite dark surfaces.")
                                .font(t.small)
                                .color(t.ink_muted),
                        ),
                )
                .child(
                    SegmentedControl::new(&["System", "Light", "Dark"], Some(theme_idx))
                        .label("Theme preference")
                        .width(Some(246.0))
                        .on_pick(|s: &mut AppState, idx, tx| {
                            let next = match idx {
                                1 => ColorScheme::Light,
                                2 => ColorScheme::Dark,
                                _ => ColorScheme::System,
                            };
                            s.set_appearance(next, tx);
                        })
                        .build(&t.kit)
                        .key("settings-theme-segmented"),
                ),
        )
        .child(Divider::horizontal().build(&t.kit))
        .child(
            row()
                .w_full()
                .center_y()
                .justify_between()
                .child(
                    row()
                        .center_y()
                        .gap(10.0)
                        .child(
                            text(format!("miserable-proxy v{version}"))
                                .font(t.small_medium)
                                .color(t.ink),
                        )
                        .child(el().size(3.0, 3.0).radius(2.0).fill(t.ink_faint).a11y_hidden())
                        .child(
                            text(format!("Vibe {vibe_ver}"))
                                .font(t.small)
                                .color(t.ink_muted),
                        )
                        .child(el().size(3.0, 3.0).radius(2.0).fill(t.ink_faint).a11y_hidden())
                        .child(text(license).font(t.small).color(t.ink_muted)),
                )
                .child(
                    text(format!("Default Upstream: {upstream}"))
                        .font(t.mono_small)
                        .color(t.ink_faint),
                ),
        );

    col()
        .key("settings-view")
        .w_full()
        .max_w(900.0)
        .gap(18.0)
        .child(conn_section)
        .child(runtime_section)
        .child(appearance_section)
}
