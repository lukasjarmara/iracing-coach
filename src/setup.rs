use anyhow::{Context, Result};
use eframe::egui;
use iracing_coach::config::Config;
use iracing_coach::engine::Reference;
use serde_json::json;
use std::path::{Path, PathBuf};

pub fn run(config_path: PathBuf) -> Result<()> {
    let app = Setup::open(config_path)?;
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([520.0, 600.0])
            .with_min_inner_size([380.0, 300.0]),
        centered: true,
        ..Default::default()
    };
    eframe::run_native(
        "iRacing Coach Settings",
        options,
        Box::new(|creation| {
            let mut style = (*creation.egui_ctx.style()).clone();
            style
                .text_styles
                .insert(egui::TextStyle::Heading, egui::FontId::proportional(24.0));
            for text_style in [egui::TextStyle::Body, egui::TextStyle::Button] {
                style
                    .text_styles
                    .insert(text_style, egui::FontId::proportional(14.0));
            }
            style.spacing.interact_size.y = 25.0;
            creation.egui_ctx.set_style(style);
            Ok(Box::new(app))
        }),
    )
    .map_err(|error| anyhow::anyhow!("could not open setup: {error}"))
}

struct Setup {
    /// The settings as this window found them.
    opened: Config,
    config_path: PathBuf,
    editing_existing: bool,
    garage61_token: String,
    reference_csv: String,
    nvidia_key: String,
    show_reference: bool,
    enable_beeps: bool,
    smooth: bool,
    error: Option<String>,
}

impl Setup {
    fn open(config_path: PathBuf) -> Result<Self> {
        let config = Config::load_file(&config_path)?;
        let editing_existing = config.is_some();
        let config = config.unwrap_or_default();
        Ok(Setup {
            config_path,
            editing_existing,
            garage61_token: config.garage61_token.clone(),
            reference_csv: config.reference_csv.clone().unwrap_or_default(),
            nvidia_key: config.nvidia_nim_api_key.clone(),
            show_reference: config.overlay.show_reference,
            enable_beeps: config.enable_beeps,
            smooth: config.overlay.fps >= 60,
            opened: config,
            error: None,
        })
    }

    fn save_settings(&self) -> Result<()> {
        // Take over only what was changed here: another window may have saved the rest since.
        let mut config = Config::load_file(&self.config_path)?.unwrap_or_default();
        let opened = &self.opened;
        let csv = self.reference_csv.trim();
        // Explorer's Copy as path command may include quotation marks.
        let csv = csv
            .strip_prefix('"')
            .and_then(|path| path.strip_suffix('"'))
            .unwrap_or(csv);
        let reference_csv = (!csv.is_empty()).then(|| csv.to_owned());
        if reference_csv != opened.reference_csv {
            if let Some(path) = &reference_csv {
                Reference::load(Path::new(path), None, &config, None)
                    .context("Could not use that reference CSV")?;
            }
            config.reference_csv = reference_csv;
        }
        if self.garage61_token != opened.garage61_token {
            config.garage61_token = self.garage61_token.trim().to_owned();
        }
        if self.nvidia_key != opened.nvidia_nim_api_key {
            config.nvidia_nim_api_key = self.nvidia_key.trim().to_owned();
        }
        if self.show_reference != opened.overlay.show_reference {
            config.overlay.show_reference = self.show_reference;
        }
        if self.enable_beeps != opened.enable_beeps {
            config.enable_beeps = self.enable_beeps;
        }
        if self.smooth != (opened.overlay.fps >= 60) {
            config.overlay.fps = if self.smooth { 60 } else { 30 };
        }
        if self.editing_existing {
            Config::edit_file(&self.config_path, false, |fields| {
                fields.insert("enable_beeps".into(), json!(config.enable_beeps));
                fields
                    .entry("overlay")
                    .or_insert_with(|| json!({}))
                    .as_object_mut()
                    .context("overlay config must be a JSON object")?
                    .extend([
                        (
                            "show_reference".into(),
                            json!(config.overlay.show_reference),
                        ),
                        ("fps".into(), json!(config.overlay.fps)),
                    ]);
                fields.insert("reference_csv".into(), json!(config.reference_csv));
                fields.insert("garage61_token".into(), json!(config.garage61_token));
                fields.insert(
                    "nvidia_nim_api_key".into(),
                    json!(config.nvidia_nim_api_key),
                );
                Ok(())
            })
        } else {
            config.save_new(&self.config_path)
        }
    }
}

