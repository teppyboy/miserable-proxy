//! Accounts & Proxies view, Add/Edit Account dialog with per-account proxy & PKCE Browser Sign-In,
//! and delete confirmation dialog.

use rune::{El, col, el, icon, row, spacer, text};
use rune_kit::{
    Button, ButtonVariant, ControlSize, Dialog, Divider, Field, SegmentedControl, Switch, TextInput,
};

use crate::api::AccountSummary;
use crate::state::{
    AccountDialogMode, AppState, BrowserLoginState, RoutingStrategy, format_compact_number,
};
use crate::theme::{ConsoleTheme, icons};
use crate::views::pill;

pub fn build_view(state: &AppState, t: &ConsoleTheme) -> El {
    let strategy = state.routing_strategy();

    // Control bar: routing strategy segmented control + quick Browser Sign-In trigger
    let control_bar = row()
        .key("accounts-control-bar")
        .w_full()
        .center_y()
        .justify_between()
        .gap(16.0)
        .child(
            row()
                .center_y()
                .gap(12.0)
                .child(
                    text("Routing Strategy")
                        .font(t.small_medium)
                        .color(t.ink_muted),
                )
                .child(
                    SegmentedControl::new(&RoutingStrategy::LABELS, Some(strategy.index()))
                        .label("Routing strategy")
                        .width(Some(372.0))
                        .on_pick(|s: &mut AppState, idx, _| {
                            s.set_routing_strategy(RoutingStrategy::from_index(idx));
                        })
                        .build(&t.kit)
                        .key("routing-strategy-control"),
                ),
        )
        .child(
            row()
                .center_y()
                .gap(8.0)
                .child(
                    Button::new("Browser Sign-In (PKCE)")
                        .icon(&icons::EXTERNAL)
                        .variant(ButtonVariant::Neutral)
                        .control_size(ControlSize::Regular)
                        .on_press_tx(|s: &mut AppState, tx| {
                            s.open_add_account();
                            s.start_browser_login(tx);
                        })
                        .build(&t.kit)
                        .key("toolbar-browser-signin"),
                ),
        );

    let list_panel = if state.accounts.is_empty() {
        build_empty_state(t)
    } else {
        let mut container = col()
            .key("accounts-table")
            .w_full()
            .radius(10.0)
            .fill(t.panel)
            .border(1.0, t.border);

        // Subtle column header bar
        let header_row = row()
            .key("accounts-header")
            .w_full()
            .h(34.0)
            .px(18.0)
            .center_y()
            .gap(16.0)
            .fill(t.recessed)
            .child(
                text("ACCOUNT & EGRESS PROXY")
                    .font(t.micro)
                    .color(t.ink_faint)
                    .grow(1.0),
            )
            .child(
                text("REQUESTS")
                    .font(t.micro)
                    .color(t.ink_faint)
                    .w(92.0),
            )
            .child(
                text("TOKENS")
                    .font(t.micro)
                    .color(t.ink_faint)
                    .w(74.0),
            )
            .child(
                text("LATENCY")
                    .font(t.micro)
                    .color(t.ink_faint)
                    .w(66.0),
            )
            .child(
                text("WEIGHT")
                    .font(t.micro)
                    .color(t.ink_faint)
                    .w(58.0),
            )
            .child(
                text("CONTROLS")
                    .font(t.micro)
                    .color(t.ink_faint)
                    .w(246.0),
            );

        container = container
            .child(header_row)
            .child(Divider::horizontal().build(&t.kit));

        let count = state.accounts.len();
        for (i, acc) in state.accounts.iter().enumerate() {
            let testing = state.testing_account_id.as_deref() == Some(acc.id.as_str());
            container = container.child(build_account_row(acc, testing, t));
            if i + 1 < count {
                container = container.child(
                    el().key(format!("acc-sep-{i}"))
                        .h(1.0)
                        .w_full()
                        .fill(t.border_subtle)
                        .a11y_hidden(),
                );
            }
        }
        container
    };

    col()
        .key("accounts-view")
        .w_full()
        .gap(18.0)
        .child(control_bar)
        .child(build_usage_panel(state, t))
        .child(list_panel)
}

