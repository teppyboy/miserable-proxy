//! Root console shell: left navigation rail, top status bar, inline banner, active workspace view, and modal overlays.

pub mod accounts;
pub mod models;
pub mod pi_setup;
pub mod settings;

use rune::{Color, ColorScheme, Cx, El, ScrollSpec, col, el, icon, row, spacer, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Divider, ScrollBar, SegmentedControl};

use crate::state::{AppState, BannerKind, ConnectionState, NavSection, format_compact_number};
use crate::theme::{ConsoleTheme, icons};

pub fn view(state: &AppState, cx: &mut Cx<AppState>) -> El {
    let dark = match state.appearance {
        ColorScheme::System => cx.system_dark(),
        ColorScheme::Light => false,
        ColorScheme::Dark => true,
    };
    let theme = ConsoleTheme::build(dark);
    let [safe_top, safe_right, safe_bottom, safe_left] = cx.safe_area();
    let mut overlays = Vec::new();

    let nav_rail = build_nav_rail(state, &theme);
    let top_bar = build_top_bar(state, &theme);

    let main_body = match state.nav {
        NavSection::Accounts => accounts::build_view(state, &theme),
        NavSection::Models => models::build_view(state, &theme),
        NavSection::PiSetup => pi_setup::build_view(state, &theme),
        NavSection::Settings => settings::build_view(state, &theme),
    };

    accounts::build_dialogs(state, &theme, &mut overlays);

    let mut workspace = col()
        .key("workspace")
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .fill(theme.ground)
        .child(top_bar);

    if let Some(banner) = &state.banner {
        workspace = workspace.child(build_banner(banner.kind, &banner.message, &theme));
    }

    workspace = workspace.child(
        col()
            .key("workspace-scroll")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .shrink()
            .px(28.0)
            .py(22.0)
            .child(main_body)
            .scroll(ScrollSpec::default())
            .scroll_bar(&theme.kit),
    );

    let shell = row()
        .key("console-shell")
        .w_full()
        .h_full()
        .pt(safe_top)
        .pr(safe_right)
        .pb(safe_bottom)
        .pl(safe_left)
        .fill(theme.ground)
        .child(nav_rail)
        .child(Divider::vertical().build(&theme.kit))
        .child(workspace);

    rune_kit::root(shell, overlays)
}

