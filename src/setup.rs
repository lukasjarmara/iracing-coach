use anyhow::{Context, Result};
use eframe::egui;
use iracing_coach::config::Config;
use iracing_coach::engine::Reference;
use iracing_coach::theme;
use serde_json::json;
use std::path::{Path, PathBuf};

pub fn run(config_path: PathBuf) -> Result<()> {
    let app = Setup::open(config_path)?;
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([520.0, 640.0])
            .with_min_inner_size([380.0, 300.0]),
        centered: true,
        ..Default::default()
    };
    eframe::run_native(
        "iRacing Coach Settings",
        options,
        Box::new(|creation| {
            theme::apply(&creation.egui_ctx);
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
        let current = Config::load_file(&self.config_path)?;
        let exists = self.editing_existing || current.is_some();
        let mut config = current.unwrap_or_default();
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
        if exists {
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
        let frame = egui::Frame::new()
            .fill(theme::SURFACE_COLOR)
            .inner_margin(egui::Margin::symmetric(22, 14));
        // Always in view, however small the window.
        egui::TopBottomPanel::bottom("save")
            .frame(frame)
            .show(ctx, |ui| {
                if let Some(error) = &self.error {
                    ui.colored_label(theme::BRAKE_RED, error);
                    ui.add_space(6.0);
                }
                ui.horizontal(|ui| {
                    let size = egui::vec2(90.0, 30.0);
                    if ui.add(theme::primary_button("Save", size)).clicked() {
                        match self.save_settings() {
                            Ok(()) => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                            Err(error) => self.error = Some(format!("{error:#}")),
                        }
                    }
                    if ui.add(egui::Button::new("Cancel").min_size(size)).clicked() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                });
            });

        egui::CentralPanel::default()
            .frame(frame.fill(theme::BG_COLOR))
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink(false)
                    .show(ui, |ui| self.fields(ui));
            });
    }
}

impl Setup {
    fn fields(&mut self, ui: &mut egui::Ui) {
        let title = |ui: &mut egui::Ui, text: &str| {
            ui.label(egui::RichText::new(text).size(17.0).strong());
            ui.add_space(4.0);
        };
        let hint = |ui: &mut egui::Ui, text: &str| {
            ui.label(egui::RichText::new(text).color(theme::INK_MUTED));
        };

        title(ui, "Beeps and overlay");
        ui.add(theme::checkbox(&mut self.enable_beeps, "Countdown beeps"));
        ui.add(theme::checkbox(
            &mut self.show_reference,
            "Show the reference lap",
        ));
        ui.indent("reference", |ui| {
            hint(
                ui,
                "Dashed lines are the reference, with its speed in white. Solid lines are you, \
                 amber while ABS works. Ticks show where the beeps belong, dots where you \
                 heard them.",
            );
        });
        ui.add(theme::checkbox(&mut self.smooth, "Redraw at 60 fps"))
            .on_hover_text("Matches iRacing's 60 Hz telemetry. Off redraws at 30 fps.");
        ui.add_space(18.0);

        title(ui, "Reference lap");
        secret_field(
            ui,
            "Garage 61 token",
            (
                "Get a token",
                iracing_coach::debrief::garage61::G61_TOKEN_PAGE,
            ),
            &mut self.garage61_token,
        );
        hint(ui, "Downloads reference laps for your car and track.");
        ui.add_space(10.0);
        let label = ui.label("Your own CSV");
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Browse…").clicked() {
                    let csv = rfd::FileDialog::new().add_filter("Garage 61 CSV", &["csv"]);
                    if let Some(path) = csv.pick_file() {
                        self.reference_csv = path.display().to_string();
                    }
                }
                theme::text_field(
                    ui,
                    egui::TextEdit::singleline(&mut self.reference_csv)
                        .hint_text("Path to a lap exported from Garage 61")
                        .desired_width(f32::INFINITY),
                )
                .labelled_by(label.id);
            });
        });
        hint(ui, "Used instead of the downloaded laps.");
        ui.add_space(18.0);

        title(ui, "Radio coach");
        secret_field(
            ui,
            "NVIDIA API key",
            ("Get an API key", "https://build.nvidia.com/settings/keys"),
            &mut self.nvidia_key,
        );
        hint(ui, "Leave blank to use the built-in radio coach.");
        ui.add_space(18.0);
        hint(ui, "The token and key are saved only on this PC.");
    }
}

fn secret_field(ui: &mut egui::Ui, name: &str, (link, url): (&str, &str), value: &mut String) {
    let label = ui.horizontal(|ui| {
        let label = ui.label(name);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.hyperlink_to(link, url);
        });
        label.id
    });
    theme::text_field(
        ui,
        egui::TextEdit::singleline(value)
            .password(true)
            .desired_width(f32::INFINITY),
    )
    .labelled_by(label.inner);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saving_keeps_what_another_window_changed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        // Opened before the first settings were saved.
        let mut first = Setup::open(path.clone()).unwrap();
        first.smooth = !first.smooth;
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
        first.save_settings().unwrap();
        let saved = Config::load_file(&path).unwrap().unwrap();
        assert_eq!(saved.garage61_token, "new");
        assert_eq!(saved.overlay.fps >= 60, first.smooth);
    }
}