impl eframe::App for Setup {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default()
            .frame(egui::Frame::central_panel(&ctx.style()).inner_margin(22.0))
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.heading("Settings");
                    ui.add_space(12.0);

                    ui.label(egui::RichText::new("Overlay").size(17.0).strong());
                    ui.checkbox(
                        &mut self.show_reference,
                        "Show the reference lap and beep marks",
                    );
                    ui.label(
                        "Ticks mark where the reference hears each beep, dots where you heard it.",
                    );
                    ui.checkbox(&mut self.enable_beeps, "Countdown beeps");
                    ui.checkbox(&mut self.smooth, "Redraw at 60 fps")
                        .on_hover_text("Matches iRacing's 60 Hz telemetry. Off redraws at 30 fps.");
                    ui.add_space(16.0);
                    ui.label(egui::RichText::new("Coach").size(17.0).strong());
                    ui.add_space(4.0);

                    let label = ui.horizontal(|ui| {
                        let label = ui.strong("Garage 61 token");
                        ui.hyperlink_to(
                            "Get a token",
                            "https://garage61.net/developer/getting-started",
                        );
                        label.id
                    });
                    ui.add(
                        egui::TextEdit::singleline(&mut self.garage61_token)
                            .password(true)
                            .desired_width(f32::INFINITY),
                    )
                    .labelled_by(label.inner);
                    ui.label("Downloads reference laps for your car and track.");
                    ui.add_space(10.0);

                    let label = ui.strong("Local reference CSV");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.reference_csv)
                            .hint_text("Paste the path to your reference lap")
                            .desired_width(f32::INFINITY),
                    )
                    .labelled_by(label.id);
                    ui.label("Uses this lap in place of automatic downloads.");
                    ui.add_space(10.0);

                    let label = ui.horizontal(|ui| {
                        let label = ui.strong("NVIDIA API key");
                        ui.hyperlink_to("Get an API key", "https://build.nvidia.com/settings/keys");
                        label.id
                    });
                    ui.add(
                        egui::TextEdit::singleline(&mut self.nvidia_key)
                            .password(true)
                            .desired_width(f32::INFINITY),
                    )
                    .labelled_by(label.inner);
                    ui.label("Leave blank to use the built-in radio coach.");
                    ui.add_space(12.0);
                    ui.separator();
                    ui.add_space(6.0);
                    ui.label("Keys you enter are saved in your local config file.");
                    ui.horizontal(|ui| {
                        let save = egui::Button::new(
                            egui::RichText::new("Save").color(egui::Color32::WHITE),
                        )
                        .fill(egui::Color32::from_rgb(28, 79, 131));
                        if ui.add_sized([98.0, 28.0], save).clicked() {
                            match self.save_settings() {
                                Ok(()) => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                                Err(error) => self.error = Some(format!("{error:#}")),
                            }
                        }
                        if ui
                            .add_sized([70.0, 28.0], egui::Button::new("Cancel"))
                            .clicked()
                        {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                    });
                    if let Some(error) = &self.error {
                        let error_color = if ui.visuals().dark_mode {
                            egui::Color32::from_rgb(255, 155, 146)
                        } else {
                            egui::Color32::from_rgb(151, 32, 27)
                        };
                        ui.colored_label(error_color, error);
                    }
                });
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saving_keeps_what_another_window_changed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        Config::default().save_new(&path).unwrap();
        let mut older = Setup::open(path.clone()).unwrap();
        let mut newer = Setup::open(path.clone()).unwrap();
        newer.garage61_token = "new".into();
        newer.save_settings().unwrap();
        older.enable_beeps = false;
        older.save_settings().unwrap();
        let saved = Config::load_file(&path).unwrap().unwrap();
        assert_eq!(saved.garage61_token, "new");
        assert!(!saved.enable_beeps);
    }
}
