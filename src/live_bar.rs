//! The bar under the top bar while the coach is in a car: the car and track, the lap the beeps
//! follow, and the ways to pick another one there and then.

use crate::debrief::ibt::format_lap_time;
use crate::debrief::{overlay_lap, watcher::NewDownloads};
use crate::engine::{live_path, read_live, LiveCombo};
use crate::garage61::Garage61Client;
use crate::theme::{self, INK_COLOR, INK_MUTED, SUBTLE_COLOR};
use eframe::egui::{self, RichText};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant, SystemTime};

const READ_EVERY: Duration = Duration::from_secs(1);
/// A Garage 61 download is waited for this long.
const WAIT_FOR_DOWNLOAD: Duration = Duration::from_secs(15 * 60);
/// The coach is back this soon after a pick.
const RESTART: Duration = Duration::from_secs(10);

struct Download {
    combo: (i32, i32),
    files: NewDownloads,
    since: Instant,
}

#[derive(Default)]
pub struct LiveBar {
    cache_dir: Option<PathBuf>,
    token: String,
    sample_hz: f64,
    live: Option<LiveCombo>,
    read_at: Option<Instant>,
    /// Until the coach rewrites `live.json`, it still names the lap from before a pick.
    picked_at: Option<SystemTime>,
    restarting: bool,
    picked: Option<String>,
    page: Option<Receiver<Result<String, String>>>,
    download: Option<Download>,
    error: Option<String>,
    changed: bool,
}

impl LiveBar {
    pub fn set_settings(&mut self, cache_dir: PathBuf, token: &str, sample_hz: f64) {
        self.sample_hz = sample_hz;
        self.cache_dir = Some(cache_dir);
        self.token = token.trim().to_string();
        self.read_at = None;
    }

    /// The car and track the coach is in.
    pub fn live(&self) -> Option<&LiveCombo> {
        self.live.as_ref()
    }

    /// The coach must restart to use the lap picked here.
    pub fn take_changed(&mut self) -> bool {
        std::mem::take(&mut self.changed)
    }

    /// Runs every frame, minimized too: a Garage 61 download can land at any time.
    pub fn poll(&mut self, ctx: &egui::Context, coach_running: bool) {
        if !coach_running {
            let since_pick = self.picked_at.and_then(|t| t.elapsed().ok());
            if since_pick.is_some_and(|t| t < RESTART) {
                ctx.request_repaint_after(READ_EVERY);
                return;
            }
            self.live = None;
            self.download = None;
            self.page = None;
            return;
        }
        let Some(dir) = self.cache_dir.clone() else {
            return;
        };
        if self.read_at.is_none_or(|t| t.elapsed() >= READ_EVERY) {
            self.read_at = Some(Instant::now());
            self.read(&dir);
        }
        ctx.request_repaint_after(READ_EVERY);
        if let Some(rx) = &self.page {
            match rx.try_recv() {
                Ok(Ok(url)) => {
                    self.page = None;
                    if let Err(e) = webbrowser::open(&url) {
                        self.error = Some(format!("Could not open the browser: {e}"));
                        self.download = None;
                    }
                }
                Ok(Err(e)) => {
                    self.page = None;
                    self.download = None;
                    self.error = Some(e);
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.page = None;
                    self.download = None;
                }
            }
        }
        if let Some(d) = &mut self.download {
            ctx.request_repaint_after(Duration::from_millis(500));
            if let Some(csv) = d.files.take() {
                let combo = d.combo;
                self.download = None;
                self.pick(&dir, combo, &csv);
            } else if d.since.elapsed() > WAIT_FOR_DOWNLOAD {
                self.download = None;
            }
        }
    }

    fn read(&mut self, dir: &Path) {
        let written = std::fs::metadata(live_path(dir)).and_then(|m| m.modified());
        if let (Some(picked), Ok(written)) = (self.picked_at, &written) {
            if *written < picked {
                return;
            }
        }
        self.picked_at = None;
        self.restarting = false;
        let live = written.ok().and_then(|_| read_live(dir));
        if live.as_ref().map(combo) != self.live.as_ref().map(combo) {
            self.download = None;
            self.page = None;
            self.error = None;
        }
        self.picked = live
            .as_ref()
            .and_then(|l| overlay_lap::chosen_label(dir, combo(l)));
        self.live = live;
    }

