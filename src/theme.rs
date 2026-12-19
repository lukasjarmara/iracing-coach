//! Colours and widget styles shared by the main window and the settings window.

use eframe::egui::{
    self, Color32, CornerRadius, FontFamily, FontId, Margin, Stroke, TextStyle, Vec2,
};

pub const BG_COLOR: Color32 = Color32::from_rgb(0x0D, 0x10, 0x13);
pub const SURFACE_COLOR: Color32 = Color32::from_rgb(0x14, 0x19, 0x1E);
pub const SUBTLE_COLOR: Color32 = Color32::from_rgb(0x1B, 0x21, 0x27);
pub const BORDER_COLOR: Color32 = Color32::from_rgb(0x28, 0x31, 0x3A);
pub const INK_COLOR: Color32 = Color32::from_rgb(0xEB, 0xF0, 0xF4);
pub const INK_MUTED: Color32 = Color32::from_rgb(0x9A, 0xA6, 0xB2);
pub const REF_BLUE: Color32 = Color32::from_rgb(0x5C, 0x97, 0xFF);
pub const COMP_ORANGE: Color32 = Color32::from_rgb(0xFF, 0x7A, 0x3D);
pub const GAIN_GREEN: Color32 = Color32::from_rgb(0x2B, 0xD4, 0x94);
pub const BRAKE_RED: Color32 = Color32::from_rgb(0xF0, 0x4E, 0x5A);
pub const ABS_AMBER: Color32 = Color32::from_rgb(0xFF, 0xC8, 0x3D);
/// Fill of the button that does the main thing on a screen; white text on it.
pub const PRIMARY: Color32 = Color32::from_rgb(0x25, 0x5F, 0xCC);

const CONTROL: Color32 = Color32::from_rgb(0x25, 0x2D, 0x36);
/// Keeps an empty checkbox and text field visible.
const EDGE: Color32 = Color32::from_rgb(0x3D, 0x49, 0x55);
const CONTROL_HOVER: Color32 = Color32::from_rgb(0x31, 0x3B, 0x46);
const CONTROL_ACTIVE: Color32 = Color32::from_rgb(0x3B, 0x47, 0x54);

pub fn primary_button(text: &str) -> egui::Button<'_> {
    egui::Button::new(egui::RichText::new(text).color(Color32::WHITE)).fill(PRIMARY)
}

pub fn apply(ctx: &egui::Context) {
    // The colours are made for dark, whatever theme Windows uses.
    ctx.set_theme(egui::Theme::Dark);
    let mut style = (*ctx.style()).clone();

    for (text_style, size) in [
        (TextStyle::Small, 11.5),
        (TextStyle::Body, 13.5),
        (TextStyle::Button, 13.0),
        (TextStyle::Heading, 20.0),
    ] {
        style
            .text_styles
            .insert(text_style, FontId::new(size, FontFamily::Proportional));
    }
    style.text_styles.insert(
        TextStyle::Monospace,
        FontId::new(12.5, FontFamily::Monospace),
    );
    style.spacing.button_padding = Vec2::new(9.0, 4.0);
    style.spacing.interact_size.y = 26.0;
    style.spacing.menu_margin = Margin::same(8);

    let v = &mut style.visuals;
    v.panel_fill = BG_COLOR;
    v.window_fill = SURFACE_COLOR;
    v.window_stroke = Stroke::new(1.0, BORDER_COLOR);
    v.faint_bg_color = SUBTLE_COLOR;
    v.extreme_bg_color = Color32::from_rgb(0x09, 0x0B, 0x0D);
    v.hyperlink_color = REF_BLUE;
    v.selection.bg_fill = Color32::from_rgb(0x1E, 0x3A, 0x6B);
    v.selection.stroke = Stroke::new(1.0, INK_COLOR);

    let w = &mut v.widgets;
    w.noninteractive.bg_fill = SURFACE_COLOR;
    w.noninteractive.bg_stroke = Stroke::new(1.0, BORDER_COLOR);
    w.noninteractive.fg_stroke = Stroke::new(1.0, INK_COLOR);
    for (widget, fill, ink) in [
        (
            &mut w.inactive,
            CONTROL,
            Color32::from_rgb(0xD2, 0xDA, 0xE1),
        ),
        (&mut w.hovered, CONTROL_HOVER, INK_COLOR),
        (&mut w.active, CONTROL_ACTIVE, INK_COLOR),
        (&mut w.open, CONTROL_HOVER, INK_COLOR),
    ] {
        widget.bg_fill = fill;
        widget.weak_bg_fill = fill;
        widget.bg_stroke = Stroke::new(1.0, EDGE);
        widget.fg_stroke = Stroke::new(1.0, ink);
        widget.corner_radius = CornerRadius::same(5);
    }
    w.noninteractive.corner_radius = CornerRadius::same(5);
    ctx.set_style(style);
}
