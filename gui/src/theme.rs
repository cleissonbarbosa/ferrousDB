//! Colors, fonts and widget styling.
//!
//! The neutrals carry the interface; color only ever means state. Each state
//! color is an iron pigment: Prussian blue for selection and the main action,
//! ochre for an edited value, hematite for deletion and errors, green earth
//! for a new row.

use std::sync::Arc;

use egui::{
    epaint::text::{FontTweak, VariationCoords},
    Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Margin, Stroke,
    TextStyle, Theme, Visuals,
};

pub const ROW_HEIGHT: f32 = 27.0;
pub const HEADER_HEIGHT: f32 = 34.0;
/// Distance between a cell's border and its text.
pub const CELL_PADDING: f32 = 10.0;

const SEMIBOLD: &str = "semibold";

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tokens {
    /// Background of data: the grid, the editor, text fields.
    pub surface: Color32,
    /// Subtle alternating row / recessed surface tint.
    pub surface_alt: Color32,
    /// Background of everything around the data (sidebar, bars, headers).
    pub chrome: Color32,
    /// Subtle neutral hover fill for rows, tabs, and list items.
    pub hover: Color32,
    /// Container fill for subtle badges, counters, and keycaps.
    pub badge_fill: Color32,
    /// Soft elevation shadow tint for floating menus, popups, and modals.
    pub shadow: Color32,
    pub line: Color32,
    pub ink: Color32,
    pub muted: Color32,
    pub accent: Color32,
    pub on_accent: Color32,
    pub selection: Color32,
    pub danger: Color32,
    pub danger_fill: Color32,
    pub edited: Color32,
    pub edited_fill: Color32,
    pub inserted: Color32,
    pub inserted_fill: Color32,
}

impl Tokens {
    pub const LIGHT: Tokens = Tokens {
        surface: Color32::from_rgb(0xff, 0xff, 0xff),
        surface_alt: Color32::from_rgb(0xf7, 0xf9, 0xfa),
        chrome: Color32::from_rgb(0xf0, 0xf3, 0xf5),
        hover: Color32::from_rgb(0xe6, 0xed, 0xf1),
        badge_fill: Color32::from_rgb(0xe3, 0xea, 0xee),
        shadow: Color32::from_black_alpha(26),
        line: Color32::from_rgb(0xd6, 0xdd, 0xe2),
        ink: Color32::from_rgb(0x16, 0x1c, 0x20),
        muted: Color32::from_rgb(0x50, 0x5d, 0x66),
        accent: Color32::from_rgb(0x0e, 0x4d, 0x78),
        on_accent: Color32::from_rgb(0xff, 0xff, 0xff),
        selection: Color32::from_rgb(0xd8, 0xe8, 0xf3),
        danger: Color32::from_rgb(0x9b, 0x2c, 0x22),
        danger_fill: Color32::from_rgb(0xf9, 0xe8, 0xe6),
        edited: Color32::from_rgb(0x7a, 0x54, 0x00),
        edited_fill: Color32::from_rgb(0xfc, 0xf2, 0xd9),
        inserted: Color32::from_rgb(0x28, 0x68, 0x4b),
        inserted_fill: Color32::from_rgb(0xe4, 0xf2, 0xea),
    };

    pub const DARK: Tokens = Tokens {
        surface: Color32::from_rgb(0x1b, 0x21, 0x26),
        surface_alt: Color32::from_rgb(0x1f, 0x26, 0x2c),
        chrome: Color32::from_rgb(0x14, 0x19, 0x1d),
        hover: Color32::from_rgb(0x25, 0x2f, 0x36),
        badge_fill: Color32::from_rgb(0x26, 0x31, 0x39),
        shadow: Color32::from_black_alpha(115),
        line: Color32::from_rgb(0x2d, 0x37, 0x3f),
        ink: Color32::from_rgb(0xe6, 0xed, 0xf1),
        muted: Color32::from_rgb(0xa3, 0xb1, 0xba),
        accent: Color32::from_rgb(0x7c, 0xb7, 0xde),
        on_accent: Color32::from_rgb(0x0c, 0x1b, 0x26),
        selection: Color32::from_rgb(0x24, 0x3d, 0x4f),
        danger: Color32::from_rgb(0xf0, 0x99, 0x8e),
        danger_fill: Color32::from_rgb(0x3a, 0x26, 0x26),
        edited: Color32::from_rgb(0xe3, 0xb8, 0x5b),
        edited_fill: Color32::from_rgb(0x36, 0x2f, 0x1d),
        inserted: Color32::from_rgb(0x88, 0xc7, 0xa3),
        inserted_fill: Color32::from_rgb(0x1f, 0x34, 0x2b),
    };

