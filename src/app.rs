//! The main window: the debrief, plus the live coach's status and in-app updates in its
//! top bar. Minimized, it draws nothing; only the coach process does any work.

use crate::config::Config;
use crate::debrief::ui::StintDebriefApp;
use crate::live_bar::LiveBar;
use crate::setups::SetupBar;
use crate::storage;
use crate::supervisor::{CoachState, Supervisor};
use crate::theme::{self, BRAKE_RED, GAIN_GREEN, INK_MUTED};
use crate::update::{self, Release};
use eframe::egui::{self, RichText};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const TITLE: &str = "iRacing Coach";
const CHECK_EVERY: Duration = Duration::from_secs(30 * 60);
/// Waits after the first, second, ... failed check in a row; then `CHECK_EVERY`.
const RETRY_AFTER: [Duration; 3] = [
    Duration::from_secs(30),
    Duration::from_secs(2 * 60),
    Duration::from_secs(10 * 60),
];
const UP_TO_DATE_SHOWN: Duration = Duration::from_secs(4);

#[derive(Debug, Clone, PartialEq)]
enum UpdateState {
    Idle,
    /// The user asked for a check. Scheduled checks run without showing it.
    Checking,
    /// Answer to the user's check, shown for `UP_TO_DATE_SHOWN`.
    UpToDate(Instant),
    Available(Release),
    Downloading(String),
    /// The coach is paused and the exe is being replaced.
    Applying(String),
    Installed(PathBuf),
    /// The new exe is in place but did not start.
    RestartFailed {
        exe: PathBuf,
        message: String,
    },
    /// `release` is set when installing it failed, `None` when the check failed.
    Failed {
        message: String,
        release: Option<Release>,
    },
}

struct UpdateStatus {
    state: UpdateState,
    /// Why the latest check failed, if it did.
    check_error: Option<String>,
    failures: usize,
}

impl UpdateStatus {
    /// Asks for a check now; false while a check or an install is under way.
    fn request_check(&mut self) -> bool {
        if matches!(
            self.state,
            UpdateState::Checking
                | UpdateState::Downloading(_)
                | UpdateState::Applying(_)
                | UpdateState::Installed(_)
                | UpdateState::RestartFailed { .. }
        ) {
            return false;
        }
        self.state = UpdateState::Checking;
        self.failures = 0;
        true
    }

    /// Takes the result of a check and returns how long to wait for the next one.
    fn finish_check(&mut self, result: Result<Option<Release>, String>, now: Instant) -> Duration {
        let wait = match &result {
            Ok(_) => {
                self.failures = 0;
                CHECK_EVERY
            }
            Err(_) => {
                self.failures += 1;
                RETRY_AFTER
                    .get(self.failures - 1)
                    .copied()
                    .unwrap_or(CHECK_EVERY)
            }
        };
        self.check_error = result.as_ref().err().cloned();
        let asked = self.state == UpdateState::Checking;
        let next = match (&self.state, result) {
            (
                UpdateState::Downloading(_)
                | UpdateState::Applying(_)
                | UpdateState::Installed(_)
                | UpdateState::RestartFailed { .. },
                _,
            ) => None,
            // Why the install failed stays readable until there is something newer to install.
            (
                UpdateState::Failed {
                    release: Some(failed),
                    ..
                },
                found,
            ) => match found {
                Ok(Some(r)) if r.version > failed.version => Some(UpdateState::Available(r)),
                _ => None,
            },
            (_, Ok(Some(release))) => Some(UpdateState::Available(release)),
            (_, Ok(None)) if asked => Some(UpdateState::UpToDate(now)),
            (UpdateState::UpToDate(_), Ok(None)) => None,
            (_, Ok(None)) => Some(UpdateState::Idle),
            (_, Err(message)) if asked => Some(UpdateState::Failed {
                message,
                release: None,
            }),
            (_, Err(_)) => None,
        };
        if let Some(next) = next {
            self.state = next;
        }
        wait
    }