fn build_nav_rail(state: &AppState, t: &ConsoleTheme) -> El {
    let version = if state.overview.version.is_empty() {
        "0.1.0"
    } else {
        &state.overview.version
    };
    let vibe = if state.overview.vibe_version.is_empty() {
        "—"
    } else {
        &state.overview.vibe_version
    };

    // Product mark
    let brand_mark = el()
        .key("brand-mark")
        .size(26.0, 26.0)
        .radius(6.0)
        .fill(t.accent)
        .center()
        .child(
            text("M")
                .font(rune::TextStyle::new(14.0, 700.0).lh(14.0))
                .color(Color::WHITE)
                .a11y_hidden(),
        );

    let header = row()
        .key("rail-header")
        .w_full()
        .px(16.0)
        .pt(18.0)
        .pb(16.0)
        .gap(10.0)
        .center_y()
        .child(brand_mark)
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(1.0)
                .child(
                    text("Miserable Proxy")
                        .font(rune::TextStyle::new(13.5, 600.0).lh(17.0))
                        .color(t.ink)
                        .truncate(),
                )
                .child(
                    text(format!("v{version} · Vibe {vibe}"))
                        .font(t.micro)
                        .color(t.ink_muted)
                        .truncate(),
                ),
        );

    let mut nav_list = col()
        .key("rail-nav")
        .role("navigation")
        .label("Primary sections")
        .w_full()
        .px(10.0)
        .gap(3.0);

    for section in NavSection::ALL {
        let active = state.nav == section;
        let nav_icon = match section {
            NavSection::Accounts => &icons::ACCOUNTS,
            NavSection::Models => &icons::MODELS,
            NavSection::PiSetup => &icons::PI_SETUP,
            NavSection::Settings => &icons::SETTINGS,
        };
        let count_badge = match section {
            NavSection::Accounts => Some(state.accounts.len().to_string()),
            NavSection::Models => Some(state.models.len().to_string()),
            _ => None,
        };

        let mut item = row()
            .key(section.key())
            .role("button")
            .label(section.nav_label())
            .focusable(true)
            .w_full()
            .h(34.0)
            .px(10.0)
            .gap(9.0)
            .center_y()
            .radius(6.0)
            .fill(if active {
                t.nav_active_bg
            } else {
                Color::TRANSPARENT
            })
            .hover(if active {
                Color::TRANSPARENT
            } else {
                t.row_hover
            })
            .on_press(move |s: &mut AppState| s.select_nav(section));

        if active {
            item = item.child(
                el().key("active-bar")
                    .size(2.5, 16.0)
                    .radius(1.5)
                    .fill(t.accent)
                    .a11y_hidden(),
            );
        } else {
            item = item.child(el().size(2.5, 16.0).a11y_hidden());
        }

        item = item
            .child(
                icon(nav_icon, 15.0)
                    .color(if active { t.accent } else { t.ink_muted })
                    .a11y_hidden(),
            )
            .child(
                text(section.nav_label())
                    .font(if active { t.body_medium } else { t.body })
                    .color(if active { t.ink } else { t.ink_muted })
                    .grow(1.0)
                    .truncate()
                    .a11y_hidden(),
            );

        if let Some(count) = count_badge {
            item = item.child(
                el().h(18.0)
                    .px(6.0)
                    .center()
                    .radius(4.0)
                    .fill(if active { t.accent_soft } else { t.recessed })
                    .child(
                        text(count)
                            .font(t.mono_small)
                            .color(if active { t.accent } else { t.ink_muted })
                            .a11y_hidden(),
                    )
                    .a11y_hidden(),
            );
        }

        nav_list = nav_list.child(item);
    }

    // Bottom footer: Refresh + Theme toggle + Server connection pill
    let refresh_label = if state.refreshing {
        "Refreshing…"
    } else {
        "Refresh"
    };
    let refresh_btn = Button::new(refresh_label)
        .icon(&icons::REFRESH)
        .variant(ButtonVariant::Neutral)
        .control_size(ControlSize::Regular)
        .disabled(state.refreshing)
        .on_press(|s: &mut AppState| s.refresh_all(false))
        .build(&t.kit)
        .key("rail-refresh")
        .w_full();

    let theme_idx = match state.appearance {
        ColorScheme::Dark => 0,
        ColorScheme::Light => 1,
        ColorScheme::System => 2,
    };
    let theme_picker = SegmentedControl::new(&["Dark", "Light", "Auto"], Some(theme_idx))
        .label("Theme")
        .width(Some(196.0))
        .on_pick(|s: &mut AppState, idx, tx| {
            let next = match idx {
                0 => ColorScheme::Dark,
                1 => ColorScheme::Light,
                _ => ColorScheme::System,
            };
            s.set_appearance(next, tx);
        })
        .build(&t.kit)
        .key("rail-theme");

    let (dot_color, conn_text) = match &state.connection {
        ConnectionState::Online => (t.ok, "Connected"),
        ConnectionState::Connecting => (t.warn, "Connecting…"),
        ConnectionState::Offline(_) => (t.err, "Offline"),
    };
    let display_url = state
        .server_url
        .text
        .trim()
        .trim_start_matches("http://")
        .trim_start_matches("https://");
    let display_url = if display_url.is_empty() {
        "127.0.0.1:8787"
    } else {
        display_url
    };

    let conn_pill = col()
        .key("rail-connection")
        .role("button")
        .label(format!("Server connection: {conn_text} at {display_url}"))
        .focusable(true)
        .w_full()
        .px(10.0)
        .py(8.0)
        .gap(3.0)
        .radius(7.0)
        .fill(t.panel)
        .border(1.0, t.border)
        .hover(t.row_hover)
        .on_press(|s: &mut AppState| s.select_nav(NavSection::Settings))
        .child(
            row()
                .w_full()
                .center_y()
                .gap(7.0)
                .child(
                    el().size(7.0, 7.0)
                        .radius(4.0)
                        .fill(dot_color)
                        .a11y_hidden(),
                )
                .child(
                    text(conn_text)
                        .font(t.small_medium)
                        .color(t.ink)
                        .grow(1.0)
                        .a11y_hidden(),
                )
                .child(
                    text(if state.overview.auth_required {
                        "Auth"
                    } else {
                        "Local"
                    })
                    .font(t.micro)
                    .color(t.ink_faint)
                    .a11y_hidden(),
                ),
        )
        .child(
            text(display_url)
                .font(t.mono_small)
                .color(t.ink_muted)
                .w_full()
                .truncate()
                .a11y_hidden(),
        );

    let footer = col()
        .key("rail-footer")
        .w_full()
        .px(12.0)
        .pb(14.0)
        .pt(10.0)
        .gap(8.0)
        .child(refresh_btn)
        .child(theme_picker)
        .child(conn_pill);

    col()
        .key("nav-rail")
        .w(220.0)
        .h_full()
        .fill(t.rail)
        .child(header)
        .child(nav_list)
        .child(spacer())
        .child(Divider::horizontal().build(&t.kit))
        .child(footer)
}

