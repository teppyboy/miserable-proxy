//! Precision Swiss/technical instrument console palette, typography, and SVG icon set.

use rune::{Color, TextStyle};
use rune_kit::{Kit, PaletteFocus, PaletteSeed};

fn hex_color(code: &str) -> Color {
    rune::color::hex(code).unwrap_or(Color::BLACK)
}

#[derive(Clone)]
pub struct ConsoleTheme {
    pub dark: bool,
    pub kit: Kit,
    pub ground: Color,
    pub rail: Color,
    pub panel: Color,
    pub raised: Color,
    pub recessed: Color,
    pub border: Color,
    pub border_subtle: Color,
    pub ink: Color,
    pub ink_muted: Color,
    pub ink_faint: Color,
    pub accent: Color,
    pub accent_soft: Color,
    pub accent_border: Color,
    pub accent_ink: Color,
    pub ok: Color,
    pub ok_bg: Color,
    pub warn: Color,
    pub warn_bg: Color,
    pub err: Color,
    pub err_bg: Color,
    pub info: Color,
    pub info_bg: Color,
    pub row_hover: Color,
    pub nav_active_bg: Color,
    pub title_lg: TextStyle,
    pub section_title: TextStyle,
    pub body: TextStyle,
    pub body_medium: TextStyle,
    pub small: TextStyle,
    pub small_medium: TextStyle,
    pub micro: TextStyle,
    pub mono: TextStyle,
    pub mono_small: TextStyle,
}

impl ConsoleTheme {
    pub fn build(dark: bool) -> Self {
        let (ground, rail, panel, raised, recessed, ink, ink_muted, ink_faint, accent) = if dark {
            (
                hex_color("#111317"),
                hex_color("#0E1014"),
                hex_color("#171A20"),
                hex_color("#1E222A"),
                hex_color("#13161B"),
                hex_color("#E8ECF2"),
                hex_color("#95A0B2"),
                hex_color("#687386"),
                hex_color("#F26419"),
            )
        } else {
            (
                hex_color("#F7F6F3"),
                hex_color("#F1EFEA"),
                hex_color("#FFFFFF"),
                hex_color("#FFFFFF"),
                hex_color("#EFEDE8"),
                hex_color("#14161A"),
                hex_color("#5A6270"),
                hex_color("#7A8291"),
                hex_color("#D9520E"),
            )
        };

        let mut kit = Kit::from_palette_focus(
            PaletteSeed { bg: panel, fg: ink, accent },
            PaletteFocus::Accent,
        );
        kit.c.page = ground;
        kit.c.bg_base = panel;
        kit.c.layer_01 = if dark { hex_color("#1C2028") } else { hex_color("#F3F1EC") };
        kit.c.layer_02 = raised;
        kit.c.layer_03 = if dark { hex_color("#252A34") } else { hex_color("#E6E3DC") };
        kit.c.layer_04 = if dark { hex_color("#2F3542") } else { hex_color("#DCD8CF") };
        kit.c.bg_button_neutral = raised;
        kit.c.bg_contrast = accent;
        kit.c.bg_icon_button_contrast = accent;
        kit.c.text_contrast = Color::WHITE;
        kit.c.submit_fg = Color::WHITE;
        kit.c.submit_icon = Color::WHITE;
        kit.c.knob_on = Color::WHITE;
        kit.c.knob = if dark { hex_color("#E8ECF2") } else { Color::WHITE };
        kit.c.text_muted = ink_muted;
        kit.c.text_faint = ink_faint;
        kit.radius.xs = 3.0;
        kit.radius.sm = 5.0;
        kit.radius.md = 7.0;
        kit.radius.lg = 10.0;

        let border = if dark {
            Color::WHITE.alpha(0.095)
        } else {
            Color::BLACK.alpha(0.10)
        };
        let border_subtle = if dark {
            Color::WHITE.alpha(0.06)
        } else {
            Color::BLACK.alpha(0.065)
        };

        let (ok, ok_bg, warn, warn_bg, err, err_bg, info, info_bg) = if dark {
            (
                hex_color("#34D399"),
                hex_color("#10B981").alpha(0.14),
                hex_color("#FBBF24"),
                hex_color("#F59E0B").alpha(0.14),
                hex_color("#F87171"),
                hex_color("#EF4444").alpha(0.14),
                hex_color("#60A5FA"),
                hex_color("#3B82F6").alpha(0.14),
            )
        } else {
            (
                hex_color("#0F8A5F"),
                hex_color("#10B981").alpha(0.12),
                hex_color("#B45309"),
                hex_color("#F59E0B").alpha(0.14),
                hex_color("#C93434"),
                hex_color("#EF4444").alpha(0.11),
                hex_color("#1D63D6"),
                hex_color("#3B82F6").alpha(0.11),
            )
        };

        let accent_soft = accent.alpha(if dark { 0.16 } else { 0.11 });
        let accent_border = accent.alpha(if dark { 0.34 } else { 0.28 });
        let row_hover = if dark { Color::WHITE.alpha(0.03) } else { Color::BLACK.alpha(0.025) };
        let nav_active_bg = if dark {
            Color::WHITE.alpha(0.065)
        } else {
            Color::BLACK.alpha(0.06)
        };

        let title_lg = TextStyle::new(18.0, 600.0).lh(24.0);
        let section_title = TextStyle::new(13.0, 600.0).lh(18.0);
        let body = TextStyle::new(13.0, 400.0).lh(19.0);
        let body_medium = TextStyle::new(13.0, 500.0).lh(19.0);
        let small = TextStyle::new(12.0, 400.0).lh(16.0);
        let small_medium = TextStyle::new(12.0, 500.0).lh(16.0);
        let micro = TextStyle::new(11.0, 500.0).lh(14.0);
        let mono = TextStyle::new(12.0, 400.0).lh(18.0).mono();
        let mono_small = TextStyle::new(11.0, 400.0).lh(15.0).mono();

        Self {
            dark,
            kit,
            ground,
            rail,
            panel,
            raised,
            recessed,
            border,
            border_subtle,
            ink,
            ink_muted,
            ink_faint,
            accent,
            accent_soft,
            accent_border,
            accent_ink: Color::WHITE,
            ok,
            ok_bg,
            warn,
            warn_bg,
            err,
            err_bg,
            info,
            info_bg,
            row_hover,
            nav_active_bg,
            title_lg,
            section_title,
            body,
            body_medium,
            small,
            small_medium,
            micro,
            mono,
            mono_small,
        }
    }
}