/// Plan label and monthly allowances from Mistral billing (`/api/admin/usage`).
fn build_usage_panel(state: &AppState, t: &ConsoleTheme) -> El {
    let header = row()
        .w_full()
        .center_y()
        .gap(12.0)
        .child(text("PLAN USAGE").font(t.micro).color(t.ink_faint))
        .child(spacer())
        .child(
            Button::new("Refresh")
                .icon(&icons::REFRESH)
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .on_press(|s: &mut AppState| s.load_usage())
                .build(&t.kit)
                .key("usage-refresh"),
        );

    let mut body = col().key("usage-body").w_full().gap(8.0);

    let notice = match (&state.usage, &state.usage_error) {
        (_, Some(err)) => Some((err.clone(), t.err, t.err_bg)),
        (Some(usage), None) if !usage.available => Some((
            usage
                .error
                .clone()
                .unwrap_or_else(|| "Billing is not exposed for this account.".into()),
            t.ink_muted,
            t.recessed,
        )),
        _ => None,
    };

    if let Some((message, fg, bg)) = notice {
        body = body.child(pill(t, &message, bg, fg, None));
    } else if let Some(usage) = &state.usage {
        if let Some(plan) = usage.plan.as_deref().or(usage.plan_name.as_deref()) {
            let mut plan_row = row()
                .center_y()
                .gap(10.0)
                .child(budget_label("Plan", t))
                .child(pill(t, plan, t.accent_soft, t.accent_ink, Some(t.accent_border)));
            if usage.payg_enabled == Some(true) || usage.vibe_payg_enabled == Some(true) {
                plan_row = plan_row.child(pill(
                    t,
                    "Pay-as-you-go",
                    t.warn_bg,
                    t.warn,
                    Some(t.warn),
                ));
            }
            body = body.child(plan_row);
        }
        for (label, budget) in [
            ("Vibe allowance", usage.vibe_budget.as_ref()),
            ("API usage", usage.api_budget.as_ref()),
        ] {
            let Some(budget) = budget else { continue };
            let (fill, fg) = if budget.usage_percentage >= 90.0 {
                (t.err_bg, t.err)
            } else if budget.usage_percentage >= 70.0 {
                (t.warn_bg, t.warn)
            } else {
                (t.ok_bg, t.ok)
            };
            let currency = budget.currency.as_deref().unwrap_or("USD");
            let reset = budget
                .reset_at
                .as_deref()
                .and_then(|raw| raw.split('T').next())
                .map_or_else(String::new, |date| format!(" · resets {date}"));
            body = body.child(
                row()
                    .center_y()
                    .gap(10.0)
                    .child(budget_label(label, t))
                    .child(pill(
                        t,
                        &format!("{:.1}% used", budget.usage_percentage),
                        fill,
                        fg,
                        None,
                    ))
                    .child(
                        text(format!(
                            "{:.2} of {:.2} {currency}{reset}",
                            budget.used(),
                            budget.initial_budget
                        ))
                        .font(t.body)
                        .color(t.ink_muted),
                    ),
            );
        }
    } else {
        body = body.child(
            text(if state.usage_loading {
                "Reading plan usage…"
            } else {
                "Plan usage has not been read yet."
            })
            .font(t.body)
            .color(t.ink_muted),
        );
    }

    col()
        .key("usage-panel")
        .w_full()
        .gap(12.0)
        .px(16.0)
        .py(14.0)
        .radius(10.0)
        .fill(t.panel)
        .border(1.0, t.border)
        .child(header)
        .child(body)
}

fn budget_label(label: &str, t: &ConsoleTheme) -> El {
    text(label).font(t.body).color(t.ink_muted).w(150.0)
}