fn build_top_bar(state: &AppState, t: &ConsoleTheme) -> El {
    let healthy = state.overview.accounts_healthy;
    let total = state.overview.accounts_total;
    let acct_dot = if total == 0 {
        t.ink_faint
    } else if healthy == total {
        t.ok
    } else if healthy > 0 {
        t.warn
    } else {
        t.err
    };

    let status_strip = row()
        .key("top-status-strip")
        .center_y()
        .gap(14.0)
        .child(metric_chip(
            t,
            Some(acct_dot),
            "Active",
            &format!("{healthy}/{total}"),
        ))
        .child(metric_chip(
            t,
            None,
            "Requests",
            &format_compact_number(state.overview.total_requests),
        ))
        .child(metric_chip(
            t,
            None,
            "Tokens",
            &format_compact_number(state.total_tokens()),
        ))
        .child(
            el().key("top-strategy-pill")
                .h(24.0)
                .px(9.0)
                .center()
                .radius(5.0)
                .fill(t.accent_soft)
                .border(1.0, t.accent_border)
                .child(
                    text(state.routing_strategy().label())
                        .font(t.micro)
                        .color(t.accent),
                ),
        );

    let primary_action = match state.nav {
        NavSection::Accounts => Button::new("Add Account")
            .icon(&icons::PLUS)
            .variant(ButtonVariant::Contrast)
            .control_size(ControlSize::Large)
            .on_press(|s: &mut AppState| s.open_add_account())
            .build(&t.kit)
            .key("primary-add-account"),
        NavSection::Models => Button::new(if state.refreshing_models {
            "Refreshing…"
        } else {
            "Refresh Catalog"
        })
        .icon(&icons::REFRESH)
        .variant(ButtonVariant::Contrast)
        .control_size(ControlSize::Large)
        .disabled(state.refreshing_models)
        .on_press(|s: &mut AppState| s.refresh_models())
        .build(&t.kit)
        .key("primary-refresh-models"),
        NavSection::PiSetup => Button::new(if state.writing_pi {
            "Writing…"
        } else {
            "Write models.json"
        })
        .variant(ButtonVariant::Contrast)
        .control_size(ControlSize::Large)
        .disabled(state.writing_pi)
        .on_press(|s: &mut AppState| s.write_pi_config())
        .build(&t.kit)
        .key("primary-write-pi"),
        NavSection::Settings => Button::new("Reconnect")
            .icon(&icons::REFRESH)
            .variant(ButtonVariant::Contrast)
            .control_size(ControlSize::Large)
            .on_press(|s: &mut AppState| s.refresh_all(false))
            .build(&t.kit)
            .key("primary-reconnect"),
    };

    col()
        .w_full()
        .child(
            row()
                .key("top-bar")
                .w_full()
                .h(60.0)
                .px(28.0)
                .center_y()
                .justify_between()
                .fill(t.panel)
                .child(
                    text(state.nav.title())
                        .key("page-title")
                        .font(t.title_lg)
                        .color(t.ink),
                )
                .child(
                    row()
                        .center_y()
                        .gap(16.0)
                        .child(status_strip)
                        .child(primary_action),
                ),
        )
        .child(Divider::horizontal().build(&t.kit))
}

fn metric_chip(t: &ConsoleTheme, dot: Option<Color>, label: &str, value: &str) -> El {
    let mut r = row().center_y().gap(6.0);
    if let Some(c) = dot {
        r = r.child(el().size(6.5, 6.5).radius(3.5).fill(c).a11y_hidden());
    }
    r.child(text(label).font(t.small).color(t.ink_muted))
        .child(text(value).font(t.mono_small).color(t.ink))
}

fn build_banner(kind: BannerKind, message: &str, t: &ConsoleTheme) -> El {
    let (bg, fg, border_c) = match kind {
        BannerKind::Success => (t.ok_bg, t.ok, t.ok.alpha(0.32)),
        BannerKind::Error => (t.err_bg, t.err, t.err.alpha(0.35)),
        BannerKind::Info => (t.info_bg, t.info, t.info.alpha(0.32)),
    };
    col()
        .key("status-banner")
        .w_full()
        .child(
            row()
                .role("status")
                .label(message)
                .w_full()
                .px(28.0)
                .py(9.0)
                .center_y()
                .justify_between()
                .gap(12.0)
                .fill(bg)
                .child(
                    row()
                        .center_y()
                        .gap(8.0)
                        .grow(1.0)
                        .min_w(0.0)
                        .child(el().size(7.0, 7.0).radius(4.0).fill(fg).a11y_hidden())
                        .child(
                            text(message)
                                .font(t.small_medium)
                                .color(t.ink)
                                .grow(1.0)
                                .truncate()
                                .a11y_hidden(),
                        ),
                )
                .child(
                    Button::new("Dismiss")
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .on_press(|s: &mut AppState| s.clear_banner())
                        .build(&t.kit)
                        .key("banner-dismiss"),
                ),
        )
        .child(el().h(1.0).w_full().fill(border_c).a11y_hidden())
}

pub fn pill(t: &ConsoleTheme, label: &str, fill: Color, fg: Color, border: Option<Color>) -> El {
    let mut e = row()
        .h(20.0)
        .px(7.0)
        .center()
        .radius(4.0)
        .fill(fill)
        .child(text(label).font(t.micro).color(fg));
    if let Some(b) = border {
        e = e.border(1.0, b);
    }
    e
}