    /// The tokens of the theme `ui` is drawn in.
    pub fn of(ui: &egui::Ui) -> &'static Tokens {
        Self::for_mode(ui.visuals().dark_mode)
    }

    pub fn for_mode(dark: bool) -> &'static Tokens {
        if dark {
            &Self::DARK
        } else {
            &Self::LIGHT
        }
    }
}

pub fn body() -> FontId {
    FontId::new(14.0, FontFamily::Proportional)
}

pub fn small() -> FontId {
    FontId::new(12.0, FontFamily::Proportional)
}

/// Compact font for subtle type tags, badges, and keycaps.
pub fn tiny() -> FontId {
    FontId::new(11.0, FontFamily::Name(SEMIBOLD.into()))
}

pub fn strong() -> FontId {
    FontId::new(14.0, FontFamily::Name(SEMIBOLD.into()))
}

/// For the few words that open a screen.
pub fn title() -> FontId {
    FontId::new(24.0, FontFamily::Name(SEMIBOLD.into()))
}

pub fn mono() -> FontId {
    FontId::new(14.0, FontFamily::Monospace)
}

pub fn mono_small() -> FontId {
    FontId::new(12.0, FontFamily::Monospace)
}

/// Installs the fonts and both themes in `ctx`.
pub fn install(ctx: &egui::Context) {
    ctx.set_fonts(fonts());
    for (theme, tokens) in [(Theme::Light, &Tokens::LIGHT), (Theme::Dark, &Tokens::DARK)] {
        ctx.style_mut_of(theme, |style| {
            style.visuals = visuals(theme == Theme::Dark, tokens);
            style.text_styles = [
                (TextStyle::Small, small()),
                (TextStyle::Body, body()),
                (TextStyle::Button, body()),
                (TextStyle::Heading, strong()),
                (TextStyle::Monospace, mono()),
            ]
            .into();
            let spacing = &mut style.spacing;
            spacing.item_spacing = egui::vec2(8.0, 6.0);
            spacing.button_padding = egui::vec2(12.0, 4.0);
            spacing.interact_size.y = 28.0;
            spacing.menu_margin = Margin::same(5);
            spacing.scroll.floating = false;
            spacing.scroll.bar_width = 9.0;
            spacing.scroll.foreground_color = false;
            spacing.scroll.bar_outer_margin = 0.0;
            spacing.scroll.fade.strength = 0.0;
            style.animation_time = 0.1;
            style.interaction.selectable_labels = false;
        });
    }
}

fn fonts() -> FontDefinitions {
    let next: &'static [u8] =
        include_bytes!("../assets/fonts/AtkinsonHyperlegibleNext-Tabular.ttf");
    let mono: &'static [u8] = include_bytes!("../assets/fonts/AtkinsonHyperlegibleMono.ttf");
    let at_weight = |bytes, weight: f32| {
        Arc::new(FontData::from_static(bytes).tweak(FontTweak {
            coords: VariationCoords::new([(b"wght", weight)]),
            ..Default::default()
        }))
    };

    let mut fonts = FontDefinitions::empty();
    for (name, bytes, weight) in [
        ("next", next, 400.0),
        ("next-semibold", next, 600.0),
        // The Mono file starts at weight 200, too thin to read as code.
        ("mono", mono, 400.0),
    ] {
        fonts
            .font_data
            .insert(name.into(), at_weight(bytes, weight));
    }
    for (family, chain) in [
        (FontFamily::Proportional, ["next", "mono"]),
        (FontFamily::Name(SEMIBOLD.into()), ["next-semibold", "mono"]),
        (FontFamily::Monospace, ["mono", "next"]),
    ] {
        let chain = chain.iter().map(|name| name.to_string()).collect();
        fonts.families.insert(family, chain);
    }
    fonts
}

