//! Fogbreak Monterey Shale / Carmel Stone theme and Geist >= 12px typography alignment.
#![cfg(target_arch = "wasm32")]
#![forbid(unsafe_code)]

use egui::{Color32, Context, Stroke, Visuals};
use fogbreak_craft_theme::{
    CARMEL_STONE_HEX, CARMEL_STONE_RGB, EmbeddedChrome, FOGBREAK_TEAL_RGB, FONT_FAMILY_MONO, FONT_FAMILY_SANS,
    MIN_FONT_SIZE_PX, MONTEREY_SHALE_HEX, MONTEREY_SHALE_RGB, clamp_font_size, palette,
};
use solidcraft_theme::{Custom, Tokens};

fn to_color32(rgb: [u8; 3]) -> Color32 {
    Color32::from_rgb(rgb[0], rgb[1], rgb[2])
}

pub fn apply_craft_theme(ctx: &Context, dark: bool) {
    let p = palette(dark);
    let bg = to_color32(if dark { MONTEREY_SHALE_RGB } else { CARMEL_STONE_RGB });
    let surface = to_color32(p.surface);
    let text = to_color32(p.text);
    let muted = to_color32(p.muted_text);
    let border = to_color32(p.border);
    let accent = to_color32(FOGBREAK_TEAL_RGB);
    let warn = to_color32(p.warn);
    let bad = to_color32(p.bad);

    solidcraft_theme::set_dark(dark);
    let mut tokens = Tokens::get();
    tokens.app_bar = bg;
    tokens.app_bar_separator = border;
    tokens.toolbar = surface;
    tokens.panel = surface;
    tokens.panel_header = surface;
    tokens.border = border;
    tokens.text = text;
    tokens.text_dim = muted;
    tokens.accent = accent;
    tokens.on_accent = Color32::WHITE;
    tokens.viewport_top = bg;
    tokens.viewport_bottom = bg;
    tokens.dialog_bg = surface;
    tokens.dialog_body = surface;
    tokens.dialog_footer = surface;
    tokens.dialog_border = border;
    tokens.file_background = bg;
    tokens.file_surface = surface;
    tokens.file_border = border;
    tokens.file_primary = accent;
    tokens.file_primary_ink = Color32::WHITE;
    tokens.error = bad;
    tokens.warning = warn;
    tokens.font_badge = clamp_font_size(tokens.font_badge);
    tokens.font_micro = clamp_font_size(tokens.font_micro);
    tokens.font_panel = clamp_font_size(tokens.font_panel);
    tokens.font_small = clamp_font_size(tokens.font_small);
    tokens.font_caption = clamp_font_size(tokens.font_caption);
    tokens.font_body = clamp_font_size(tokens.font_body);
    tokens.font_label = clamp_font_size(tokens.font_label);
    tokens.font_button = clamp_font_size(tokens.font_button);
    tokens.font_heading = clamp_font_size(tokens.font_heading);
    tokens.font_subtitle = clamp_font_size(tokens.font_subtitle);
    tokens.font_intro = clamp_font_size(tokens.font_intro);
    tokens.font_page_heading = clamp_font_size(tokens.font_page_heading);
    tokens.font_article_heading = clamp_font_size(tokens.font_article_heading);
    tokens.font_title = clamp_font_size(tokens.font_title);

    solidcraft_theme::set_custom(Some(Custom { dark, tokens }));
    solidcraft_theme::apply(ctx);

    ctx.all_styles_mut(|style| {
        let mut visuals = if dark { Visuals::dark() } else { Visuals::light() };
        visuals.dark_mode = dark;
        visuals.panel_fill = surface;
        visuals.window_fill = surface;
        visuals.extreme_bg_color = bg;
        visuals.faint_bg_color = bg;
        visuals.override_text_color = Some(text);
        visuals.selection.bg_fill = accent;
        visuals.selection.stroke = Stroke::new(1.0, Color32::WHITE);
        visuals.hyperlink_color = accent;
        visuals.widgets.noninteractive.bg_fill = surface;
        visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, border);
        visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, text);
        visuals.widgets.inactive.bg_fill = surface;
        visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, border);
        visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, text);
        visuals.widgets.active.bg_fill = accent;
        visuals.widgets.active.fg_stroke = Stroke::new(1.0, Color32::WHITE);
        style.visuals = visuals;

        for font_id in style.text_styles.values_mut() {
            font_id.size = clamp_font_size(font_id.size.max(MIN_FONT_SIZE_PX));
        }
    });

    sync_dom_theme(dark);
}

pub fn sync_dom_theme(dark: bool) {
    let Some(win) = web_sys::window() else { return };
    let Some(doc) = win.document() else { return };
    let Some(root) = doc.document_element() else { return };
    let _ = root.set_attribute("data-theme", if dark { "dark" } else { "light" });
    let _ = root.set_attribute(
        "data-theme-hex",
        if dark { MONTEREY_SHALE_HEX } else { CARMEL_STONE_HEX },
    );
    let _ = root.set_attribute("data-font-sans", FONT_FAMILY_SANS);
    let _ = root.set_attribute("data-font-mono", FONT_FAMILY_MONO);
}

pub fn chrome_config(embedded_chrome: bool) -> EmbeddedChrome {
    if embedded_chrome {
        EmbeddedChrome::embedded()
    } else {
        EmbeddedChrome::standalone()
    }
}