fn build_empty_state(t: &ConsoleTheme) -> El {
    col()
        .key("accounts-empty")
        .w_full()
        .py(48.0)
        .px(24.0)
        .center()
        .gap(10.0)
        .radius(10.0)
        .fill(t.panel)
        .border(1.0, t.border)
        .child(
            text("No Mistral accounts configured")
                .font(t.section_title)
                .color(t.ink),
        )
        .child(
            text("Add an API key with an optional HTTP or SOCKS5 proxy, or sign in through Mistral Console PKCE.")
                .font(t.body)
                .color(t.ink_muted),
        )
        .child(
            row()
                .pt(6.0)
                .gap(10.0)
                .child(
                    Button::new("Add Account")
                        .icon(&icons::PLUS)
                        .variant(ButtonVariant::Contrast)
                        .control_size(ControlSize::Large)
                        .on_press(|s: &mut AppState| s.open_add_account())
                        .build(&t.kit)
                        .key("empty-add-account"),
                )
                .child(
                    Button::new("Browser Sign-In")
                        .icon(&icons::EXTERNAL)
                        .variant(ButtonVariant::Neutral)
                        .control_size(ControlSize::Large)
                        .on_press_tx(|s: &mut AppState, tx| {
                            s.open_add_account();
                            s.start_browser_login(tx);
                        })
                        .build(&t.kit)
                        .key("empty-browser-signin"),
                ),
        )
}