    /// False if an install is already under way.
    fn begin_install(&mut self, release: &Release) -> bool {
        let ready = matches!(
            self.state,
            UpdateState::Available(_)
                | UpdateState::Failed {
                    release: Some(_),
                    ..
                }
        );
        if ready {
            self.state = UpdateState::Downloading(release.tag.clone());
        }
        ready
    }
}

/// One thread does every check, so a scheduled one and the user's cannot race.
struct Updater {
    status: Mutex<UpdateStatus>,
    check_requested: Condvar,
}

impl Updater {
    fn new(state: UpdateState) -> Arc<Self> {
        Arc::new(Self {
            status: Mutex::new(UpdateStatus {
                state,
                check_error: None,
                failures: 0,
            }),
            check_requested: Condvar::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, UpdateStatus> {
        self.status.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn state(&self) -> UpdateState {
        self.lock().state.clone()
    }

    fn set_state(&self, state: UpdateState) {
        self.lock().state = state;
    }

    /// Checks now and then on schedule, or as soon as the user asks.
    fn start_checks(self: &Arc<Self>, ctx: egui::Context) {
        let updater = self.clone();
        let _ = std::thread::Builder::new()
            .name("update-check".into())
            .spawn(move || loop {
                let result = update::check().map_err(|e| {
                    eprintln!("[update] {e:#}");
                    format!("{e:#}")
                });
                let wait = updater.lock().finish_check(result, Instant::now());
                ctx.request_repaint();
                // A check asked for while one was running has been answered by it.
                let _ = updater
                    .check_requested
                    .wait_timeout_while(updater.lock(), wait, |s| s.state != UpdateState::Checking);
            });
    }

    fn check_now(&self) {
        if self.lock().request_check() {
            self.check_requested.notify_one();
        }
    }

    /// Downloads while the coach keeps running, and pauses it only to replace the exe.
    fn install(self: &Arc<Self>, release: Release, coach: Supervisor, ctx: egui::Context) {
        if !self.lock().begin_install(&release) {
            return;
        }
        let updater = self.clone();
        let wanted = release.clone();
        let spawned = std::thread::Builder::new()
            .name("update-install".into())
            .spawn(move || {
                let result = update::download(&release).and_then(|staged| {
                    updater.set_state(UpdateState::Applying(release.tag.clone()));
                    ctx.request_repaint();
                    coach.pause();
                    update::apply(&staged).inspect_err(|_| coach.resume())
                });
                updater.set_state(match result {
                    Ok(exe) => UpdateState::Installed(exe),
                    Err(e) => {
                        eprintln!("[update] {e:#}");
                        UpdateState::Failed {
                            message: format!("{e:#}"),
                            release: Some(release),
                        }
                    }
                });
                ctx.request_repaint();
            });
        if let Err(e) = spawned {
            self.set_state(UpdateState::Failed {
                message: format!("starting the update: {e}"),
                release: Some(wanted),
            });
        }
    }
}

pub fn run(initial_file: Option<PathBuf>) -> anyhow::Result<()> {
    let exe = std::env::current_exe()?;
    update::clean_up_after_updates(exe.clone());
    let config = storage::config_path(&exe);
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
    live: LiveBar,
    setups: SetupBar,
    shell: Shell,
}

/// Coach supervisor and updater: everything in the top bar that is not the debrief.
struct Shell {
    coach: Supervisor,
    updater: Arc<Updater>,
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
        let mut live = LiveBar::default();
        apply_settings(&mut debrief, &mut live, &config);
        let ctx = cc.egui_ctx.clone();
        let coach = Supervisor::start(exe, config, move || ctx.request_repaint());

        let updater = Updater::new(UpdateState::Idle);
        updater.start_checks(cc.egui_ctx.clone());

        Self {
            debrief,
            live,
            setups: SetupBar::start(cc.egui_ctx.clone()),
            shell: Shell {
                coach,
                updater,
                title_has_update: false,
            },
        }
    }
}

/// Hands the debrief what it shares with the coach.
fn apply_settings(debrief: &mut StintDebriefApp, live: &mut LiveBar, config: &Path) {
    let cfg = Config::load_file(config).ok().flatten().unwrap_or_default();
    live.set_settings(
        cfg.cache_dir_from(config),
        &cfg.garage61_token,
        cfg.sample_hz,
    );
    debrief.set_settings_token(&cfg.garage61_token);
    debrief.set_open_from_g61(cfg.open_from_garage61);
    debrief.set_overlay_cache(cfg.cache_dir_from(config));
    debrief.set_overlay_csv(cfg.reference_csv.as_deref());
}

fn save_token(config: &Path, token: &str) -> anyhow::Result<()> {
    Config::edit_file(config, true, |fields| {
        fields.insert("garage61_token".into(), token.into());
        Ok(())
    })
}

/// Without a settings file this is only kept until the app closes: creating one would skip setup.
fn save_open_from_g61(config: &Path, from_g61: bool) -> anyhow::Result<()> {
    if !config.exists() {
        return Ok(());
    }
    Config::edit_file(config, false, |fields| {
        fields.insert("open_from_garage61".into(), from_g61.into());
        Ok(())
    })
}

impl Shell {
    /// The version, which checks for updates when clicked, or what the updater is doing.
    fn update_slot(&self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let busy = |ui: &mut egui::Ui, text: String| {
            ui.label(RichText::new(text).color(INK_MUTED));
            ui.spinner();
        };
        let mut state = self.updater.state();
        if let UpdateState::UpToDate(since) = state {
            match UP_TO_DATE_SHOWN.checked_sub(since.elapsed()) {
                Some(left) if !left.is_zero() => ctx.request_repaint_after(left),
                _ => state = UpdateState::Idle,
            }
        }
        match state {
            UpdateState::Idle => {
                let mut hint = "Check for updates".to_string();
                if let Some(e) = &self.updater.lock().check_error {
                    hint += &format!("\nLast check failed: {e}");
                }
                let version = RichText::new(update::current_version_tag()).color(INK_MUTED);
                if ui.button(version).on_hover_text(hint).clicked() {
                    self.updater.check_now();
                }
            }
            UpdateState::Checking => busy(ui, "Checking for updates".into()),
            UpdateState::UpToDate(_) => {
                ui.label(RichText::new("Up to date").color(GAIN_GREEN));
            }
            UpdateState::Available(release) => {
                let text = format!("Update to {}", release.tag);
                if ui
                    .add(theme::primary_button(&text, egui::Vec2::ZERO))
                    .on_hover_text("Downloads the new version and restarts the app and the coach")
                    .clicked()
                {
                    self.updater.install(release, self.coach.clone(), ctx);
                }
            }
            UpdateState::Downloading(tag) => busy(ui, format!("Downloading {tag}")),
            UpdateState::Applying(tag) => busy(ui, format!("Installing {tag}")),
            UpdateState::Installed(_) => {}
            UpdateState::RestartFailed { exe, message } => {
                if ui
                    .button(RichText::new("Restart to finish update").color(BRAKE_RED))
                    .on_hover_text(message)
                    .clicked()
                {
                    self.updater.set_state(UpdateState::Installed(exe));
                    ctx.request_repaint();
                }
            }
            UpdateState::Failed {
                message,
                release: None,
            } => {
                if ui
                    .button(RichText::new("Update check failed").color(BRAKE_RED))
                    .on_hover_text(format!("{message}\nClick to check again"))
                    .clicked()
                {
                    self.updater.check_now();
                }
            }
            UpdateState::Failed {
                message,
                release: Some(release),
            } => {
                let label = RichText::new("Update failed ⏷").color(BRAKE_RED);
                let menu = ui.menu_button(label, |ui| {
                    ui.set_max_width(320.0);
                    // Menus justify, which would stretch wrapped text.
                    ui.vertical(|ui| {
                        ui.add(egui::Label::new(RichText::new(&message).color(INK_MUTED)).wrap());
                    });
                    ui.separator();
                    if ui.button("Try again").clicked() {
                        self.updater
                            .install(release.clone(), self.coach.clone(), ctx);
                        ui.close_menu();
                    }
                    if ui.button("Open release page").clicked() {
                        let _ = webbrowser::open(&update::release_page_url(&release.tag));
                        ui.close_menu();
                    }
                });
                // Open, the menu shows it.
                if menu.inner.is_none() {
                    menu.response.on_hover_text(message);
                }
            }
        }
    }

    fn app_bar(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        // Right-to-left: Settings sits at the far right.
        if ui.button("Settings").clicked() {
            let ctx = ctx.clone();
            self.coach.open_setup(move || ctx.request_repaint());
        }
        self.update_slot(ui);

        let state = self.coach.state();
        let dot = match state {
            CoachState::Running => GAIN_GREEN,
            CoachState::Exited(_) | CoachState::NeedsSetup => BRAKE_RED,
            CoachState::WaitingForSim
            | CoachState::Elsewhere
            | CoachState::Paused
            | CoachState::Off => INK_MUTED,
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
        if let UpdateState::Installed(exe) = shell.updater.state() {
            shell.coach.hand_over();
            match update::restart(&exe) {
                Ok(()) => {
                    // One more update runs before the window closes; it must not start the app again.
                    shell.updater.set_state(UpdateState::Idle);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                Err(e) => {
                    eprintln!("[update] {e:#}");
                    shell.coach.resume();
                    shell.updater.set_state(UpdateState::RestartFailed {
                        exe,
                        message: format!("{e:#}"),
                    });
                }
            }
        }

        let has_update = matches!(shell.updater.state(), UpdateState::Available(_));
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
            apply_settings(&mut self.debrief, &mut self.live, shell.coach.config_path());
        }

        self.live
            .poll(ctx, shell.coach.state() == CoachState::Running);
        if self.live.take_changed() {
            shell.coach.restart();
            // The Laps panel shows the lap picked for this car and track too.
            apply_settings(&mut self.debrief, &mut self.live, shell.coach.config_path());
        }
        self.setups.poll(ctx, self.live.live());

        // Minimized: keep the window idle (playback would repaint every frame).
        if ctx.input(|i| i.viewport().minimized) == Some(true) {
            self.debrief.pause_playback();
            self.debrief.poll_download(ctx);
            return;
        }
        let (live, setups) = (&mut self.live, &mut self.setups);
        self.debrief.render_ui_with(
            ctx,
            &mut |ui: &mut egui::Ui| shell.app_bar(ui),
            &mut |ctx: &egui::Context| {
                live.show(ctx);
                setups.show(ctx);
            },
        );
        if let Some(token) = self.debrief.take_g61_token_to_save() {
            match save_token(shell.coach.config_path(), &token) {
                Ok(()) => shell.coach.use_new_settings(),
                Err(e) => self
                    .debrief
                    .show_error(format!("Could not save the Garage 61 token: {e:#}")),
            }
        }
        if let Some(from_g61) = self.debrief.take_open_from_g61_to_save() {
            if let Err(e) = save_open_from_g61(shell.coach.config_path(), from_g61) {
                eprintln!("[config] {e:#}");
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

#[cfg(test)]
mod tests {
    use super::*;

    fn release(patch: u64) -> Release {
        Release {
            tag: format!("v9.0.{patch}"),
            version: (9, 0, patch),
            url: String::new(),
            size: 1,
            sha256: String::new(),
        }
    }

    #[test]
    fn the_last_way_to_open_a_lap_is_kept_without_skipping_setup() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.json");
        save_open_from_g61(&config, true).unwrap();
        assert!(!config.exists());

        std::fs::write(&config, r#"{"garage61_token":"t"}"#).unwrap();
        save_open_from_g61(&config, true).unwrap();
        let saved = Config::load_file(&config).unwrap().unwrap();
        assert!(saved.open_from_garage61);
        assert_eq!(saved.garage61_token, "t");
    }

    fn status(state: UpdateState) -> UpdateStatus {
        UpdateStatus {
            state,
            check_error: None,
            failures: 0,
        }
    }

    fn install_failed(patch: u64) -> UpdateState {
        UpdateState::Failed {
            message: "locked".into(),
            release: Some(release(patch)),
        }
    }

    #[test]
    fn failed_checks_back_off_until_one_succeeds() {
        let now = Instant::now();
        let mut s = status(UpdateState::Idle);
        let fail = |s: &mut UpdateStatus| s.finish_check(Err("403".into()), now).as_secs();
        assert_eq!(
            [(); 5].map(|_| fail(&mut s)),
            [30, 120, 600, 1800, 1800],
            "seconds between failed checks"
        );
        // Scheduled failures stay out of the bar, but the reason is kept.
        assert_eq!(s.state, UpdateState::Idle);
        assert_eq!(s.check_error.as_deref(), Some("403"));

        assert_eq!(s.finish_check(Ok(None), now), CHECK_EVERY);
        assert_eq!(s.check_error, None);
        assert_eq!(fail(&mut s), 30);

        // Asking for a check starts the retries over.
        fail(&mut s);
        assert!(s.request_check());
        assert_eq!(fail(&mut s), 30);
    }

    #[test]
    fn a_check_the_user_asked_for_always_gets_an_answer() {
        let now = Instant::now();
        for (result, want) in [
            (Ok(None), UpdateState::UpToDate(now)),
            (Ok(Some(release(1))), UpdateState::Available(release(1))),
            (
                Err("offline".to_string()),
                UpdateState::Failed {
                    message: "offline".into(),
                    release: None,
                },
            ),
        ] {
            let mut s = status(UpdateState::Idle);
            assert!(s.request_check());
            assert!(!s.request_check(), "second click while checking");
            s.finish_check(result, now);
            assert_eq!(s.state, want);
            assert!(s.request_check(), "can check again after an answer");
        }
    }

    #[test]
    fn scheduled_checks_show_only_updates() {
        let now = Instant::now();
        let mut s = status(UpdateState::Idle);
        s.finish_check(Ok(None), now);
        assert_eq!(s.state, UpdateState::Idle);
        s.finish_check(Ok(Some(release(1))), now);
        s.finish_check(Err("offline".into()), now);
        assert_eq!(s.state, UpdateState::Available(release(1)));
        s.finish_check(Ok(Some(release(2))), now);
        assert_eq!(s.state, UpdateState::Available(release(2)));
    }

    #[test]
    fn checks_never_touch_an_install() {
        let now = Instant::now();
        for state in [
            UpdateState::Downloading("v9.0.1".into()),
            UpdateState::Applying("v9.0.1".into()),
            UpdateState::Installed("new.exe".into()),
            UpdateState::RestartFailed {
                exe: "new.exe".into(),
                message: "denied".into(),
            },
        ] {
            let mut s = status(state.clone());
            assert!(!s.request_check());
            assert!(!s.begin_install(&release(2)));
            for result in [Ok(None), Ok(Some(release(2))), Err("offline".into())] {
                s.finish_check(result, now);
                assert_eq!(s.state, state);
            }
        }
    }

    #[test]
    fn a_failed_install_can_be_retried_and_gives_way_to_a_newer_release() {
        let now = Instant::now();
        let mut s = status(install_failed(1));
        for result in [Ok(None), Ok(Some(release(1))), Err("offline".into())] {
            s.finish_check(result, now);
            assert_eq!(s.state, install_failed(1));
        }
        assert!(s.begin_install(&release(1)));
        assert_eq!(s.state, UpdateState::Downloading("v9.0.1".into()));

        let mut s = status(install_failed(1));
        s.finish_check(Ok(Some(release(2))), now);
        assert_eq!(s.state, UpdateState::Available(release(2)));
    }
}
