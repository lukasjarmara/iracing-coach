//! The main window: the debrief, plus the live coach's status and in-app updates in its
//! top bar. Minimized, it draws nothing; only the coach process does any work.

use crate::config::Config;
use crate::debrief::ui::StintDebriefApp;
use crate::supervisor::{CoachState, Supervisor};
use crate::theme::{self, BRAKE_RED, GAIN_GREEN, INK_MUTED, REF_BLUE};
use crate::update::{self, Release};
use eframe::egui::{self, RichText};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const TITLE: &str = "iRacing Coach";
const UPDATE_EVERY: Duration = Duration::from_secs(6 * 60 * 60);

#[derive(Clone)]
enum UpdateState {
    Idle,
    Available(Release),
    Installing(String),
    Installed(PathBuf),
    Failed(String),
}

pub fn run(initial_file: Option<PathBuf>) -> anyhow::Result<()> {
    let exe = std::env::current_exe()?;
    let config = exe.with_file_name("config.json");
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1360.0, 860.0])
            .with_min_inner_size([920.0, 620.0])
            .with_title(TITLE),
        ..Default::default()
    };
    eframe::run_native(
        TITLE,
        options,
        Box::new(move |cc| Ok(Box::new(MainApp::new(cc, initial_file, exe, config)))),
    )
    .map_err(|e| anyhow::anyhow!("could not open the main window: {e}"))
}

struct MainApp {
    debrief: StintDebriefApp,
    shell: Shell,
}

/// Coach supervisor and updater: everything in the top bar that is not the debrief.
struct Shell {
    coach: Supervisor,
    update: Arc<Mutex<UpdateState>>,
    title_has_update: bool,
}

impl MainApp {
    fn new(
        cc: &eframe::CreationContext<'_>,
        initial_file: Option<PathBuf>,
        exe: PathBuf,
        config: PathBuf,
    ) -> Self {
        let mut debrief = StintDebriefApp::new(cc, initial_file);
        apply_settings(&mut debrief, &config);
        let ctx = cc.egui_ctx.clone();
        let coach = Supervisor::start(exe, config, move || ctx.request_repaint());

        let update = Arc::new(Mutex::new(UpdateState::Idle));
        let (state, ctx) = (update.clone(), cc.egui_ctx.clone());
        let _ = std::thread::Builder::new()
            .name("update-check".into())
            .spawn(move || loop {
                // Failed checks stay quiet: the next one runs on schedule.
                if let Ok(Some(release)) = update::check() {
                    let mut s = state.lock().unwrap_or_else(|p| p.into_inner());
                    if matches!(*s, UpdateState::Idle | UpdateState::Available(_)) {
                        *s = UpdateState::Available(release);
                        ctx.request_repaint();
                    }
                }
                std::thread::sleep(UPDATE_EVERY);
            });

        Self {
            debrief,
            shell: Shell {
                coach,
                update,
                title_has_update: false,
            },
        }
    }
}

/// Hands the debrief what it shares with the coach.
fn apply_settings(debrief: &mut StintDebriefApp, config: &Path) {
    let cfg = Config::load_file(config).ok().flatten().unwrap_or_default();
    debrief.set_settings_token(&cfg.garage61_token);
    // The coach runs from the exe's folder, so its relative cache dir starts there.
    let base = config.parent().unwrap_or(Path::new("."));
    debrief.set_overlay_cache(base.join(cfg.cache_dir));
    debrief.set_overlay_csv(cfg.reference_csv.as_deref());
}

fn save_token(config: &Path, token: &str) -> anyhow::Result<()> {
    Config::edit_file(config, true, |fields| {
        fields.insert("garage61_token".into(), token.into());
        Ok(())
    })
}