fn build_account_row(acc: &AccountSummary, testing: bool, t: &ConsoleTheme) -> El {
    let health_lower = acc.health.to_ascii_lowercase();
    let active_cooldown = (acc.cooldown_remaining_secs > 0).then_some(acc.cooldown_remaining_secs);
    let (dot_color, is_degraded) = if !acc.enabled {
        (t.ink_faint, false)
    } else if health_lower == "healthy" {
        (t.ok, false)
    } else if health_lower == "untested" && active_cooldown.is_none() {
        (t.info, false)
    } else if health_lower == "cooldown" || active_cooldown.is_some() {
        (t.warn, true)
    } else {
        (t.err, true)
    };

    // Line 1: status dot + label + plan badge + source tag + workspace
    let mut top_line = row()
        .w_full()
        .center_y()
        .gap(8.0)
        .child(el().size(8.0, 8.0).radius(4.0).fill(dot_color).a11y_hidden())
        .child(
            text(&acc.label)
                .font(t.body_medium)
                .color(if acc.enabled { t.ink } else { t.ink_muted })
                .truncate(),
        );

    if let Some(plan) = &acc.plan
        && !plan.trim().is_empty()
    {
        top_line = top_line.child(pill(
            t,
            plan,
            t.accent_soft,
            t.accent,
            Some(t.accent_border),
        ));
    }

    if !acc.source.trim().is_empty() {
        let source_label = match acc.source.as_str() {
            "browser_pkce" | "browser_login" => "PKCE",
            "env_seed" | "env_import" => "ENV",
            "dotenv_seed" => ".env",
            "keyring_seed" => "Keyring",
            "store" | "manual" => "Manual",
            other => other,
        };
        top_line = top_line.child(pill(
            t,
            source_label,
            t.recessed,
            t.ink_muted,
            Some(t.border_subtle),
        ));
    }

    if let Some(ws) = acc.workspace_name.as_deref().or(acc.email.as_deref()) {
        top_line = top_line.child(
            text(ws)
                .font(t.small)
                .color(t.ink_faint)
                .truncate(),
        );
    }

    // Line 2: masked key preview + per-account proxy pill + optional api_base
    let key_preview = if acc.key_preview.is_empty() {
        "••••"
    } else {
        &acc.key_preview
    };

    let proxy_chip = if acc.has_proxy {
        let proxy_text = acc
            .proxy_url_display
            .as_deref()
            .unwrap_or("Proxy configured");
        row()
            .h(20.0)
            .px(7.0)
            .gap(5.0)
            .center_y()
            .radius(4.0)
            .fill(t.info_bg)
            .border(1.0, t.info.alpha(0.28))
            .child(icon(&icons::PROXY, 11.0).color(t.info).a11y_hidden())
            .child(
                text(proxy_text)
                    .font(t.mono_small)
                    .color(t.info)
                    .truncate(),
            )
    } else {
        row()
            .h(20.0)
            .px(7.0)
            .center_y()
            .radius(4.0)
            .fill(t.recessed)
            .child(text("Direct").font(t.micro).color(t.ink_muted))
    };

    let mut meta_line = row()
        .w_full()
        .pl(16.0)
        .center_y()
        .gap(8.0)
        .child(
            el().h(20.0)
                .px(6.0)
                .center()
                .radius(4.0)
                .fill(t.recessed)
                .child(text(key_preview).font(t.mono_small).color(t.ink_muted)),
        )
        .child(proxy_chip);

    if let Some(base) = &acc.api_base {
        let normalized = base.trim().trim_end_matches('/');
        if !normalized.is_empty()
            && !normalized.eq_ignore_ascii_case("https://api.mistral.ai")
            && !normalized.eq_ignore_ascii_case("https://api.mistral.ai/v1")
        {
            let short_base = normalized
                .trim_start_matches("https://")
                .trim_start_matches("http://");
            meta_line = meta_line.child(
                text(short_base)
                    .font(t.mono_small)
                    .color(t.ink_faint)
                    .truncate(),
            );
        }
    }

    let mut identity_col = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(5.0)
        .child(top_line)
        .child(meta_line);

    let error_text = acc
        .permanent_failure_reason
        .as_deref()
        .or(acc.last_error.as_deref());

    if is_degraded || error_text.is_some() {
        let detail = match (active_cooldown, error_text) {
            (Some(secs), Some(err)) => format!("Cooldown {secs}s · {err}"),
            (Some(secs), None) => format!("Cooldown {secs}s"),
            (None, Some(err)) => err.to_owned(),
            (None, None) => format!("Status: {}", acc.health),
        };
        let (strip_bg, strip_fg) = if active_cooldown.is_some() {
            (t.warn_bg, t.warn)
        } else {
            (t.err_bg, t.err)
        };
        identity_col = identity_col.child(
            row()
                .key(format!("degraded-{}", acc.id))
                .ml(16.0)
                .px(8.0)
                .py(4.0)
                .radius(4.0)
                .fill(strip_bg)
                .child(
                    text(detail)
                        .font(t.micro)
                        .color(strip_fg)
                        .w_full()
                        .wrap(),
                ),
        );
    }

    // Tabular metric cells
    let req_cell = col()
        .w(92.0)
        .gap(1.0)
        .child(
            text(format!("{} ok", format_compact_number(acc.requests_ok)))
                .font(t.mono_small)
                .color(t.ink),
        )
        .child(
            text(format!("{} err", acc.requests_err))
                .font(t.mono_small)
                .color(if acc.requests_err > 0 { t.warn } else { t.ink_faint }),
        );

    let total_tok = acc.prompt_tokens.saturating_add(acc.completion_tokens);
    let tok_cell = text(format_compact_number(total_tok))
        .font(t.mono_small)
        .color(t.ink)
        .w(74.0);

    let lat_text = acc
        .last_latency_ms
        .map(|ms| format!("{ms} ms"))
        .unwrap_or_else(|| "—".into());
    let lat_cell = text(lat_text)
        .font(t.mono_small)
        .color(t.ink_muted)
        .w(66.0);

    let weight_cell = text(format!("P{} · {}x", acc.priority, acc.weight))
        .font(t.mono_small)
        .color(t.ink_muted)
        .w(58.0);

    // Row actions
    let id_toggle = acc.id.clone();
    let id_reset = acc.id.clone();
    let id_test = acc.id.clone();
    let id_edit = acc.id.clone();
    let id_del = acc.id.clone();
    let label_del = acc.label.clone();

    let needs_reset = acc.cooldown_remaining_secs > 0
        || acc.health.eq_ignore_ascii_case("auth_error")
        || acc.health.eq_ignore_ascii_case("permanent_failure")
        || acc.health.eq_ignore_ascii_case("cooldown");

    let mut controls = row()
        .w(246.0)
        .center_y()
        .justify_end()
        .gap(6.0)
        .child(
            Switch::new(acc.enabled)
                .label(format!("Enable {}", acc.label))
                .hide_label()
                .flat()
                .on_toggle(move |s: &mut AppState| s.toggle_account_enabled(id_toggle.clone()))
                .build(&t.kit)
                .key(format!("toggle-{}", acc.id)),
        );

    if needs_reset {
        controls = controls.child(
            Button::new("Reset")
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut AppState| s.clear_account_cooldown(id_reset.clone()))
                .build(&t.kit)
                .key(format!("reset-{}", acc.id)),
        );
    }

    let controls = controls
        .child(
            Button::new(if testing { "…" } else { "Test" })
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Small)
                .disabled(testing)
                .on_press(move |s: &mut AppState| s.test_account(id_test.clone()))
                .build(&t.kit)
                .key(format!("test-{}", acc.id)),
        )
        .child(
            Button::new("Edit")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut AppState| s.open_edit_account(&id_edit))
                .build(&t.kit)
                .key(format!("edit-{}", acc.id)),
        )
        .child(
            Button::new("Delete")
                .variant(ButtonVariant::Danger)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut AppState| {
                    s.request_delete_account(id_del.clone(), label_del.clone());
                })
                .build(&t.kit)
                .key(format!("delete-{}", acc.id)),
        );

    row()
        .key(format!("account-row-{}", acc.id))
        .w_full()
        .px(18.0)
        .py(13.0)
        .center_y()
        .gap(16.0)
        .hover(t.row_hover)
        .child(identity_col)
        .child(req_cell)
        .child(tok_cell)
        .child(lat_cell)
        .child(weight_cell)
        .child(controls)
}