pub mod icons {
    use rune::Icon;

    pub static ACCOUNTS: Icon = Icon {
        name: "mp-accounts",
        view: 16.0,
        body: r#"<circle cx="6" cy="5.5" r="2.25" stroke="currentColor" stroke-width="1.25" fill="none"/><path d="M2.25 13c.4-2.2 1.9-3.25 3.75-3.25S9.35 10.8 9.75 13" stroke="currentColor" stroke-width="1.25" stroke-linecap="round" fill="none"/><path d="M10.5 6.5h3.25M12.125 4.875v3.25" stroke="currentColor" stroke-width="1.25" stroke-linecap="round"/>"#,
    };

    pub static MODELS: Icon = Icon {
        name: "mp-models",
        view: 16.0,
        body: r#"<path d="M8 2.25L13.75 5.25L8 8.25L2.25 5.25Z" stroke="currentColor" stroke-width="1.25" stroke-linejoin="round" fill="none"/><path d="M2.25 8.5L8 11.5L13.75 8.5" stroke="currentColor" stroke-width="1.25" stroke-linecap="round" stroke-linejoin="round" fill="none"/><path d="M2.25 11.5L8 14.5L13.75 11.5" stroke="currentColor" stroke-width="1.25" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
    };

    pub static PI_SETUP: Icon = Icon {
        name: "mp-pi-setup",
        view: 16.0,
        body: r#"<path d="M5.5 4.5L2.25 8L5.5 11.5" stroke="currentColor" stroke-width="1.25" stroke-linecap="round" stroke-linejoin="round" fill="none"/><path d="M10.5 4.5L13.75 8L10.5 11.5" stroke="currentColor" stroke-width="1.25" stroke-linecap="round" stroke-linejoin="round" fill="none"/><path d="M8.8 3.25L7.2 12.75" stroke="currentColor" stroke-width="1.25" stroke-linecap="round"/>"#,
    };

    pub static SETTINGS: Icon = Icon {
        name: "mp-settings",
        view: 16.0,
        body: r#"<path d="M2.25 4.5H13.75M2.25 8H13.75M2.25 11.5H13.75" stroke="currentColor" stroke-width="1.25" stroke-linecap="round"/><circle cx="5.5" cy="4.5" r="1.4" fill="currentColor"/><circle cx="10.5" cy="8" r="1.4" fill="currentColor"/><circle cx="6.5" cy="11.5" r="1.4" fill="currentColor"/>"#,
    };

    pub static REFRESH: Icon = Icon {
        name: "mp-refresh",
        view: 16.0,
        body: r#"<path d="M13 8a5 5 0 1 1-1.35-3.42" stroke="currentColor" stroke-width="1.25" stroke-linecap="round" fill="none"/><path d="M13 2.75V5.5H10.25" stroke="currentColor" stroke-width="1.25" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
    };

    pub static PROXY: Icon = Icon {
        name: "mp-proxy",
        view: 16.0,
        body: r#"<circle cx="8" cy="8" r="5.5" stroke="currentColor" stroke-width="1.2" fill="none"/><path d="M2.75 8H13.25M8 2.5C9.5 4 10.25 6 10.25 8C10.25 10 9.5 12 8 13.5C6.5 12 5.75 10 5.75 8C5.75 6 6.5 4 8 2.5Z" stroke="currentColor" stroke-width="1.1" fill="none"/>"#,
    };

    pub static EXTERNAL: Icon = Icon {
        name: "mp-external",
        view: 16.0,
        body: r#"<path d="M9.5 2.75H13.25V6.5M13 3L7.5 8.5" stroke="currentColor" stroke-width="1.25" stroke-linecap="round" stroke-linejoin="round" fill="none"/><path d="M12.25 9.25V12.25A1 1 0 0 1 11.25 13.25H3.75A1 1 0 0 1 2.75 12.25V4.75A1 1 0 0 1 3.75 3.75H6.75" stroke="currentColor" stroke-width="1.25" stroke-linecap="round" fill="none"/>"#,
    };

    pub static PLUS: Icon = Icon {
        name: "mp-plus",
        view: 16.0,
        body: r#"<path d="M8 3.25V12.75M3.25 8H12.75" stroke="currentColor" stroke-width="1.4" stroke-linecap="round"/>"#,
    };

    pub static TRASH: Icon = Icon {
        name: "mp-trash",
        view: 16.0,
        body: r#"<path d="M3 4.5H13M6 4.5V3.25A.75.75 0 0 1 6.75 2.5H9.25A.75.75 0 0 1 10 3.25V4.5M4.5 4.5L5 12.75A1 1 0 0 0 6 13.75H10A1 1 0 0 0 11 12.75L11.5 4.5" stroke="currentColor" stroke-width="1.2" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
    };
}
