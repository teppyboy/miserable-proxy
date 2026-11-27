//! Pi Integration view: configure `models.json` generation, preview live JSON, copy, or write to `~/.pi/agent/models.json`.

use rune::{El, ScrollSpec, col, el, row, text};
use rune_kit::{
    Button, ButtonVariant, ControlSize, Divider, Field, ScrollBar, SegmentedControl, TextInput,
};

use crate::state::{AppState, BannerKind};
use crate::theme::ConsoleTheme;
use crate::views::pill;

pub fn build_view(state: &AppState, t: &ConsoleTheme) -> El {
    let config_card = col()
        .key("pi-config-panel")
        .w(396.0)
        .padding(20.0)
        .gap(16.0)
        .radius(10.0)
        .fill(t.panel)
        .border(1.0, t.border)
        .child(
            col()
                .gap(3.0)
                .child(
                    text("Provider Configuration")
                        .font(t.section_title)
                        .color(t.ink),
                )
                .child(
                    text("Generates an OpenAI-compatible provider block for Pi coding agents.")
                        .font(t.small)
                        .color(t.ink_muted)
                        .w_full()
                        .wrap(),
                ),
        )
        .child(
            Field::new()
                .label("Provider Name")
                .control(
                    TextInput::new(&state.pi_provider)
                        .label("Provider Name")
                        .placeholder("mistral-vibe")
                        .width(None)
                        .on_edit(|s: &mut AppState| &mut s.pi_provider)
                        .on_change(|s: &mut AppState, _| s.rebuild_local_pi_preview())
                        .build(&t.kit)
                        .key("pi-provider-input"),
                )
                .build(&t.kit),
        )
        .child(
            Field::new()
                .label("Proxy Base URL")
                .control(
                    TextInput::new(&state.pi_base_url)
                        .label("Proxy Base URL")
                        .placeholder("http://127.0.0.1:8787/v1")
                        .width(None)
                        .on_edit(|s: &mut AppState| &mut s.pi_base_url)
                        .on_change(|s: &mut AppState, _| s.rebuild_local_pi_preview())
                        .build(&t.kit)
                        .key("pi-baseurl-input"),
                )
                .build(&t.kit),
        )
        .child(
            Field::new()
                .label("API Key Placeholder")
                .control(
                    TextInput::new(&state.pi_api_key)
                        .label("API Key Placeholder")
                        .placeholder("miserable-proxy")
                        .width(None)
                        .on_edit(|s: &mut AppState| &mut s.pi_api_key)
                        .on_change(|s: &mut AppState, _| s.rebuild_local_pi_preview())
                        .build(&t.kit)
                        .key("pi-apikey-input"),
                )
                .suffix("Use your configured proxy bearer token if auth is enabled, or any non-empty placeholder for local mode.")
                .build(&t.kit),
        )
        .child(
            col()
                .w_full()
                .gap(8.0)
                .child(text("Discovery Mode").font(t.small_medium).color(t.ink))
                .child(
                    SegmentedControl::new(
                        &["Explicit Models", "Dynamic Discovery"],
                        Some(if state.pi_dynamic { 1 } else { 0 }),
                    )
                    .label("Pi model discovery mode")
                    .width(Some(354.0))
                    .on_pick(|s: &mut AppState, idx, _| {
                        s.pi_dynamic = idx == 1;
                        s.rebuild_local_pi_preview();
                        s.fetch_pi_config();
                    })
                    .build(&t.kit)
                    .key("pi-mode-segmented"),
                )
                .child(
                    text(if state.pi_dynamic {
                        "Omits the static models list so pi-openai-model-discovery queries /v1/models at startup."
                    } else {
                        "Embeds the full Mistral Vibe model catalog with context windows and reasoning metadata."
                    })
                    .font(t.micro)
                    .color(t.ink_muted)
                    .w_full()
                    .wrap(),
                ),
        )
        .child(Divider::horizontal().build(&t.kit))
        .child(
            col()
                .w_full()
                .gap(10.0)
                .child(
                    row()
                        .w_full()
                        .center_y()
                        .gap(6.0)
                        .child(text("Target:").font(t.micro).color(t.ink_faint))
                        .child(
                            text(&state.pi_default_path)
                                .font(t.mono_small)
                                .color(t.ink_muted)
                                .truncate(),
                        ),
                )
                .child(
                    row()
                        .w_full()
                        .gap(8.0)
                        .child(
                            Button::new(if state.writing_pi {
                                "Writing…"
                            } else {
                                "Write models.json"
                            })
                            .variant(ButtonVariant::Contrast)
                            .control_size(ControlSize::Large)
                            .disabled(state.writing_pi)
                            .on_press(|s: &mut AppState| s.write_pi_config())
                            .build(&t.kit)
                            .key("pi-write-btn"),
                        )
                        .child(
                            Button::new("Copy JSON")
                                .icon(t.kit.glyph.copy)
                                .variant(ButtonVariant::Neutral)
                                .control_size(ControlSize::Large)
                                .on_press_tx(|s: &mut AppState, tx| {
                                    tx.copy(s.pi_pretty_json.clone());
                                    s.set_banner(
                                        BannerKind::Info,
                                        "Copied Pi models.json to clipboard.",
                                    );
                                })
                                .build(&t.kit)
                                .key("pi-copy-btn"),
                        ),
                ),
        );

    let preview_panel = col()
        .key("pi-json-panel")
        .grow(1.0)
        .min_w(0.0)
        .h(580.0)
        .radius(10.0)
        .fill(t.panel)
        .border(1.0, t.border)
        .child(
            row()
                .w_full()
                .h(44.0)
                .px(16.0)
                .center_y()
                .justify_between()
                .fill(t.recessed)
                .child(
                    row()
                        .center_y()
                        .gap(8.0)
                        .child(
                            text("models.json Preview")
                                .font(t.small_medium)
                                .color(t.ink),
                        )
                        .child(pill(
                            t,
                            if state.pi_dynamic {
                                "Dynamic"
                            } else {
                                "Explicit"
                            },
                            t.accent_soft,
                            t.accent,
                            Some(t.accent_border),
                        )),
                )
                .child(
                    Button::new("Copy")
                        .icon(t.kit.glyph.copy)
                        .variant(ButtonVariant::Ghost)
                        .control_size(ControlSize::Small)
                        .on_press_tx(|s: &mut AppState, tx| {
                            tx.copy(s.pi_pretty_json.clone());
                            s.set_banner(BannerKind::Info, "Copied Pi models.json to clipboard.");
                        })
                        .build(&t.kit)
                        .key("pi-preview-copy"),
                ),
        )
        .child(Divider::horizontal().build(&t.kit))
        .child(
            col()
                .key("pi-json-scroll")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .shrink()
                .padding(16.0)
                .child(
                    el().w_full().child(
                        text(&state.pi_pretty_json)
                            .font(t.mono)
                            .color(t.ink)
                            .selectable(true)
                            .selection_color(t.kit.selection())
                            .w_full()
                            .wrap(),
                    ),
                )
                .scroll(ScrollSpec::default())
                .scroll_bar(&t.kit),
        );

    row()
        .key("pi-setup-view")
        .w_full()
        .items_start()
        .gap(20.0)
        .child(config_card)
        .child(preview_panel)
}