impl Shell {
    fn update_state(&self) -> UpdateState {
        self.update
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn set_update_state(&self, s: UpdateState) {
        *self.update.lock().unwrap_or_else(|p| p.into_inner()) = s;
    }

    fn start_install(&self, release: Release, ctx: &egui::Context) {
        self.set_update_state(UpdateState::Installing(release.tag.clone()));
        let (state, ctx) = (self.update.clone(), ctx.clone());
        let _ = std::thread::Builder::new()
            .name("update-install".into())
            .spawn(move || {
                let next = match update::install(&release) {
                    Ok(exe) => UpdateState::Installed(exe),
                    Err(e) => UpdateState::Failed(format!("{e:#}")),
                };
                *state.lock().unwrap_or_else(|p| p.into_inner()) = next;
                ctx.request_repaint();
            });
    }

    fn app_bar(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        // Right-to-left: Settings sits at the far right.
        if ui.button("Settings").clicked() {
            let ctx = ctx.clone();
            self.coach.open_setup(move || ctx.request_repaint());
        }
        match self.update_state() {
            UpdateState::Available(release) => {
                if ui
                    .button(RichText::new(format!("Update to {}", release.tag)).color(REF_BLUE))
                    .on_hover_text("Downloads the new version and restarts the app and the coach")
                    .clicked()
                {
                    self.start_install(release, &ctx);
                }
            }
            UpdateState::Installing(tag) => {
                ui.label(RichText::new(format!("Updating to {tag}")).color(INK_MUTED));
                ui.spinner();
            }
            UpdateState::Failed(msg) => {
                if ui
                    .add(egui::Button::new(
                        RichText::new("Update failed").color(BRAKE_RED),
                    ))
                    .on_hover_text(format!("{msg}\nClick to check again"))
                    .clicked()
                {
                    self.set_update_state(UpdateState::Idle);
                    let (state, ctx) = (self.update.clone(), ctx.clone());
                    std::thread::spawn(move || {
                        let next = match update::check() {
                            Ok(Some(r)) => UpdateState::Available(r),
                            Ok(None) => UpdateState::Idle,
                            Err(e) => UpdateState::Failed(format!("{e:#}")),
                        };
                        *state.lock().unwrap_or_else(|p| p.into_inner()) = next;
                        ctx.request_repaint();
                    });
                }
            }
            UpdateState::Idle | UpdateState::Installed(_) => {}
        }

        let state = self.coach.state();
        let dot = match state {
            CoachState::Running => GAIN_GREEN,
            CoachState::Exited(_) | CoachState::NeedsSetup => BRAKE_RED,
            CoachState::WaitingForSim | CoachState::Elsewhere | CoachState::Off => INK_MUTED,
        };
        ui.menu_button(format!("{} ⏷", state.label()), |ui| {
            if let CoachState::Exited(why) = &state {
                ui.label(RichText::new(why).color(INK_MUTED));
                ui.separator();
            }
            let mut on = self.coach.enabled();
            if ui
                .add(theme::checkbox(&mut on, "Run with iRacing"))
                .changed()
            {
                self.coach.set_enabled(on);
            }
            if matches!(state, CoachState::Running | CoachState::Exited(_))
                && ui.button("Restart coach").clicked()
            {
                self.coach.restart();
                ui.close_menu();
            }
            if self.coach.log_path().exists() && ui.button("Open log").clicked() {
                let _ = webbrowser::open(&self.coach.log_path().to_string_lossy());
                ui.close_menu();
            }
        });
        // Right-to-left layout: the dot lands left of the status, close to it.
        ui.add_space(4.0 - ui.spacing().item_spacing.x);
        let (dot_rect, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
        ui.painter().circle_filled(dot_rect.center(), 4.0, dot);
        ui.add_space(8.0);
    }
}

impl eframe::App for MainApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let shell = &mut self.shell;
        if let UpdateState::Installed(exe) = shell.update_state() {
            shell.coach.shutdown();
            match update::restart(&exe) {
                Ok(()) => {
                    // One more update runs before the window closes; it must not start the app again.
                    shell.set_update_state(UpdateState::Idle);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                Err(e) => shell.set_update_state(UpdateState::Failed(format!(
                    "Updated, but restarting failed ({e:#}). Start the app again."
                ))),
            }
        }

        let has_update = matches!(shell.update_state(), UpdateState::Available(_));
        if has_update != shell.title_has_update {
            shell.title_has_update = has_update;
            let title = if has_update {
                format!("{TITLE} · update available")
            } else {
                TITLE.to_string()
            };
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));
        }

        if shell.coach.take_settings_changed() {
            apply_settings(&mut self.debrief, shell.coach.config_path());
        }

        // Minimized: keep the window idle (playback would repaint every frame).
        if ctx.input(|i| i.viewport().minimized) == Some(true) {
            self.debrief.pause_playback();
            return;
        }
        self.debrief
            .render_ui_with(ctx, &mut |ui: &mut egui::Ui| shell.app_bar(ui));
        if let Some(token) = self.debrief.take_g61_token_to_save() {
            match save_token(shell.coach.config_path(), &token) {
                Ok(()) => shell.coach.use_new_settings(),
                Err(e) => self
                    .debrief
                    .show_error(format!("Could not save the Garage 61 token: {e:#}")),
            }
        }
        if self.debrief.take_overlay_changed() && shell.coach.state() == CoachState::Running {
            shell.coach.restart();
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.shell.coach.shutdown();
    }
}