pub fn build_dialogs(state: &AppState, t: &ConsoleTheme, overlays: &mut Vec<El>) {
    if state.account_dialog_open {
        let form = &state.account_form;
        let is_edit = matches!(form.mode, AccountDialogMode::Edit(_));
        let title = if is_edit {
            "Edit Account"
        } else {
            "Add Mistral Account"
        };
        let description = if is_edit {
            "Update credentials, per-account proxy routing, or failover weights."
        } else {
            "Connect via API key or Mistral Console PKCE sign-in, with optional per-account proxy."
        };

        let mut body = col()
            .key("account-form-body")
            .w_full()
            .px(20.0)
            .pb(20.0)
            .gap(14.0);

        if !is_edit {
            body = body.child(build_browser_login_box(&state.browser_login, t));
        }

        let label_field = Field::new()
            .label("Account Label")
            .control(
                TextInput::new(&form.label)
                    .label("Account Label")
                    .placeholder("e.g. Campus EDU Primary or Work Studio EU")
                    .width(None)
                    .on_edit(|s: &mut AppState| &mut s.account_form.label)
                    .on_change(|s: &mut AppState, _| {
                        s.account_form.error = None;
                    })
                    .build(&t.kit)
                    .key("form-label"),
            )
            .build(&t.kit);

        let api_key_placeholder = if is_edit {
            "Leave blank to keep existing API key"
        } else {
            "Paste Mistral API key"
        };
        let api_key_field = Field::new()
            .label(if is_edit {
                "API Key (optional)"
            } else {
                "Mistral API Key"
            })
            .control(
                TextInput::new(&form.api_key)
                    .label("Mistral API Key")
                    .placeholder(api_key_placeholder)
                    .width(None)
                    .secure()
                    .on_edit(|s: &mut AppState| &mut s.account_form.api_key)
                    .on_change(|s: &mut AppState, _| {
                        s.account_form.error = None;
                    })
                    .build(&t.kit)
                    .key("form-api-key"),
            )
            .build(&t.kit);

        let proxy_field = Field::new()
            .label("Per-Account Proxy URL")
            .control(
                TextInput::new(&form.proxy_url)
                    .label("Per-Account Proxy URL")
                    .placeholder("http://127.0.0.1:8080 or socks5h://user:pass@host:1080")
                    .width(None)
                    .on_edit(|s: &mut AppState| &mut s.account_form.proxy_url)
                    .on_change(|s: &mut AppState, _| {
                        s.account_form.error = None;
                    })
                    .build(&t.kit)
                    .key("form-proxy-url"),
            )
            .suffix("Optional HTTP(S) or SOCKS5(h) egress proxy dedicated to this account. Leave blank for direct routing.")
            .build(&t.kit);

        let advanced_row = row()
            .w_full()
            .gap(12.0)
            .items_start()
            .child(
                col().grow(1.0).min_w(0.0).child(
                    Field::new()
                        .label("Custom API Base (optional)")
                        .control(
                            TextInput::new(&form.api_base)
                                .label("Custom API Base")
                                .placeholder("https://api.mistral.ai")
                                .width(None)
                                .on_edit(|s: &mut AppState| &mut s.account_form.api_base)
                                .build(&t.kit)
                                .key("form-api-base"),
                        )
                        .build(&t.kit),
                ),
            )
            .child(
                col().w(88.0).child(
                    Field::new()
                        .label("Priority")
                        .control(
                            TextInput::new(&form.priority)
                                .label("Priority")
                                .placeholder("100")
                                .width(None)
                                .on_edit(|s: &mut AppState| &mut s.account_form.priority)
                                .build(&t.kit)
                                .key("form-priority"),
                        )
                        .build(&t.kit),
                ),
            )
            .child(
                col().w(78.0).child(
                    Field::new()
                        .label("Weight")
                        .control(
                            TextInput::new(&form.weight)
                                .label("Weight")
                                .placeholder("1")
                                .width(None)
                                .on_edit(|s: &mut AppState| &mut s.account_form.weight)
                                .build(&t.kit)
                                .key("form-weight"),
                        )
                        .build(&t.kit),
                ),
            );

        body = body
            .child(label_field)
            .child(api_key_field)
            .child(proxy_field)
            .child(advanced_row);

        if let Some(err) = &form.error {
            body = body.child(
                row()
                    .key("form-error")
                    .role("alert")
                    .w_full()
                    .px(10.0)
                    .py(8.0)
                    .radius(6.0)
                    .fill(t.err_bg)
                    .border(1.0, t.err.alpha(0.35))
                    .child(
                        text(err)
                            .font(t.small_medium)
                            .color(t.err)
                            .w_full()
                            .wrap(),
                    ),
            );
        }

        let footer = row()
            .w_full()
            .pt(6.0)
            .center_y()
            .justify_between()
            .child(
                row()
                    .center_y()
                    .gap(8.0)
                    .child(
                        Switch::new(form.enabled)
                            .label("Enabled")
                            .hide_label()
                            .flat()
                            .on_toggle(|s: &mut AppState| {
                                s.account_form.enabled = !s.account_form.enabled;
                            })
                            .build(&t.kit)
                            .key("form-enabled"),
                    )
                    .child(
                        text(if form.enabled {
                            "Enabled for routing"
                        } else {
                            "Disabled"
                        })
                        .font(t.small)
                        .color(t.ink_muted),
                    ),
            )
            .child(
                row()
                    .gap(8.0)
                    .child(
                        Button::new("Cancel")
                            .variant(ButtonVariant::Ghost)
                            .control_size(ControlSize::Large)
                            .disabled(form.submitting)
                            .on_press(|s: &mut AppState| s.close_account_dialog())
                            .build(&t.kit)
                            .key("form-cancel"),
                    )
                    .child(
                        Button::new(if form.submitting {
                            "Saving…"
                        } else if is_edit {
                            "Save Changes"
                        } else {
                            "Add Account"
                        })
                        .variant(ButtonVariant::Contrast)
                        .control_size(ControlSize::Large)
                        .disabled(form.submitting)
                        .on_press(|s: &mut AppState| s.submit_account_form())
                        .build(&t.kit)
                        .key("form-submit"),
                    ),
            );

        body = body.child(footer);

        Dialog::new("account", title)
            .description(description)
            .open(true)
            .width(560.0)
            .fit()
            .close_disabled(form.submitting)
            .on_close(|s: &mut AppState| s.close_account_dialog())
            .child(body)
            .build(&t.kit, overlays);
    }

    if let Some((_, label)) = &state.delete_confirm {
        let confirm_body = col()
            .key("delete-confirm-body")
            .w_full()
            .px(20.0)
            .pb(20.0)
            .gap(16.0)
            .child(
                text(format!(
                    "Remove \"{label}\" from the proxy pool? Active connections will fail over to remaining enabled accounts."
                ))
                .font(t.body)
                .color(t.ink_muted)
                .w_full()
                .wrap(),
            )
            .child(
                row()
                    .w_full()
                    .justify_end()
                    .gap(8.0)
                    .child(
                        Button::new("Cancel")
                            .variant(ButtonVariant::Ghost)
                            .control_size(ControlSize::Large)
                            .on_press(|s: &mut AppState| s.cancel_delete_account())
                            .build(&t.kit)
                            .key("delete-cancel"),
                    )
                    .child(
                        Button::new("Delete Account")
                            .variant(ButtonVariant::Danger)
                            .control_size(ControlSize::Large)
                            .on_press(|s: &mut AppState| s.confirm_delete_account())
                            .build(&t.kit)
                            .key("delete-confirm"),
                    ),
            );

        Dialog::new("delete-account", "Delete Account?")
            .open(true)
            .width(420.0)
            .fit()
            .on_close(|s: &mut AppState| s.cancel_delete_account())
            .child(confirm_body)
            .build(&t.kit, overlays);
    }
}