fn visuals(dark: bool, t: &Tokens) -> Visuals {
    let mut v = if dark {
        Visuals::dark()
    } else {
        Visuals::light()
    };
    let radius = CornerRadius::same(5);
    let hairline = Stroke::new(1.0, t.line);
    let popup_shadow = egui::Shadow {
        offset: [0, 4],
        blur: 14,
        spread: 0,
        color: t.shadow,
    };
    let window_shadow = egui::Shadow {
        offset: [0, 8],
        blur: 24,
        spread: 0,
        color: t.shadow,
    };

    v.override_text_color = Some(t.ink);
    v.weak_text_color = Some(t.muted);
    v.panel_fill = t.chrome;
    v.window_fill = t.surface;
    v.window_stroke = Stroke::new(1.0, t.line.lerp_to_gamma(t.muted, 0.35));
    v.window_corner_radius = CornerRadius::same(8);
    v.menu_corner_radius = CornerRadius::same(6);
    v.window_shadow = window_shadow;
    v.popup_shadow = popup_shadow;
    v.extreme_bg_color = t.surface;
    v.text_edit_bg_color = Some(t.surface);
    v.faint_bg_color = t.surface_alt;
    v.code_bg_color = t.chrome;
    v.hyperlink_color = t.accent;
    v.error_fg_color = t.danger;
    v.warn_fg_color = t.edited;
    v.selection.bg_fill = t.selection;
    v.selection.stroke = Stroke::new(2.0, t.accent);

    let widgets = &mut v.widgets;
    for (state, fill, border) in [
        (&mut widgets.noninteractive, t.chrome, t.line),
        (&mut widgets.inactive, t.surface, t.line),
        (&mut widgets.hovered, t.hover, t.muted),
        (&mut widgets.active, t.selection, t.accent),
        (&mut widgets.open, t.selection, t.muted),
    ] {
        // Scroll bars are the only thing drawn with this one.
        state.bg_fill = t.muted.lerp_to_gamma(t.surface, 0.45);
        state.weak_bg_fill = fill;
        state.bg_stroke = Stroke::new(1.0, border);
        state.fg_stroke = Stroke::new(1.0, t.ink);
        state.corner_radius = radius;
        state.expansion = 0.0;
    }
    widgets.noninteractive.bg_stroke = hairline;
    widgets.noninteractive.bg_fill = t.chrome;
    widgets.hovered.bg_fill = t.muted;
    widgets.active.bg_fill = t.muted;
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn luminance(color: Color32) -> f32 {
        let channel = |value: u8| {
            let c = value as f32 / 255.0;
            if c <= 0.03928 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(color.r()) + 0.7152 * channel(color.g()) + 0.0722 * channel(color.b())
    }

    fn contrast(a: Color32, b: Color32) -> f32 {
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    /// Every text color is readable on every background it is drawn on
    /// (WCAG AA for normal text).
    #[test]
    fn text_has_enough_contrast_in_both_themes() {
        for (name, t) in [("light", &Tokens::LIGHT), ("dark", &Tokens::DARK)] {
            let pairs = [
                ("ink/surface", t.ink, t.surface),
                ("ink/surface_alt", t.ink, t.surface_alt),
                ("ink/chrome", t.ink, t.chrome),
                ("ink/hover", t.ink, t.hover),
                ("ink/badge_fill", t.ink, t.badge_fill),
                ("ink/selection", t.ink, t.selection),
                ("ink/danger_fill", t.ink, t.danger_fill),
                ("ink/edited_fill", t.ink, t.edited_fill),
                ("ink/inserted_fill", t.ink, t.inserted_fill),
                ("muted/surface", t.muted, t.surface),
                ("muted/surface_alt", t.muted, t.surface_alt),
                ("muted/chrome", t.muted, t.chrome),
                ("muted/hover", t.muted, t.hover),
                ("muted/badge_fill", t.muted, t.badge_fill),
                ("muted/selection", t.muted, t.selection),
                ("muted/edited_fill", t.muted, t.edited_fill),
                ("muted/danger_fill", t.muted, t.danger_fill),
                ("muted/inserted_fill", t.muted, t.inserted_fill),
                ("accent/surface", t.accent, t.surface),
                ("accent/chrome", t.accent, t.chrome),
                ("accent/selection", t.accent, t.selection),
                ("on_accent/accent", t.on_accent, t.accent),
                ("danger/surface", t.danger, t.surface),
                ("danger/chrome", t.danger, t.chrome),
                ("danger/danger_fill", t.danger, t.danger_fill),
                ("edited/surface", t.edited, t.surface),
                ("edited/chrome", t.edited, t.chrome),
                ("edited/edited_fill", t.edited, t.edited_fill),
                ("inserted/surface", t.inserted, t.surface),
                ("inserted/chrome", t.inserted, t.chrome),
                ("inserted/inserted_fill", t.inserted, t.inserted_fill),
            ];
            for (pair, text, background) in pairs {
                let ratio = contrast(text, background);
                assert!(ratio >= 4.5, "{name} {pair} is {ratio:.2}");
            }
        }
    }
}
