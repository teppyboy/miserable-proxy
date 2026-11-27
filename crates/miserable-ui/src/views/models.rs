//! Models catalog view: search filter + clean tabular listing of Mistral Vibe models.

use rune::{El, col, el, row, text};
use rune_kit::{Divider, TextInput};

use crate::api::ModelEntry;
use crate::state::{AppState, format_context_window};
use crate::theme::ConsoleTheme;
use crate::views::pill;

pub fn build_view(state: &AppState, t: &ConsoleTheme) -> El {
    let filtered = state.filtered_models();

    let filter_bar = row()
        .key("models-filter-bar")
        .w_full()
        .center_y()
        .justify_between()
        .gap(16.0)
        .child(
            TextInput::new(&state.model_search)
                .label("Search models")
                .placeholder("Filter by model ID, name, publisher, or alias…")
                .leading_icon(t.kit.glyph.search)
                .clear_button()
                .width(Some(360.0))
                .on_edit(|s: &mut AppState| &mut s.model_search)
                .on_action(|s: &mut AppState, _| s.model_search.clear())
                .build(&t.kit)
                .key("models-search-input"),
        )
        .child(
            text(format!(
                "Showing {} of {} models",
                filtered.len(),
                state.models.len()
            ))
            .font(t.small)
            .color(t.ink_muted),
        );

    let mut table = col()
        .key("models-table")
        .w_full()
        .radius(10.0)
        .fill(t.panel)
        .border(1.0, t.border);

    let header = row()
        .key("models-table-header")
        .w_full()
        .h(34.0)
        .px(18.0)
        .center_y()
        .gap(16.0)
        .fill(t.recessed)
        .child(text("MODEL ID").font(t.micro).color(t.ink_faint).w(280.0))
        .child(
            text("DISPLAY NAME")
                .font(t.micro)
                .color(t.ink_faint)
                .grow(1.0),
        )
        .child(text("CONTEXT").font(t.micro).color(t.ink_faint).w(90.0))
        .child(text("MODALITY").font(t.micro).color(t.ink_faint).w(104.0))
        .child(text("REASONING").font(t.micro).color(t.ink_faint).w(180.0));

    table = table
        .child(header)
        .child(Divider::horizontal().build(&t.kit));

    if filtered.is_empty() {
        table = table.child(
            col()
                .w_full()
                .py(36.0)
                .center()
                .child(
                    text(if state.models.is_empty() {
                        "No models cached yet. Click Refresh Catalog to query Mistral."
                    } else {
                        "No models match the current search filter."
                    })
                    .font(t.body)
                    .color(t.ink_muted),
                ),
        );
    } else {
        let count = filtered.len();
        for (i, model) in filtered.into_iter().enumerate() {
            table = table.child(build_model_row(model, t));
            if i + 1 < count {
                table = table.child(
                    el().key(format!("model-sep-{i}"))
                        .h(1.0)
                        .w_full()
                        .fill(t.border_subtle)
                        .a11y_hidden(),
                );
            }
        }
    }

    col()
        .key("models-view")
        .w_full()
        .gap(16.0)
        .child(filter_bar)
        .child(table)
}

fn build_model_row(model: &ModelEntry, t: &ConsoleTheme) -> El {
    let mut id_cell = row().w(280.0).center_y().gap(8.0).child(
        text(&model.id)
            .font(t.mono)
            .color(t.ink)
            .truncate(),
    );
    if model.recommended {
        id_cell = id_cell.child(pill(
            t,
            "Recommended",
            t.accent_soft,
            t.accent,
            Some(t.accent_border),
        ));
    }

    let mut name_col = col().grow(1.0).min_w(0.0).gap(2.0).child(
        text(&model.display_name)
            .font(t.body_medium)
            .color(t.ink)
            .truncate(),
    );
    if !model.aliases.is_empty() {
        name_col = name_col.child(
            text(format!("Aliases: {}", model.aliases.join(", ")))
                .font(t.micro)
                .color(t.ink_faint)
                .truncate(),
        );
    } else if !model.publisher.is_empty() {
        name_col = name_col.child(
            text(&model.publisher)
                .font(t.micro)
                .color(t.ink_faint)
                .truncate(),
        );
    }

    let ctx_text = format_context_window(model.context_window);
    let ctx_cell = col()
        .w(90.0)
        .gap(1.0)
        .child(text(ctx_text).font(t.mono).color(t.ink))
        .children(model.max_output_tokens.map(|out| {
            text(format!("out {}", format_context_window(out)))
                .font(t.mono_small)
                .color(t.ink_faint)
        }));

    let vision_cell = row().w(104.0).center_y().child(if model.supports_vision {
        pill(
            t,
            "Vision",
            t.info_bg,
            t.info,
            Some(t.info.alpha(0.30)),
        )
    } else {
        pill(t, "Text", t.recessed, t.ink_muted, Some(t.border_subtle))
    });

    let reasoning_text = if model.reasoning_levels.is_empty() {
        "—".to_owned()
    } else {
        model.reasoning_levels.join(", ")
    };
    let reasoning_cell = text(reasoning_text)
        .font(if model.reasoning_levels.is_empty() {
            t.small
        } else {
            t.mono_small
        })
        .color(if model.reasoning_levels.is_empty() {
            t.ink_faint
        } else {
            t.ink
        })
        .w(180.0)
        .truncate();

    row()
        .key(format!("model-row-{}", model.id))
        .w_full()
        .px(18.0)
        .py(12.0)
        .center_y()
        .gap(16.0)
        .hover(t.row_hover)
        .child(id_cell)
        .child(name_col)
        .child(ctx_cell)
        .child(vision_cell)
        .child(reasoning_cell)
}