fn build_browser_login_box(login: &BrowserLoginState, t: &ConsoleTheme) -> El {
    let mut box_el = col()
        .key("pkce-box")
        .w_full()
        .px(12.0)
        .py(10.0)
        .gap(8.0)
        .radius(7.0)
        .fill(t.recessed)
        .border(1.0, t.border);

    let top = row()
        .w_full()
        .center_y()
        .justify_between()
        .gap(10.0)
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(
                    text("Mistral Console Browser Sign-In (PKCE)")
                        .font(t.small_medium)
                        .color(t.ink),
                )
                .child(
                    text("Authenticates with Mistral Vibe OAuth and imports a fresh API key automatically.")
                        .font(t.micro)
                        .color(t.ink_muted)
                        .w_full()
                        .wrap(),
                ),
        )
        .child(
            Button::new(match login {
                BrowserLoginState::Starting => "Starting…",
                BrowserLoginState::Waiting { .. } => "Restart",
                _ => "Sign In",
            })
            .icon(&icons::EXTERNAL)
            .variant(ButtonVariant::Neutral)
            .control_size(ControlSize::Regular)
            .disabled(matches!(login, BrowserLoginState::Starting))
            .on_press_tx(|s: &mut AppState, tx| s.start_browser_login(tx))
            .build(&t.kit)
            .key("dialog-pkce-start"),
        );

    box_el = box_el.child(top);

    match login {
        BrowserLoginState::Waiting { sign_in_url, .. } => {
            let url_open = sign_in_url.clone();
            let url_copy = sign_in_url.clone();
            box_el = box_el.child(
                col()
                    .w_full()
                    .gap(6.0)
                    .pt(4.0)
                    .child(
                        row()
                            .w_full()
                            .center_y()
                            .gap(6.0)
                            .child(el().size(6.0, 6.0).radius(3.0).fill(t.accent).a11y_hidden())
                            .child(
                                text("Waiting for browser completion…")
                                    .font(t.micro)
                                    .color(t.accent),
                            )
                            .child(spacer())
                            .child(
                                Button::new("Open Link")
                                    .variant(ButtonVariant::Ghost)
                                    .control_size(ControlSize::Small)
                                    .on_press_tx(move |_: &mut AppState, tx| {
                                        let _ = tx.open_url(&url_open);
                                    })
                                    .build(&t.kit)
                                    .key("pkce-open-url"),
                            )
                            .child(
                                Button::new("Copy Link")
                                    .variant(ButtonVariant::Ghost)
                                    .control_size(ControlSize::Small)
                                    .on_press_tx(move |s: &mut AppState, tx| {
                                        tx.copy(url_copy.clone());
                                        s.set_banner(
                                            crate::state::BannerKind::Info,
                                            "Copied sign-in URL to clipboard.",
                                        );
                                    })
                                    .build(&t.kit)
                                    .key("pkce-copy-url"),
                            ),
                    )
                    .child(
                        el().w_full()
                            .px(8.0)
                            .py(6.0)
                            .radius(5.0)
                            .fill(t.panel)
                            .border(1.0, t.border_subtle)
                            .child(
                                text(sign_in_url)
                                    .font(t.mono_small)
                                    .color(t.ink_muted)
                                    .selectable(true)
                                    .selection_color(t.kit.selection())
                                    .w_full()
                                    .truncate(),
                            ),
                    ),
            );
        }
        BrowserLoginState::Failed(msg) => {
            box_el = box_el.child(
                text(format!("Sign-in error: {msg}"))
                    .font(t.micro)
                    .color(t.err)
                    .w_full()
                    .wrap(),
            );
        }
        BrowserLoginState::Idle | BrowserLoginState::Starting => {}
    }

    box_el
}