    fn pick(&mut self, dir: &Path, combo: (i32, i32), csv: &Path) {
        let label = csv.file_stem().map_or_else(
            || "the lap you picked".into(),
            |n| n.to_string_lossy().into_owned(),
        );
        let track_length_m = self.live.as_ref().and_then(|l| l.track_length_m);
        match overlay_lap::choose_csv(dir, combo, track_length_m, self.sample_hz, csv, &label) {
            Ok(()) => self.picked_now(Some(label)),
            Err(e) => self.error = Some(format!("{e:#}")),
        }
    }

    fn picked_now(&mut self, label: Option<String>) {
        self.changed = true;
        self.error = None;
        self.picked_at = Some(SystemTime::now());
        self.restarting = true;
        self.picked = label;
    }

    fn open_garage61(&mut self, combo: (i32, i32)) {
        let Some(dir) = self.cache_dir.clone() else {
            return;
        };
        // Files already there are not the lap about to be downloaded.
        self.download = Some(Download {
            combo,
            files: NewDownloads::start("csv"),
            since: Instant::now(),
        });
        self.error = None;
        let client = Garage61Client::new(&self.token, dir);
        let (tx, rx) = mpsc::channel();
        self.page = Some(rx);
        let _ = std::thread::Builder::new()
            .name("g61-page".into())
            .spawn(move || {
                let page = client
                    .laps_page(combo.0, combo.1)
                    .map_err(|e| format!("Could not find this car and track on Garage 61: {e:#}"));
                let _ = tx.send(page);
            });
    }

    pub fn show(&mut self, ctx: &egui::Context) {
        let Some(live) = self.live.clone() else {
            return;
        };
        let combo = combo(&live);
        egui::TopBottomPanel::top("live_bar")
            .frame(
                egui::Frame::new()
                    .fill(SUBTLE_COLOR)
                    .inner_margin(egui::Margin::symmetric(14, 8)),
            )
            .show(ctx, |ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.set_height(28.0);
                    self.actions(ui, combo);
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        let place = format!("{}, {}", live.track, live.car);
                        // What the beeps follow matters more than the full names.
                        let names_width = (ui.available_width() * 0.45).max(160.0);
                        ui.scope(|ui| {
                            ui.set_max_width(names_width);
                            ui.add(
                                egui::Label::new(RichText::new(place).color(INK_COLOR).strong())
                                    .truncate(),
                            );
                        });
                        ui.add_space(12.0);
                        let text = if let Some(e) = &self.error {
                            RichText::new(e).color(theme::BRAKE_RED)
                        } else if self.restarting {
                            RichText::new("Restarting the coach with the new lap").color(INK_MUTED)
                        } else if self.download.is_some() {
                            RichText::new(
                                "Download a lap's CSV on Garage 61 and the beeps follow it",
                            )
                            .color(INK_MUTED)
                        } else {
                            let from = match (&live.beeps_from, live.lap_s) {
                                (Some(from), Some(s)) => {
                                    format!("Beeps follow: {}, {from}", format_lap_time(Some(s)))
                                }
                                (Some(from), None) => format!("Beeps follow: {from}"),
                                (None, _) => "No lap for the beeps yet".to_string(),
                            };
                            RichText::new(from).color(INK_MUTED)
                        };
                        ui.add(egui::Label::new(text).truncate());
                    });
                });
            });
    }

    fn actions(&mut self, ui: &mut egui::Ui, combo: (i32, i32)) {
        if self.download.is_some() {
            if ui.button("Cancel").clicked() {
                self.download = None;
                self.page = None;
            }
            ui.spinner();
            return;
        }
        if !self.token.is_empty()
            && ui
                .add(theme::primary_button(
                    "Pick a Garage 61 lap",
                    egui::Vec2::ZERO,
                ))
                .clicked()
        {
            self.open_garage61(combo);
        }
        if ui.button("Lap file…").clicked() {
            let file = rfd::FileDialog::new()
                .add_filter("Lap CSV", &["csv"])
                .pick_file();
            if let (Some(csv), Some(dir)) = (file, self.cache_dir.clone()) {
                self.pick(&dir, combo, &csv);
            }
        }
        if self.picked.is_some() {
            let back = ui.button("Back to automatic").on_hover_text(
                "The beeps follow your best lap, or the Garage 61 lap the coach finds",
            );
            if back.clicked() {
                if let Some(dir) = self.cache_dir.clone() {
                    match overlay_lap::clear(&dir, combo) {
                        Ok(()) => self.picked_now(None),
                        Err(e) => self.error = Some(format!("{e:#}")),
                    }
                }
            }
        }
    }
}

fn combo(live: &LiveCombo) -> (i32, i32) {
    (live.car_id, live.track_id)
}
