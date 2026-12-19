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

const PRIMARY_HOVER: Color32 = Color32::from_rgb(0x35, 0x72, 0xE4);
const PRIMARY_ACTIVE: Color32 = Color32::from_rgb(0x1D, 0x4F, 0xAE);

const CONTROL: Color32 = Color32::from_rgb(0x29, 0x32, 0x3C);
const CONTROL_HOVER: Color32 = Color32::from_rgb(0x38, 0x44, 0x51);
const CONTROL_ACTIVE: Color32 = Color32::from_rgb(0x46, 0x54, 0x63);
/// Keeps an empty checkbox and text field visible.
const EDGE: Color32 = Color32::from_rgb(0x4A, 0x58, 0x66);
const EDGE_HOVER: Color32 = Color32::from_rgb(0x5A, 0x6A, 0x7A);

/// The button that does the main thing on a screen.
pub fn primary_button(text: &str, min_size: Vec2) -> impl egui::Widget + '_ {
    move |ui: &mut egui::Ui| {
        with_widgets(
            ui,
            |w| {
                w.inactive.weak_bg_fill = PRIMARY;
                w.hovered.weak_bg_fill = PRIMARY_HOVER;
                w.active.weak_bg_fill = PRIMARY_ACTIVE;
            },
            |ui| {
                let text = egui::RichText::new(text).color(Color32::WHITE);
                ui.add(egui::Button::new(text).min_size(min_size))
            },
        )
    }
}

pub fn checkbox<'a>(on: &'a mut bool, text: &'a str) -> impl egui::Widget + 'a {
    move |ui: &mut egui::Ui| {
        let ticked = *on;
        with_widgets(
            ui,
            |w| {
                for state in [&mut w.inactive, &mut w.hovered, &mut w.active] {
                    state.corner_radius = CornerRadius::same(3);
                }
                if ticked {
                    w.inactive.bg_fill = PRIMARY;
                    w.hovered.bg_fill = PRIMARY_HOVER;
                    w.active.bg_fill = PRIMARY_ACTIVE;
                }
            },
            |ui| ui.add(egui::Checkbox::new(on, text)),
        )
    }
}

pub fn text_field(ui: &mut egui::Ui, field: egui::TextEdit<'_>) -> egui::Response {
    with_widgets(
        ui,
        |w| {
            w.inactive.bg_stroke = Stroke::new(1.0, EDGE);
            w.hovered.bg_stroke = Stroke::new(1.0, INK_MUTED);
        },
        |ui| ui.add(field.margin(Margin::symmetric(8, 6))),
    )
}

/// The buttons that follow in `ui` have no fill until the pointer is on them.
pub fn quiet_buttons(ui: &mut egui::Ui) {
    ui.visuals_mut().widgets.inactive.weak_bg_fill = Color32::TRANSPARENT;
}

fn with_widgets<R>(
    ui: &mut egui::Ui,
    change: impl FnOnce(&mut egui::style::Widgets),
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let style = ui.style().clone();
    change(&mut ui.visuals_mut().widgets);
    let result = add(ui);
    ui.set_style(style);
    result
}

/// Shows the hand over everything that can only be clicked. Charts, text and the window behind a
/// popup can be dragged too and keep their own cursor.
fn show_hand_on_clickable(ctx: &egui::Context) {
    let clickable = ctx.viewport(|v| {
        v.interact_widgets.hovered.iter().any(|id| {
            let widget = v.prev_pass.widgets.get(*id);
            widget.is_some_and(|w| w.enabled && w.sense.senses_click() && !w.sense.senses_drag())
        })
    });
    ctx.output_mut(|o| {
        if clickable && o.cursor_icon == egui::CursorIcon::Default {
            o.cursor_icon = egui::CursorIcon::PointingHand;
        }
    });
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
    style.spacing.button_padding = Vec2::new(12.0, 5.0);
    style.spacing.interact_size.y = 28.0;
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
    for (widget, fill, box_fill, ink) in [
        (
            &mut w.inactive,
            CONTROL,
            EDGE,
            Color32::from_rgb(0xD2, 0xDA, 0xE1),
        ),
        (&mut w.hovered, CONTROL_HOVER, EDGE_HOVER, INK_COLOR),
        (&mut w.active, CONTROL_ACTIVE, EDGE_HOVER, INK_COLOR),
        (&mut w.open, CONTROL_HOVER, EDGE_HOVER, INK_COLOR),
    ] {
        // Checkboxes; buttons and lists use the weak fill.
        widget.bg_fill = box_fill;
        widget.weak_bg_fill = fill;
        widget.bg_stroke = Stroke::NONE;
        widget.fg_stroke = Stroke::new(1.0, ink);
        widget.corner_radius = CornerRadius::same(6);
        widget.expansion = 0.0;
    }
    // Also what has the keyboard focus.
    w.active.bg_stroke = Stroke::new(1.0, INK_MUTED);
    w.noninteractive.corner_radius = CornerRadius::same(6);
    ctx.set_style(style);
    ctx.on_end_pass("hand_cursor", std::sync::Arc::new(show_hand_on_clickable));
}
