use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::SystemTime;

use eframe::egui::{self, Color32, CornerRadius, FontId, RichText, Stroke, Vec2};

use crate::debrief::charts::{self, plot_turn_labels, Charts, DRAG_ZOOM_REQ, Y};
use crate::debrief::garage61::{
    analyze_g61_csv_laps, analyze_g61_stint, check_g61_token, fetch_g61_lap_csv, lap_is_from_car,
    list_g61_fast_laps, list_g61_laps, overlay_g61_reference_lap, parse_g61_csv_files,
    G61LapSummary, G61_TOKEN_PAGE, TOKEN_REJECTED,
};
use crate::debrief::ibt::analyzer::{
    analyze_ibt, analyze_sessions, comparable_laps, compare_corner, compute_segments_and_envelope,
    is_complete, line_offset, sector_times_4, CornerCompare,
};
use crate::debrief::ibt::lockups::Lockup;
use crate::debrief::ibt::parser::{parse_ibt_bytes, parse_ibt_file};
use crate::debrief::ibt::sample::generate_sample_ibt_bytes;
use crate::debrief::ibt::types::{
    CornerSegment, DebriefAnalysis, LapExcludeReason, LapSummary, ResampledLap, StintEnvelope,
    TrackPoint2D, DIALS, G61_LAP,
};
use crate::debrief::ibt::{format_bytes, format_delta, format_lap_time};
use crate::debrief::overlay_lap;
use crate::debrief::watcher::{recent_recordings, IbtFolderWatcher, NewDownloads, Recording};
use crate::engine::{load_turns, save_turns};
use crate::theme::{self, *};

struct LoadedSession {
    analysis: DebriefAnalysis,
    file_name: String,
    byte_len: u64,
    /// Every session in the recording (practice / qualify / race); `analysis` is a working copy
    /// of `sessions[session_idx]`. Empty for single-session sources such as Garage 61 CSVs.
    sessions: Vec<DebriefAnalysis>,
    session_idx: usize,
    /// The imported Garage 61 lap is not known to be from this car.
    g61_other_car: bool,
    /// iRacing's ID of the track, when the laps came from the Garage 61 list.
    g61_track: Option<i32>,
}

impl LoadedSession {
    /// Whether a listed lap can be lap A here: not when it is known to be from another track.
    fn fits(&self, lap: &G61LapSummary) -> bool {
        let here = self.analysis.meta.combo.map(|c| c.1).or(self.g61_track);
        here.is_none() || lap.iracing_track.is_none() || here == lap.iracing_track
    }
}

/// Another driver's lap to compare yours with.
enum Rival {
    Listed(G61LapSummary),
    Csv(PathBuf),
}

/// Another driver's lap from a file that you compared yours with before.
struct KeptLap {
    path: PathBuf,
    lap: G61LapSummary,
}

/// What a click in a Garage 61 list asks for.
enum G61Click {
    Open(String),
    UseAsA(String),
    Compare(Rival),
    UseFileAsA(PathBuf),
    /// Forget a file that an earlier comparison kept.
    Remove(PathBuf),
    /// Other drivers' laps with the car and track of this lap of yours.
    Others(G61LapSummary),
}

enum LoadResult {
    Ok(LoadedSession),
    OverlayG61Csv {
        label: String,
        csv: String,
        conditions: Conditions,
        other_car: bool,
    },
    G61Connected(String),
    G61LapList(Vec<G61LapSummary>),
    G61Rivals(Result<Vec<G61LapSummary>, String>, Vec<KeptLap>),
    /// A comparison, and what went wrong with keeping its file.
    Compared(LoadedSession, Option<String>),
    Err(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SortMode {
    TrackOrder,
    Median,
    LapB,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TrackTraceMode {
    Pedals,
    Balance,
    Rpm,
    YawRate,
}

#[derive(Clone)]
struct ChartSelection {
    speed: bool,
    pedals: bool,
    pedals_combined: bool,
    steering: bool,
    steer_force: bool,
    gear: bool,
    balance: bool,
    yaw_rate: bool,
    lat_g: bool,
    rotation: bool,
    line: bool,
    gap: bool,
}

impl ChartSelection {
    /// The charts that are on and have something to show for these laps.
    fn available(&self, a: &ResampledLap, b: Option<&ResampledLap>) -> Self {
        Self {
            gap: self.gap && b.is_some(),
            balance: self.balance && (has_balance(Some(a)) || has_balance(b)),
            line: self.line && b.is_some_and(|b| line_offset(a, b).is_some()),
            ..self.clone()
        }
    }

    /// How many charts are on and how high their plots are together, at scale 1.
    fn heights(&self) -> (f32, f32) {
        let pedals = if self.pedals_combined {
            [112.0, 0.0]
        } else {
            [72.0, 72.0]
        };
        [
            (self.gap, 86.0),
            (self.speed, 112.0),
            (self.pedals, pedals[0]),
            (self.pedals && pedals[1] > 0.0, pedals[1]),
            (self.steering, 104.0),
            (self.steer_force, 104.0),
            (self.gear, 78.0),
            (self.balance, 90.0),
            (self.yaw_rate, 86.0),
            (self.lat_g, 86.0),
            (self.rotation, 86.0),
            (self.line, 86.0),
        ]
        .into_iter()
        .filter(|(on, _)| *on)
        .fold((0.0, 0.0), |(n, sum), (_, h)| (n + 1.0, sum + h))
    }
}

impl Default for ChartSelection {
    fn default() -> Self {
        Self {
            speed: true,
            pedals: true,
            pedals_combined: false,
            steering: true,
            steer_force: false,
            gear: false,
            balance: false,
            yaw_rate: false,
            lat_g: false,
            rotation: false,
            line: false,
            gap: true,
        }
    }
}

pub struct StintDebriefApp {
    session: Option<LoadedSession>,
    loading: bool,
    error: Option<String>,
    pending_rx: Option<Receiver<LoadResult>>,
    watcher: Option<IbtFolderWatcher>,
    /// The latest recordings, the newest first.
    recent: Arc<Mutex<Vec<Recording>>>,

    ref_lap: Option<i32>,  // Lap A
    comp_lap: Option<i32>, // Lap B
    cached_segments: Vec<CornerSegment>,
    cached_envelope: Option<StintEnvelope>,
    cached_theo_best: Option<f64>,

    active_segment_id: Option<String>,
    pending_x_bounds: Option<[f64; 2]>,
    /// The stretch of track (m) the charts show.
    zoomed: [f64; 2],
    /// Earlier zoom levels with the corner open then, for the mouse's back button. The first
    /// is the full lap and stays.
    zoom_history: Vec<([f64; 2], Option<String>)>,
    /// When the wheel last zoomed (s): one turn of it is one zoom level, not one per frame.
    wheel_zoomed_at: f64,
    sort_mode: SortMode,
    track_trace: TrackTraceMode,
    charts: ChartSelection,

    cursor_meters: Option<f64>,
    playing: bool,
    playback_speed: f32,
    race_minutes: u32,

    g61_open: bool,
    g61_token: String,
    /// The token last taken from the settings file.
    settings_token: String,
    /// Asks for another token although there is one.
    g61_new_token: bool,
    /// What is typed in the popup's token field.
    g61_token_input: String,
    /// A token entered here, for the app to save to the settings.
    g61_token_to_save: Option<String>,
    g61_laps: Vec<G61LapSummary>,
    /// Track and car whose laps are unfolded in the list of recent laps.
    g61_unfolded: Option<(i64, i64)>,
    /// Your lap to compare with another driver's, while the popup lists those.
    g61_mine: Option<G61LapSummary>,
    /// Picks up the lap you download from the website meanwhile.
    g61_downloads: Option<NewDownloads>,
    g61_rivals: Vec<G61LapSummary>,
    g61_kept: Vec<KeptLap>,
    /// The last lap was opened from Garage 61, so the next one is too.
    open_from_g61: bool,
    /// The way picked for the lap that is loading; it counts once the lap opens.
    opening_from_g61: Option<bool>,
    open_from_g61_to_save: Option<bool>,

    /// Where the coach looks for a lap picked for the overlay (unset: no overlay section).
    overlay_cache: Option<PathBuf>,
    /// Label of the lap picked for this session's car and track.
    overlay_choice: Option<String>,
    /// Name shown for the CSV from the settings, which comes before the Garage 61 laps.
    overlay_csv: Option<String>,
    overlay_error: Option<String>,
    overlay_changed: bool,
}

/// What the overlay section of the Laps panel asked for.
enum OverlayAction {
    Use(i32),
    Clear,
}

impl StintDebriefApp {
    pub fn new(cc: &eframe::CreationContext<'_>, initial_file: Option<PathBuf>) -> Self {
        let mut app = Self::new_headless(&cc.egui_ctx);
        if let Some(path) = initial_file {
            app.spawn_load_file(path, cc.egui_ctx.clone());
        }
        app
    }

    pub fn new_headless(ctx: &egui::Context) -> Self {
        theme::apply(ctx);

        let watcher = IbtFolderWatcher::default_iracing_telemetry_dir()
            .and_then(|dir| IbtFolderWatcher::start(dir, ctx.clone()).ok());

        let mut app = Self {
            session: None,
            loading: false,
            error: None,
            pending_rx: None,
            watcher,
            recent: Arc::default(),
            ref_lap: None,
            comp_lap: None,
            cached_segments: Vec::new(),
            cached_envelope: None,
            cached_theo_best: None,
            active_segment_id: None,
            pending_x_bounds: None,
            zoomed: [0.0, f64::MAX],
            zoom_history: Vec::new(),
            wheel_zoomed_at: f64::NEG_INFINITY,
            sort_mode: SortMode::Median,
            track_trace: TrackTraceMode::Pedals,
            charts: ChartSelection::default(),
            cursor_meters: None,
            playing: false,
            playback_speed: 1.0,
            race_minutes: 45,
            g61_open: false,
            g61_token: std::env::var("GARAGE61_TOKEN").unwrap_or_default(),
            settings_token: String::new(),
            g61_new_token: false,
            g61_token_input: String::new(),
            g61_token_to_save: None,
            g61_laps: Vec::new(),
            g61_unfolded: None,
            g61_mine: None,
            g61_downloads: None,
            g61_rivals: Vec::new(),
            g61_kept: Vec::new(),
            open_from_g61: false,
            opening_from_g61: None,
            open_from_g61_to_save: None,
            overlay_cache: None,
            overlay_choice: None,
            overlay_csv: None,
            overlay_error: None,
            overlay_changed: false,
        };
        app.refresh_recent(ctx);
        app
    }

    #[cfg(test)]
    pub fn load_sample_sync(&mut self) {
        let bytes = generate_sample_ibt_bytes(30);
        let byte_len = bytes.len() as u64;
        let parsed = parse_ibt_bytes(&bytes).expect("sample .ibt parses");
        let analysis = analyze_ibt(&parsed);
        self.apply_loaded(LoadedSession {
            analysis,
            file_name: "spa_gt3_practice_sample.ibt".to_string(),
            byte_len,
            sessions: Vec::new(),
            session_idx: 0,
            g61_other_car: false,
            g61_track: None,
        });
    }

    #[cfg(test)]
    pub fn load_csv_files_sync(&mut self, paths: &[&std::path::Path], name: &str) {
        let (analysis, byte_len) = parse_g61_csv_files(paths).expect("G61 CSVs parse");
        self.apply_loaded(LoadedSession {
            analysis,
            file_name: name.to_string(),
            byte_len,
            sessions: Vec::new(),
            session_idx: 0,
            g61_other_car: false,
            g61_track: None,
        });
    }

    fn draw_charts(
        &self,
        ui: &mut egui::Ui,
        c: &mut Charts,
        gap_from: Option<(f64, String)>,
        analysis: &DebriefAnalysis,
    ) {
        let show = &self.charts;
        if show.gap {
            if let Some(b) = c.b {
                let mut gap: Vec<f32> = std::iter::zip(&b.elapsed_time, &c.a.elapsed_time)
                    .map(|(b, a)| b - a)
                    .collect();
                let mut title = ("Gap (s)".to_string(), "above 0: B is behind");
                // With a corner open the gap starts from zero there.
                if let Some((pct, turn)) = gap_from.filter(|_| !gap.is_empty()) {
                    let zero = gap[(pct * (gap.len() - 1) as f64).round() as usize];
                    gap.iter_mut().for_each(|g| *g -= zero);
                    title = (format!("Gap from {turn} (s)"), "above 0: B is slower");
                }
                c.difference(ui, "p_gap", (&title.0, title.1), 3, "s", 0.1, &gap);
            }
        }
        if show.speed {
            c.speed(ui, self.cached_envelope.as_ref(), compared_laps(analysis));
        }
        if show.pedals {
            if show.pedals_combined {
                c.pedals(ui, "Throttle / brake (%)", true, true);
            } else {
                c.pedals(ui, "Throttle (%)", true, false);
                c.pedals(ui, "Brake (%)", false, true);
            }
        }
        if show.steering {
            let y = Y::AroundZero(45.0);
            c.channel(
                ui,
                "p_steer",
                ("Steering (°)", ""),
                104.0,
                0,
                y,
                None,
                |l| &l.steering_deg,
            );
        }
        if show.steer_force {
            let max = f64::from(analysis.meta.max_ffb_nm);
            let (note, limit) = if analysis.meta.steer_force_estimated {
                ("estimated".to_string(), None)
            } else {
                (format!("dashed: max force {max:.0}"), Some(max))
            };
            let title = ("Steering force (N·m)", note.as_str());
            let y = Y::AroundZero(10.0);
            c.channel(ui, "p_force", title, 104.0, 1, y, limit, |l| {
                &l.steer_force_nm
            });
        }
        if show.gear {
            c.gear(ui);
        }
        if show.balance && (has_balance(Some(c.a)) || has_balance(c.b)) {
            let title = ("Balance (°)", "+ oversteer, − understeer");
            let y = Y::AroundZero(15.0);
            c.channel(ui, "p_balance", title, 90.0, 0, y, None, |l| {
                l.balance_deg.as_deref().unwrap_or(&[])
            });
        }
        if show.yaw_rate {
            let y = Y::AroundZero(20.0);
            c.channel(
                ui,
                "p_yaw",
                ("Yaw rate (°/s)", ""),
                86.0,
                0,
                y,
                None,
                |l| &l.yaw_rate_deg_s,
            );
        }
        if show.lat_g {
            let y = Y::AroundZero(1.0);
            c.channel(ui, "p_latg", ("Lateral g", ""), 86.0, 2, y, None, |l| {
                &l.lat_g
            });
        }
        if show.rotation {
            let y = Y::AroundZero(45.0);
            c.channel(
                ui,
                "p_rotation",
                ("Rotation (°/s²)", ""),
                86.0,
                0,
                y,
                None,
                |l| &l.rotation_deg_s2,
            );
        }
        if show.line {
            if let Some(off) = c.b.and_then(|b| line_offset(c.a, b)) {
                let off: Vec<f32> = off.iter().map(|m| *m as f32).collect();
                let title = ("Line (m)", "above 0: B is left of A");
                c.difference(ui, "p_line", title, 1, "m", 1.0, &off);
            }
        }
    }

    /// Lists the recordings of the folder again.
    fn refresh_recent(&mut self, ctx: &egui::Context) {
        let dir = match &self.watcher {
            Some(w) => Some(w.watch_dir.clone()),
            None => IbtFolderWatcher::default_iracing_telemetry_dir(),
        };
        // A list of its own: an earlier, slower search must not overwrite this one.
        self.recent = Arc::new(Mutex::new(self.recent()));
        let (recent, ctx) = (self.recent.clone(), ctx.clone());
        thread::spawn(move || {
            let found = dir.map_or_else(Vec::new, |d| recent_recordings(&d, RECENT_RECORDINGS));
            *recent.lock().unwrap_or_else(|e| e.into_inner()) = found;
            ctx.request_repaint();
        });
    }

    fn recent(&self) -> Vec<Recording> {
        self.recent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn open_recording(&mut self, path: PathBuf, ctx: &egui::Context) {
        self.opening_from_g61 = Some(false);
        self.spawn_load_file(path, ctx.clone());
    }

    fn spawn_load_file(&mut self, path: PathBuf, ctx: egui::Context) {
        self.loading = true;
        self.error = None;
        let (tx, rx) = mpsc::channel();
        self.pending_rx = Some(rx);
        let cache_dir = self.overlay_cache.clone();

        thread::spawn(move || {
            let file_name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("recording.ibt")
                .to_string();
            let is_csv = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("csv"))
                .unwrap_or(false);
            let res = if is_csv {
                match parse_g61_csv_files(&[path.as_path()]) {
                    Ok((analysis, byte_len)) => LoadResult::Ok(LoadedSession {
                        analysis,
                        file_name,
                        byte_len,
                        sessions: Vec::new(),
                        session_idx: 0,
                        g61_other_car: false,
                        g61_track: None,
                    }),
                    Err(msg) => LoadResult::Err(format!("{file_name}: {msg}")),
                }
            } else {
                match parse_ibt_file(&path) {
                    Ok((parsed, byte_len)) => {
                        let mut sessions = analyze_sessions(&parsed);
                        if let Some(dir) = cache_dir {
                            overlay_lap::compare_with_picked(&dir, &path, &mut sessions);
                        }
                        // Open the latest session that has clean laps (usually the race).
                        let session_idx = sessions
                            .iter()
                            .rposition(|a| a.clean_lap_count > 0)
                            .unwrap_or(sessions.len() - 1);
                        LoadResult::Ok(LoadedSession {
                            analysis: sessions[session_idx].clone(),
                            file_name,
                            byte_len,
                            sessions,
                            session_idx,
                            g61_other_car: false,
                            g61_track: None,
                        })
                    }
                    Err(msg) => LoadResult::Err(format!("{file_name}: {msg}")),
                }
            };
            let _ = tx.send(res);
            ctx.request_repaint();
        });
    }

    fn spawn_load_g61_csv_files(&mut self, paths: Vec<PathBuf>, overlay: bool, ctx: egui::Context) {
        if paths.is_empty() {
            return;
        }
        self.loading = true;
        self.error = None;
        let (tx, rx) = mpsc::channel();
        self.pending_rx = Some(rx);

        thread::spawn(move || {
            let res = if overlay {
                let path = &paths[0];
                let label = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("g61.csv")
                    .to_string();
                match std::fs::read_to_string(path) {
                    Ok(csv) => LoadResult::OverlayG61Csv {
                        label,
                        csv,
                        conditions: (None, None),
                        other_car: false,
                    },
                    Err(e) => LoadResult::Err(format!("Failed reading {}: {}", path.display(), e)),
                }
            } else {
                let refs: Vec<&std::path::Path> = paths.iter().map(|p| p.as_path()).collect();
                let file_name = if paths.len() == 1 {
                    paths[0]
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("garage61.csv")
                        .to_string()
                } else {
                    format!("{} Garage 61 CSVs", paths.len())
                };
                match parse_g61_csv_files(&refs) {
                    Ok((analysis, byte_len)) => LoadResult::Ok(LoadedSession {
                        analysis,
                        file_name,
                        byte_len,
                        sessions: Vec::new(),
                        session_idx: 0,
                        g61_other_car: false,
                        g61_track: None,
                    }),
                    Err(msg) => LoadResult::Err(msg),
                }
            };
            let _ = tx.send(res);
            ctx.request_repaint();
        });
    }

    fn spawn_fetch_g61_api(&mut self, lap_id: String, overlay: bool, ctx: egui::Context) {
        let token = self.g61_token.clone();
        // The CSV itself has neither.
        let listed = self
            .g61_laps
            .iter()
            .chain(&self.g61_rivals)
            .find(|l| l.id == lap_id)
            .cloned();
        let conditions = listed.as_ref().map_or((None, None), listed_conditions);
        let g61_car = listed.as_ref().map(|l| l.car_id).filter(|id| *id > 0);
        let combo = self.session.as_ref().and_then(|s| s.analysis.meta.combo);
        self.loading = true;
        self.error = None;
        let (tx, rx) = mpsc::channel();
        self.pending_rx = Some(rx);

        thread::spawn(move || {
            let res = match fetch_g61_lap_csv(&lap_id, &token) {
                Ok((lap_id, csv)) => {
                    if overlay {
                        let other_car = combo.is_some_and(|(car, _)| {
                            lap_is_from_car(&lap_id, g61_car, car, &token) != Ok(true)
                        });
                        LoadResult::OverlayG61Csv {
                            label: format!("G61 {}", lap_id),
                            csv,
                            conditions,
                            other_car,
                        }
                    } else {
                        g61_session(&lap_id, csv, listed.as_ref())
                            .map_or_else(LoadResult::Err, LoadResult::Ok)
                    }
                }
                Err(msg) => LoadResult::Err(msg),
            };
            let _ = tx.send(res);
            ctx.request_repaint();
        });
    }

    fn spawn_g61_connect(&mut self, ctx: egui::Context) {
        let token = self.g61_token_input.trim().to_string();
        self.loading = true;
        self.error = None;
        let (tx, rx) = mpsc::channel();
        self.pending_rx = Some(rx);

        thread::spawn(move || {
            let res = match check_g61_token(&token) {
                Ok(()) => LoadResult::G61Connected(token),
                Err(msg) => LoadResult::Err(msg),
            };
            let _ = tx.send(res);
            ctx.request_repaint();
        });
    }

    fn spawn_list_g61_laps(&mut self, ctx: egui::Context) {
        let token = self.g61_token.clone();
        // If this fails, the old lists may be another account's.
        self.g61_laps.clear();
        self.g61_mine = None;
        self.loading = true;
        self.error = None;
        let (tx, rx) = mpsc::channel();
        self.pending_rx = Some(rx);

        thread::spawn(move || {
            let res = match list_g61_laps(&token) {
                Ok(laps) => LoadResult::G61LapList(laps),
                Err(msg) => LoadResult::Err(msg),
            };
            let _ = tx.send(res);
            ctx.request_repaint();
        });
    }

    /// Lists other drivers' laps with the car and track of `mine`.
    fn spawn_list_g61_rivals(&mut self, mine: G61LapSummary, ctx: egui::Context) {
        let token = self.g61_token.clone();
        let (track_id, car_id) = (mine.track_id, mine.car_id);
        let kept_dir = self.kept_dir(&mine);
        self.g61_mine = Some(mine.clone());
        self.g61_downloads = Some(NewDownloads::start("csv"));
        self.g61_rivals.clear();
        self.g61_kept.clear();
        self.loading = true;
        self.error = None;
        let (tx, rx) = mpsc::channel();
        self.pending_rx = Some(rx);

        thread::spawn(move || {
            let laps = list_g61_fast_laps(&token, track_id, car_id, 50);
            let kept = kept_dir.map_or_else(Vec::new, |dir| kept_laps(&dir, &mine));
            let _ = tx.send(LoadResult::G61Rivals(laps, kept));
            ctx.request_repaint();
        });
    }

    /// Where files compared with laps of this car and track are kept.
    fn kept_dir(&self, mine: &G61LapSummary) -> Option<PathBuf> {
        let combo = format!("car_{}__track_{}", mine.car_id, mine.track_id);
        Some(self.overlay_cache.as_ref()?.join("compared").join(combo))
    }

    /// Opens your lap as B with another driver's as A.
    fn spawn_compare_g61(&mut self, mine: G61LapSummary, rival: Rival, ctx: egui::Context) {
        let token = self.g61_token.clone();
        let kept_dir = self.kept_dir(&mine);
        let others = session_laps(&mine, &self.g61_laps);
        self.opening_from_g61 = Some(true);
        self.loading = true;
        self.error = None;
        let (tx, rx) = mpsc::channel();
        self.pending_rx = Some(rx);

        thread::spawn(move || {
            let compare = || {
                let (csv, conditions) = match &rival {
                    Rival::Listed(l) => (fetch_g61_lap_csv(&l.id, &token)?.1, listed_conditions(l)),
                    Rival::Csv(path) => {
                        let csv = std::fs::read_to_string(path)
                            .map_err(|e| format!("Failed reading {}: {}", path.display(), e))?;
                        (csv, (None, None))
                    }
                };
                let mut laps = vec![(mine.clone(), fetch_g61_lap_csv(&mine.id, &token)?.1)];
                // The comparison works without these.
                let fetch = |l: G61LapSummary| {
                    let (id, csv) = fetch_g61_lap_csv(&l.id, &token).ok()?;
                    g61_session(&id, csv.clone(), None).ok()?;
                    Some((l, csv))
                };
                laps.extend(thread::scope(|s| {
                    let running: Vec<_> =
                        others.into_iter().map(|l| s.spawn(|| fetch(l))).collect();
                    let done = running.into_iter().filter_map(|t| t.join().ok().flatten());
                    done.collect::<Vec<_>>()
                }));
                let loaded = compare_session(&mine, laps, &csv, conditions)?;
                let kept = match (&rival, kept_dir) {
                    (Rival::Csv(path), Some(dir)) => keep_lap(&dir, path, &csv),
                    _ => Ok(()),
                };
                let warning = kept.err().map(|e| {
                    format!("This lap won't stay in Fastest laps, its file could not be saved: {e}")
                });
                Ok(LoadResult::Compared(loaded, warning))
            };
            let _ = tx.send(compare().unwrap_or_else(LoadResult::Err));
            ctx.request_repaint();
        });
    }

    fn spawn_load_sample(&mut self, ctx: egui::Context) {
        self.loading = true;
        self.error = None;
        let (tx, rx) = mpsc::channel();
        self.pending_rx = Some(rx);

        thread::spawn(move || {
            let bytes = generate_sample_ibt_bytes(30);
            let byte_len = bytes.len() as u64;
            let res = match parse_ibt_bytes(&bytes) {
                Ok(parsed) => {
                    let mut analysis = analyze_ibt(&parsed);
                    // Invented laps must not coach the real car on the real track.
                    analysis.meta.combo = None;
                    LoadResult::Ok(LoadedSession {
                        analysis,
                        file_name: "spa_gt3_practice_sample.ibt".to_string(),
                        byte_len,
                        sessions: Vec::new(),
                        session_idx: 0,
                        g61_other_car: false,
                        g61_track: None,
                    })
                }
                Err(msg) => LoadResult::Err(msg),
            };
            let _ = tx.send(res);
            ctx.request_repaint();
        });
    }

    fn apply_loaded(&mut self, loaded: LoadedSession) {
        self.ref_lap = loaded.analysis.default_ref_lap;
        self.comp_lap = loaded.analysis.default_comp_lap;
        self.cached_segments = loaded.analysis.segments.clone();
        self.cached_envelope = loaded.analysis.envelope.clone();
        self.cached_theo_best = loaded.analysis.theoretical_best_sec;
        self.active_segment_id = None;
        self.zoomed = [0.0, loaded.analysis.meta.track_length_meters];
        self.zoom_history = vec![(self.zoomed, None)];
        self.wheel_zoomed_at = f64::NEG_INFINITY;
        self.pending_x_bounds = Some(self.zoomed);
        let track_len = loaded.analysis.meta.track_length_meters;
        self.cursor_meters = self.shown_corner(track_len).map(|s| s.apex_pct * track_len);
        self.playing = false;
        self.session = Some(loaded);
        self.share_turns();
        self.refresh_overlay_choice();
    }

    /// Number the turns like the live coach does for this car and track.
    fn share_turns(&mut self) {
        let combo = self.overlay_combo().map(|(dir, c)| (dir.to_path_buf(), c));
        let (Some((dir, combo)), Some(session)) = (combo, &mut self.session) else {
            return;
        };
        if let Some(turns) = load_turns(&dir, combo) {
            session.analysis.turns = turns;
            if let Some(a) = self.ref_lap {
                self.recompute_for_ref_lap(a);
            }
        } else if session.analysis.clean_lap_count > 0 {
            save_turns(&dir, combo, &session.analysis.turns);
        }
    }

    fn overlay_combo(&self) -> Option<(&std::path::Path, (i32, i32))> {
        self.overlay_combo_of(self.session.as_ref()?)
    }

    fn overlay_combo_of(&self, session: &LoadedSession) -> Option<(&std::path::Path, (i32, i32))> {
        Some((self.overlay_cache.as_deref()?, session.analysis.meta.combo?))
    }

    fn refresh_overlay_choice(&mut self) {
        self.overlay_error = None;
        self.overlay_choice = self
            .overlay_combo()
            .and_then(|(dir, combo)| overlay_lap::chosen_label(dir, combo));
    }

    fn apply_overlay_action(&mut self, action: OverlayAction) {
        let Some((dir, combo)) = self.overlay_combo() else {
            return;
        };
        let result = match action {
            OverlayAction::Use(n) => {
                let analysis = &self.session.as_ref().unwrap().analysis;
                match analysis.resampled_laps.get(&n) {
                    Some(lap) => overlay_lap::choose(dir, combo, lap, &lap_label_text(analysis, n)),
                    None => return,
                }
            }
            OverlayAction::Clear => overlay_lap::clear(dir, combo),
        };
        match result {
            Ok(()) => {
                self.overlay_changed = true;
                self.refresh_overlay_choice();
            }
            Err(e) => self.overlay_error = Some(format!("{e:#}")),
        }
    }

    /// Lets the Laps panel pick the overlay's reference lap, stored in `cache_dir`.
    pub fn set_overlay_cache(&mut self, cache_dir: PathBuf) {
        self.overlay_cache = Some(cache_dir);
        self.refresh_overlay_choice();
    }

    /// The reference CSV from the settings, which the overlay uses unless a lap is picked here.
    pub fn set_overlay_csv(&mut self, path: Option<&str>) {
        self.overlay_csv = path.filter(|p| !p.trim().is_empty()).map(|p| {
            let name = std::path::Path::new(p).file_name();
            // Garage 61 names its exports "Garage 61 - …", so say that this one is a file.
            format!("CSV: {}", name.map_or(p.into(), |n| n.to_string_lossy()))
        });
    }

    /// True once after the overlay's reference lap was picked or cleared.
    pub fn take_overlay_changed(&mut self) -> bool {
        std::mem::take(&mut self.overlay_changed)
    }

    fn switch_session(&mut self, idx: usize) {
        let Some(mut loaded) = self.session.take() else {
            return;
        };
        if idx < loaded.sessions.len() && idx != loaded.session_idx {
            loaded.analysis = loaded.sessions[idx].clone();
            loaded.session_idx = idx;
        }
        self.apply_loaded(loaded);
    }

    fn recompute_for_ref_lap(&mut self, new_ref: i32) {
        self.ref_lap = Some(new_ref);
        let Some(ref session) = self.session else {
            return;
        };
        let fallback = comparable_laps(&session.analysis.laps, &session.analysis.resampled_laps);
        let (segs, env, theo) = compute_segments_and_envelope(
            &session.analysis.resampled_laps,
            new_ref,
            &fallback,
            &session.analysis.turns,
            session.analysis.meta.track_length_meters,
        );
        self.cached_envelope = env;
        self.cached_theo_best = theo;
        self.replace_segments(segs);
    }

    /// Keeps looking for the Garage 61 lap being downloaded while the window is minimized.
    pub fn poll_download(&mut self, ctx: &egui::Context) {
        if self.g61_open && self.g61_mine.is_some() {
            self.poll_background(ctx);
        }
    }

    fn poll_background(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.pending_rx {
            // A damaged file can panic the loader; that must not leave it loading forever.
            let result = match rx.try_recv() {
                Err(mpsc::TryRecvError::Disconnected) => {
                    Some(LoadResult::Err("This file could not be read.".to_string()))
                }
                // A panicked loader can't ask for a repaint itself.
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(std::time::Duration::from_millis(200));
                    None
                }
                Ok(r) => Some(r),
            };
            if let Some(result) = result {
                self.loading = false;
                self.pending_rx = None;
                let opening = self.opening_from_g61.take();
                let result = match result {
                    LoadResult::Compared(loaded, warning) => {
                        self.error = warning;
                        LoadResult::Ok(loaded)
                    }
                    LoadResult::G61Rivals(Err(msg), kept) => {
                        self.g61_kept = kept;
                        LoadResult::Err(msg)
                    }
                    other => other,
                };
                match result {
                    LoadResult::Ok(loaded) => {
                        if let Some(from_g61) = opening {
                            self.opened_from_g61(from_g61);
                        }
                        self.apply_loaded(loaded);
                        self.g61_open = false;
                    }
                    LoadResult::OverlayG61Csv {
                        label,
                        csv,
                        conditions,
                        other_car,
                    } => {
                        if let Some(ref mut session) = self.session {
                            let import = |analysis: &mut DebriefAnalysis| {
                                import_g61_lap(analysis, &csv, conditions)
                            };
                            // Every session gets it, so it stays after switching; or none does.
                            let sessions = session.sessions.iter().map(|s| {
                                let mut s = s.clone();
                                import(&mut s)?;
                                Ok(s)
                            });
                            let sessions = sessions.collect::<Result<Vec<_>, String>>();
                            match sessions.and_then(|s| Ok((import(&mut session.analysis)?, s))) {
                                Ok((ref_num, sessions)) => {
                                    session.sessions = sessions;
                                    session.g61_other_car = other_car;
                                    if self.comp_lap == Some(ref_num) {
                                        self.comp_lap = self
                                            .ref_lap
                                            .filter(|n| *n != ref_num)
                                            .or(session.analysis.default_comp_lap);
                                    }
                                    self.ref_lap = Some(ref_num);
                                    let segments = session.analysis.segments.clone();
                                    self.cached_envelope = session.analysis.envelope.clone();
                                    self.cached_theo_best = session.analysis.theoretical_best_sec;
                                    self.g61_open = false;
                                    self.replace_segments(segments);
                                }
                                Err(msg) => {
                                    self.error = Some(format!("{} overlay failed: {}", label, msg));
                                }
                            }
                        }
                    }
                    LoadResult::G61Connected(token) => {
                        self.g61_token_input.clear();
                        // Settings may have given a newer one meanwhile.
                        if self.g61_token.trim().is_empty() || self.g61_new_token {
                            self.g61_new_token = false;
                            self.g61_token = token.clone();
                            self.settings_token = token.clone();
                            self.g61_token_to_save = Some(token);
                        }
                        self.spawn_list_g61_laps(ctx.clone());
                    }
                    LoadResult::G61LapList(laps) => {
                        self.g61_unfolded = None;
                        self.g61_laps = laps;
                    }
                    LoadResult::G61Rivals(Ok(mut laps), kept) => {
                        // The list has your own lap too.
                        if let Some(mine) = &self.g61_mine {
                            laps.retain(|l| {
                                l.driver_name.is_empty() || l.driver_name != mine.driver_name
                            });
                        }
                        laps.retain(|l| !self.g61_laps.iter().any(|own| own.id == l.id));
                        self.g61_rivals = laps;
                        self.g61_kept = kept;
                    }
                    LoadResult::Compared(..) | LoadResult::G61Rivals(Err(_), _) => unreachable!(),
                    LoadResult::Err(msg) => {
                        self.g61_new_token |= msg == TOKEN_REJECTED;
                        self.error = Some(msg);
                    }
                }
            }
        }

        if !self.loading && self.g61_open {
            if let (Some(mine), Some(downloads)) = (&self.g61_mine, &mut self.g61_downloads) {
                if let Some(path) = downloads.take() {
                    // The browser is in front of the app.
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                    self.spawn_compare_g61(mine.clone(), Rival::Csv(path), ctx.clone());
                } else {
                    ctx.request_repaint_after(std::time::Duration::from_secs(1));
                }
            }
        }

        // A new recording waits until the Garage 61 popup is closed.
        if !self.loading && !self.g61_open {
            if let Some(ref watcher) = self.watcher {
                if let Some(path) = watcher.try_recv_ready() {
                    self.refresh_recent(ctx);
                    self.spawn_load_file(path, ctx.clone());
                }
            }
        }
    }

    fn advance_playback(&mut self, ctx: &egui::Context) {
        if !self.playing {
            return;
        }
        let Some(ref session) = self.session else {
            self.playing = false;
            return;
        };
        let track_len = session.analysis.meta.track_length_meters;
        let dt = ctx.input(|i| i.unstable_dt).clamp(0.001, 0.05) as f64;
        let curr = self.cursor_meters.unwrap_or(0.0);

        // Advance proportionally to real car speed at current distance
        let speed_ms = self
            .ref_lap
            .and_then(|n| session.analysis.resampled_laps.get(&n))
            .map(|r| {
                let bin =
                    ((curr / track_len).clamp(0.0, 1.0) * (r.bins - 1) as f64).round() as usize;
                (r.speed_kph[bin] / 3.6).max(15.0) as f64
            })
            .unwrap_or(50.0);

        let next = (curr + speed_ms * dt * self.playback_speed as f64) % track_len;
        self.cursor_meters = Some(next);
        ctx.request_repaint();
    }
}

impl StintDebriefApp {
    pub fn render_ui(&mut self, ctx: &egui::Context) {
        self.render_ui_with(ctx, &mut |_| {}, &mut |_| {});
    }

    /// A token that was entered here and accepted by Garage 61, once.
    pub fn take_g61_token_to_save(&mut self) -> Option<String> {
        self.g61_token_to_save.take()
    }

    /// Whether the last lap came from Garage 61, once after it changed.
    pub fn take_open_from_g61_to_save(&mut self) -> Option<bool> {
        self.open_from_g61_to_save.take()
    }

    pub fn set_open_from_g61(&mut self, from_g61: bool) {
        self.open_from_g61 = from_g61;
    }

    fn opened_from_g61(&mut self, from_g61: bool) {
        if self.open_from_g61 != from_g61 {
            self.open_from_g61 = from_g61;
            self.open_from_g61_to_save = Some(from_g61);
        }
    }

    /// Opens another lap the way the last one was opened.
    fn choose_lap(&mut self, ctx: &egui::Context) {
        if self.open_from_g61 {
            self.open_g61(ctx);
        } else {
            self.pick_recording(ctx);
        }
    }

    pub fn show_error(&mut self, message: String) {
        self.error = Some(message);
    }

    /// Uses the Garage 61 token from the settings, unless `GARAGE61_TOKEN` gave another one.
    pub fn set_settings_token(&mut self, token: &str) {
        let token = token.trim();
        if self.g61_token.trim().is_empty() || self.g61_token == self.settings_token {
            self.g61_token = token.to_string();
        }
        if token != self.settings_token {
            self.g61_new_token = false;
        }
        self.settings_token = token.to_string();
    }

    /// Stops lap playback (it repaints every frame while running).
    pub fn pause_playback(&mut self) {
        self.playing = false;
    }

    /// Renders the debrief; `app_bar` draws app-level controls at the right end of the top bar.
    /// `app_bar` adds to the right of the top bar; `under_bar` adds panels under it.
    pub fn render_ui_with(
        &mut self,
        ctx: &egui::Context,
        app_bar: &mut dyn FnMut(&mut egui::Ui),
        under_bar: &mut dyn FnMut(&egui::Context),
    ) {
        self.poll_background(ctx);
        self.advance_playback(ctx);

        // Spacebar toggles playback when not typing in an input
        let charts_in_reach = self.session.is_some() && !self.g61_open;
        if charts_in_reach
            && !ctx.wants_keyboard_input()
            && ctx.input(|i| i.key_pressed(egui::Key::Space))
        {
            self.playing = !self.playing;
        }

        if charts_in_reach && ctx.input(|i| i.pointer.button_pressed(egui::PointerButton::Extra1)) {
            self.zoom_back();
            charts::cancel_drag_zoom(ctx);
        }

        // Drag-and-drop .ibt or Garage 61 .csv
        let dropped = ctx.input(|i| i.raw.dropped_files.iter().find_map(|f| f.path.clone()));
        if let Some(path) = dropped.filter(|_| !self.loading) {
            self.spawn_load_file(path, ctx.clone());
        }

        self.top_bar(ctx, app_bar);
        under_bar(ctx);
        if self.g61_open {
            // It shows the errors itself: the bar would be out of reach behind it.
            self.garage61_popup(ctx);
        } else {
            self.error_bar(ctx);
        }

        // Taken out while drawing, so the panels can change the rest of `self`.
        let Some(session) = self.session.take() else {
            self.start_screen(ctx);
            return;
        };
        let mut asked = Asked::default();
        let analysis = &session.analysis;
        if let Some(a) = self.ref_lap.and_then(|n| analysis.resampled_laps.get(&n)) {
            self.sidebar(ctx, &session, a, &mut asked);
            self.workspace(ctx, analysis, a);
        } else {
            self.no_lap_screen(ctx);
        }
        self.session = Some(session);

        if let Some(action) = asked.overlay {
            self.apply_overlay_action(action);
        }
        if let Some(a) = asked.lap_a {
            self.recompute_for_ref_lap(a);
        }
    }

    /// Undoes the last zoom, down to the full lap.
    fn zoom_back(&mut self) {
        let last = match self.zoom_history.len() {
            0 | 1 => self.zoom_history.first().cloned(),
            _ => self.zoom_history.pop(),
        };
        if let Some((range, corner)) = last {
            self.zoomed = range;
            self.pending_x_bounds = Some(range);
            self.active_segment_id = corner;
        }
        self.wheel_zoomed_at = f64::NEG_INFINITY;
    }

    /// Another lap A can split the lap into other corners under the same ids, so the open corner
    /// and the remembered ones are found again by name.
    fn replace_segments(&mut self, segments: Vec<CornerSegment>) {
        let old = std::mem::replace(&mut self.cached_segments, segments);
        let new = &self.cached_segments;
        let remembered = self.zoom_history.iter_mut().map(|(_, corner)| corner);
        for corner in remembered.chain([&mut self.active_segment_id]) {
            *corner = corner.take().and_then(|id| {
                let was = old.iter().find(|s| s.id == id)?;
                Some(new.iter().find(|s| s.label == was.label)?.id.clone())
            });
        }
    }

    fn remember_zoom(&mut self) {
        self.zoom_history
            .push((self.zoomed, self.active_segment_id.clone()));
    }

    /// The full lap is where going back ends, however it was reached.
    fn forget_zooms_at_full_lap(&mut self, range: [f64; 2]) {
        if matches!(self.zoom_history.first(), Some((full, _)) if !differs(*full, range, 0.5)) {
            self.zoom_history.truncate(1);
        }
    }

    fn zoom_to(&mut self, range: [f64; 2]) {
        let [from, to] = self.zoomed;
        if differs(self.zoomed, range, 0.5) {
            self.remember_zoom();
        }
        self.forget_zooms_at_full_lap(range);
        // Zooming in further on an open corner keeps it open.
        let narrower = range[1] - range[0] < (to - from) * 0.999;
        let closer = narrower && range[0] >= from && range[1] <= to;
        if !closer {
            self.active_segment_id = None;
        }
        self.zoomed = range;
        self.pending_x_bounds = Some(range);
        self.wheel_zoomed_at = f64::NEG_INFINITY;
    }

    fn pick_recording(&mut self, ctx: &egui::Context) {
        if let Some(path) = rfd::FileDialog::new()
            .add_filter("Telemetry (.ibt, Garage 61 .csv)", &["ibt", "csv"])
            .pick_file()
        {
            self.open_recording(path, ctx);
        }
    }

    fn pick_watch_folder(&mut self, ctx: &egui::Context) {
        if let Some(dir) = rfd::FileDialog::new().pick_folder() {
            match IbtFolderWatcher::start(dir, ctx.clone()) {
                Ok(w) => {
                    self.watcher = Some(w);
                    self.refresh_recent(ctx);
                }
                Err(e) => self.error = Some(e),
            }
        }
    }

    fn top_bar(&mut self, ctx: &egui::Context, app_bar: &mut dyn FnMut(&mut egui::Ui)) {
        let frame = bar_frame(SURFACE_COLOR);
        egui::TopBottomPanel::top("topbar")
            .frame(frame)
            .show(ctx, |ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.set_height(28.0);
                    theme::quiet_buttons(ui);
                    app_bar(ui);
                    // Without a recording the start screen has these.
                    if self.session.is_some() {
                        ui.add_enabled_ui(!self.loading, |ui| {
                            ui.spacing_mut().item_spacing.x = 0.0;
                            ui.menu_button("⏷", |ui| self.open_menu(ui))
                                .response
                                .on_hover_text("Other ways to open a lap");
                            if ui.button("Choose another lap").clicked() {
                                self.choose_lap(ctx);
                            }
                        });
                        if self.loading {
                            ui.spinner();
                        }
                    }
                    // What is open gets the room that is left.
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        self.open_recording_label(ui);
                    });
                });
            });
    }

    fn open_menu(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let recent = self.recent();
        // Long names widen the menu.
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
        for r in &recent {
            let button = egui::Button::new(combo_text(&r.track, &r.car)).shortcut_text(ago(r.at));
            let row = ui.add(button).on_hover_text(r.path.display().to_string());
            if row.clicked() {
                ui.close_menu();
                self.open_recording(r.path.clone(), &ctx);
            }
        }
        if !recent.is_empty() {
            ui.separator();
        }
        if ui.button("Garage 61 laps").clicked() {
            ui.close_menu();
            self.open_g61(&ctx);
        }
        if ui.button("Recording or CSV…").clicked() {
            ui.close_menu();
            self.pick_recording(&ctx);
        }
        if ui.button("Sample recording").clicked() {
            ui.close_menu();
            self.spawn_load_sample(ctx.clone());
        }
        ui.separator();
        if let Some(w) = &self.watcher {
            let dir = w.watch_dir.display().to_string();
            if ui
                .button("Stop opening new recordings")
                .on_hover_text(dir)
                .clicked()
            {
                ui.close_menu();
                self.watcher = None;
                self.refresh_recent(&ctx);
            }
        } else if ui.button("Open new recordings from a folder…").clicked() {
            ui.close_menu();
            self.pick_watch_folder(&ctx);
        }
    }

    /// Track, car and the recording's sessions.
    fn open_recording_label(&mut self, ui: &mut egui::Ui) {
        let Some(session) = &self.session else {
            return;
        };
        let meta = &session.analysis.meta;
        let file = format!("{} ({})", session.file_name, format_bytes(session.byte_len));
        let mut switch_to = None;
        if session.sessions.len() > 1 {
            for (i, a) in session.sessions.iter().enumerate() {
                if ui
                    .selectable_label(i == session.session_idx, &a.meta.session_type)
                    .on_hover_text(format!(
                        "{} laps, {} clean",
                        a.laps.len(),
                        a.clean_lap_count
                    ))
                    .clicked()
                {
                    switch_to = Some(i);
                }
            }
            ui.separator();
        }
        let track = RichText::new(&meta.track_name).size(15.0).strong();
        ui.add(egui::Label::new(track).truncate())
            .on_hover_text(&file);
        if ui.available_width() > 40.0 {
            let car = RichText::new(&meta.car_name).color(INK_MUTED);
            ui.add(egui::Label::new(car).truncate()).on_hover_text(file);
        }
        if let Some(i) = switch_to {
            self.switch_session(i);
        }
    }

    fn error_bar(&mut self, ctx: &egui::Context) {
        let Some(err) = self.error.clone() else {
            return;
        };
        egui::TopBottomPanel::top("error_bar")
            .frame(bar_frame(Color32::from_rgb(0x3A, 0x18, 0x1B)))
            .show(ctx, |ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.set_height(26.0);
                    if ui.button("Dismiss").clicked() {
                        self.error = None;
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.add(egui::Label::new(RichText::new(err).color(INK_COLOR)).truncate());
                    });
                });
            });
    }

    fn start_screen(&mut self, ctx: &egui::Context) {
        centered(ctx, |ui| {
            if self.loading {
                ui.add(egui::Spinner::new().size(28.0));
                ui.add_space(10.0);
                ui.label(RichText::new("Loading").size(16.0));
                return;
            }
            ui.label(RichText::new("Open a recording").size(24.0).strong());
            ui.add_space(14.0);
            let recent = self.recent();
            if !recent.is_empty() {
                panel(ui, Vec2::new(636.0, 0.0), |ui| {
                    for r in recent {
                        let cells = [
                            Cell::text(6.0, &r.track),
                            Cell::text(300.0, &r.car),
                            Cell {
                                color: INK_MUTED,
                                ..Cell::text(ui.available_width() - 6.0, &ago(r.at)).right()
                            },
                        ];
                        let name = format!("{} {}", r.track, r.car);
                        if table_row(ui, Some((&name, false)), &cells)
                            .on_hover_text(r.path.display().to_string())
                            .clicked()
                        {
                            self.open_recording(r.path, ctx);
                        }
                    }
                });
                ui.add_space(16.0);
            }
            let size = Vec2::new(220.0, 36.0);
            let from_g61 = self.open_from_g61;
            let name = |g61| {
                if g61 {
                    "Garage 61 laps"
                } else {
                    "Choose .ibt or .csv"
                }
            };
            let last_used = ui.add(theme::primary_button(name(from_g61), size));
            ui.add_space(6.0);
            let other = ui.add(egui::Button::new(name(!from_g61)).min_size(size));
            if last_used.clicked() || other.clicked() {
                if from_g61 == last_used.clicked() {
                    self.open_g61(ctx);
                } else {
                    self.pick_recording(ctx);
                }
            }
            ui.add_space(6.0);
            if ui
                .add(egui::Button::new("Sample recording").min_size(Vec2::new(220.0, 36.0)))
                .clicked()
            {
                self.spawn_load_sample(ctx.clone());
            }
            ui.add_space(16.0);
            let drop = "You can also drop a file here.";
            if let Some(w) = &self.watcher {
                let text = format!("New recordings in {} open by themselves.", {
                    w.watch_dir.display()
                });
                ui.label(RichText::new(drop).color(INK_MUTED));
                ui.label(RichText::new(text).color(INK_MUTED));
                if ui.link("Stop opening new recordings").clicked() {
                    self.watcher = None;
                    self.refresh_recent(ctx);
                }
            } else {
                ui.label(RichText::new(drop).color(INK_MUTED));
                if ui.link("Open new recordings from a folder…").clicked() {
                    self.pick_watch_folder(ctx);
                }
            }
        });
    }

    fn no_lap_screen(&mut self, ctx: &egui::Context) {
        centered(ctx, |ui| {
            let title = "No complete lap in this recording";
            ui.label(RichText::new(title).size(20.0).strong());
            ui.add_space(6.0);
            ui.label(
                RichText::new("The debrief needs at least one full timed lap.").color(INK_MUTED),
            );
            ui.add_space(14.0);
            if ui
                .add_enabled(
                    !self.loading,
                    theme::primary_button("Choose another lap", Vec2::new(220.0, 36.0)),
                )
                .clicked()
            {
                self.choose_lap(ctx);
            }
        });
    }

    /// Opens the Garage 61 popup with your latest laps.
    fn open_g61(&mut self, ctx: &egui::Context) {
        self.g61_open = true;
        self.g61_mine = None;
        self.g61_new_token = false;
        if !self.g61_token.trim().is_empty() {
            self.spawn_list_g61_laps(ctx.clone());
        }
    }

    fn garage61_popup(&mut self, ctx: &egui::Context) {
        let mut click: Option<G61Click> = None;
        let mut close = false;
        let can_set_a = self.session.is_some();
        let idle = !self.loading;
        let connected = !self.g61_token.trim().is_empty() && !self.g61_new_token;
        let screen = ctx.screen_rect().size();
        let popup = egui::Modal::new(egui::Id::new("g61_popup"))
            .frame(egui::Frame::popup(&ctx.style()).inner_margin(16));
        let modal = popup.show(ctx, |ui| {
            ui.set_width((screen.x - 60.0).min(640.0));
            ui.horizontal(|ui| {
                let title = if !connected {
                    "Connect to Garage 61"
                } else if self.g61_mine.is_none() {
                    "My recent laps"
                } else {
                    "Fastest laps"
                };
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    close = ui.button("Close").clicked();
                    if connected && self.g61_mine.is_some() {
                        let back = ui.add_enabled(idle, egui::Button::new("My recent laps"));
                        if back.clicked() {
                            self.g61_mine = None;
                            self.error = None;
                        }
                    }
                    if !idle {
                        ui.spinner();
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        let title = RichText::new(title).size(16.0).strong();
                        ui.add(egui::Label::new(title).truncate());
                    });
                });
            });
            ui.add_space(8.0);
            if let Some(err) = &self.error {
                ui.label(RichText::new(err).color(BRAKE_RED));
                ui.add_space(8.0);
            }
            ui.add_enabled_ui(idle, |ui| {
                if let Some(mine) = self.g61_mine.as_ref().filter(|_| connected) {
                    let loaded = idle && self.error.is_none();
                    let can_set_a = self.session.as_ref().is_some_and(|s| s.fits(mine));
                    let (rivals, kept) = (&self.g61_rivals, &self.g61_kept);
                    let dirs = self.g61_downloads.as_ref().map_or(&[][..], |d| &d.dirs);
                    g61_rivals(ui, mine, rivals, kept, dirs, loaded, can_set_a, &mut click);
                    return;
                }
                if connected {
                    if self.g61_laps.is_empty() && idle && self.error.is_none() {
                        ui.label("Garage 61 has no laps of yours with telemetry.");
                    }
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, true])
                        .max_height((screen.y - 260.0).max(120.0))
                        .show(ui, |ui| {
                            ui.set_max_width(ui.available_width() - SCROLL_BAR);
                            let combo = |l: &G61LapSummary| (l.track_id, l.car_id);
                            for group in self.g61_laps.chunk_by(|a, b| combo(a) == combo(b)) {
                                let can_set_a =
                                    self.session.as_ref().is_some_and(|s| s.fits(&group[0]));
                                g61_group(ui, group, &mut self.g61_unfolded, can_set_a, &mut click);
                            }
                        });
                } else {
                    ui.horizontal(|ui| {
                        let field = theme::text_field(
                            ui,
                            egui::TextEdit::singleline(&mut self.g61_token_input)
                                .password(true)
                                .hint_text("Personal access token")
                                .desired_width(260.0),
                        );
                        let entered =
                            field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        let typed = !self.g61_token_input.trim().is_empty();
                        let connect = ui
                            .add_enabled(typed, theme::primary_button("Connect", Vec2::ZERO))
                            .clicked();
                        if typed && (connect || entered) {
                            self.spawn_g61_connect(ctx.clone());
                        }
                        ui.hyperlink_to("Get a token", G61_TOKEN_PAGE);
                    });
                }
                ui.add_space(8.0);
                ui.separator();
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    let csv = || rfd::FileDialog::new().add_filter("Garage 61 CSV", &["csv"]);
                    if ui.button("Open CSV files…").clicked() {
                        if let Some(paths) = csv().pick_files() {
                            self.opening_from_g61 = Some(true);
                            self.spawn_load_g61_csv_files(paths, false, ctx.clone());
                        }
                    }
                    if can_set_a && ui.button("Use CSV as lap A…").clicked() {
                        if let Some(path) = csv().pick_file() {
                            self.spawn_load_g61_csv_files(vec![path], true, ctx.clone());
                        }
                    }
                    if connected && ui.button("Change token").clicked() {
                        self.g61_new_token = true;
                        self.error = None;
                    }
                });
            });
        });
        if close || modal.should_close() {
            self.g61_open = false;
        }
        match click {
            Some(G61Click::Open(id)) => {
                self.opening_from_g61 = Some(true);
                self.spawn_fetch_g61_api(id, false, ctx.clone());
            }
            Some(G61Click::UseAsA(id)) => self.spawn_fetch_g61_api(id, true, ctx.clone()),
            Some(G61Click::UseFileAsA(path)) => {
                self.spawn_load_g61_csv_files(vec![path], true, ctx.clone());
            }
            Some(G61Click::Remove(path)) => match std::fs::remove_file(&path) {
                Ok(()) => self.g61_kept.retain(|k| k.path != path),
                Err(e) => self.error = Some(format!("Could not remove the lap: {e}")),
            },
            Some(G61Click::Others(mine)) => self.spawn_list_g61_rivals(mine, ctx.clone()),
            Some(G61Click::Compare(rival)) => {
                if let Some(mine) = self.g61_mine.clone() {
                    self.spawn_compare_g61(mine, rival, ctx.clone());
                }
            }
            None => {}
        }
    }

    fn sidebar(
        &mut self,
        ctx: &egui::Context,
        session: &LoadedSession,
        a: &ResampledLap,
        asked: &mut Asked,
    ) {
        let analysis = &session.analysis;
        let b = self.comp_lap.and_then(|n| analysis.resampled_laps.get(&n));
        egui::SidePanel::left("studio_sidebar")
            .exact_width(264.0)
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(SURFACE_COLOR)
                    .inner_margin(egui::Margin::symmetric(14, 12)),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink(false)
                    .show(ui, |ui| {
                        self.laps_section(ui, session, asked);
                        section_gap(ui);
                        self.sectors_section(ui, a, b.unwrap_or(a), analysis);
                        section_gap(ui);
                        self.charts_section(ui, a, b);
                        self.stint_section(ui, analysis);
                    });
            });
    }

    fn laps_section(&mut self, ui: &mut egui::Ui, session: &LoadedSession, asked: &mut Asked) {
        let analysis = &session.analysis;
        let laps: Vec<&LapSummary> = analysis
            .laps
            .iter()
            .filter(|l| analysis.resampled_laps.contains_key(&l.lap_number))
            .collect();
        for (tag, color) in [("A", REF_BLUE), ("B", COMP_ORANGE)] {
            let is_a = tag == "A";
            let shown = if is_a { self.ref_lap } else { self.comp_lap };
            ui.horizontal(|ui| {
                badge_box(ui, tag, color);
                egui::ComboBox::from_id_salt(("lap_combo", tag))
                    .selected_text(
                        shown.map_or("Choose a lap".to_string(), |n| lap_label_text(analysis, n)),
                    )
                    .width(ui.available_width())
                    .show_ui(ui, |ui| {
                        for l in laps.iter().filter(|l| !is_a || is_complete(l)) {
                            let n = l.lap_number;
                            let text = lap_label_text(analysis, n);
                            if ui.selectable_label(shown == Some(n), text).clicked() {
                                if is_a {
                                    asked.lap_a = Some(n);
                                } else {
                                    self.comp_lap = Some(n);
                                }
                            }
                        }
                    });
            });
        }

        let summary = |n: Option<i32>| analysis.laps.iter().find(|l| Some(l.lap_number) == n);
        let (la, lb) = (summary(self.ref_lap), summary(self.comp_lap));
        ui.horizontal(|ui| {
            if let (Some(la), Some(lb)) = (la, lb) {
                let diff = lb.lap_time_sec - la.lap_time_sec;
                ui.label(RichText::new("B − A").color(INK_MUTED));
                ui.label(
                    RichText::new(format_delta(Some(diff), 3))
                        .monospace()
                        .size(17.0)
                        .color(loss_color(diff, 0.005)),
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(lb.is_some_and(is_complete), egui::Button::new("Swap"))
                    .on_disabled_hover_text("B is not a complete lap")
                    .clicked()
                {
                    asked.lap_a = self.comp_lap;
                    self.comp_lap = self.ref_lap;
                }
            });
        });

        if let (Some(la), Some(lb)) = (la, lb) {
            // Conditions that explain part of a gap between two laps.
            let mut rows = vec![
                ("Track temp", la.track_temp_c, lb.track_temp_c, "°C"),
                ("Fuel", la.fuel_start_liters, lb.fuel_start_liters, "L"),
            ];
            rows.retain(|(_, a, b, _)| a.is_some() || b.is_some());
            // Settings only when the driver changed them in between.
            for (i, (_, what, unit)) in DIALS.into_iter().enumerate() {
                if let (Some(a), Some(b)) = (la.dials[i], lb.dials[i]) {
                    if (a - b).abs() > 0.05 {
                        rows.push((what, Some(a), Some(b), unit));
                    }
                }
            }
            for (what, a, b, unit) in rows {
                let decimals = usize::from(what == "Brake bias");
                let v = |x: Option<f32>| x.map_or("?".to_string(), |x| format!("{x:.decimals$}"));
                let text = format!("A {}  B {} {unit}", v(a), v(b));
                value_row(ui, what, &text, INK_COLOR);
            }
        }

        if self.overlay_combo_of(session).is_some() {
            section_gap(ui);
            ui.horizontal(|ui| {
                ui.label(RichText::new("In-car overlay").color(INK_MUTED));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let shown = self.overlay_choice.as_ref().or(self.overlay_csv.as_ref());
                    let shown = shown.map_or("Garage 61 lap", |s| s);
                    ui.add(egui::Label::new(shown).truncate());
                });
            });
            ui.horizontal(|ui| {
                if let Some(a) = self.ref_lap {
                    let same_car = a != G61_LAP || !session.g61_other_car;
                    let on_overlay = self.overlay_choice.as_ref().is_some_and(|c| {
                        *c == lap_label_text(analysis, a)
                            || a == G61_LAP && Some(c) == analysis.picked_label.as_ref()
                    });
                    if !on_overlay
                        && ui
                            .add_enabled(same_car, egui::Button::new("Use lap A"))
                            .on_hover_text(
                                "Shows lap A and its beeps on the in-car overlay \
                                 for this car and track",
                            )
                            .on_disabled_hover_text(
                                "Garage 61 does not confirm that lap A is from this car",
                            )
                            .clicked()
                    {
                        asked.overlay = Some(OverlayAction::Use(a));
                    }
                }
                let reset = match self.overlay_csv {
                    Some(_) => "Use CSV",
                    None => "Use Garage 61 lap",
                };
                if self.overlay_choice.is_some() && ui.button(reset).clicked() {
                    asked.overlay = Some(OverlayAction::Clear);
                }
            });
            if let Some(err) = &self.overlay_error {
                ui.label(RichText::new(err).color(BRAKE_RED));
            }
        }
    }

    fn sectors_section(
        &mut self,
        ui: &mut egui::Ui,
        a: &ResampledLap,
        b: &ResampledLap,
        analysis: &DebriefAnalysis,
    ) {
        let w = ui.available_width();
        let (mid, right) = (w * 0.56, w - 6.0);
        table_row(
            ui,
            None,
            &[
                Cell::head(6.0, "Sector", INK_MUTED),
                Cell::head(mid, "A", REF_BLUE).right(),
                Cell::head(right, "B − A", INK_MUTED).right(),
            ],
        );
        let (sa, sb) = (sector_times_4(a), sector_times_4(b));
        for s in 0..4 {
            let d = sb[s] - sa[s];
            let name = format!("S{}", s + 1);
            let row = [
                Cell::text(6.0, &name),
                Cell::number(mid, &format!("{:.3}", sa[s]), INK_COLOR),
                Cell::number(right, &format_delta(Some(d), 3), loss_color(d, 0.01)),
            ];
            if table_row(ui, Some((&name, false)), &row).clicked() {
                let len = analysis.meta.track_length_meters;
                self.zoom_to([s, s + 1].map(|s| s as f64 * 0.25 * len));
            }
        }
    }

    fn charts_section(
        &mut self,
        ui: &mut egui::Ui,
        lap_a: &ResampledLap,
        lap_b: Option<&ResampledLap>,
    ) {
        let lap_b = lap_b.filter(|b| b.lap_number != lap_a.lap_number);
        ui.horizontal(|ui| {
            ui.label(RichText::new("Charts").strong());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Default").clicked() {
                    self.charts = ChartSelection::default();
                }
            });
        });
        let c = &mut self.charts;
        egui::Grid::new("charts_picker")
            .num_columns(2)
            .spacing(Vec2::new(10.0, 2.0))
            .show(ui, |ui| {
                ui.add_enabled(lap_b.is_some(), theme::checkbox(&mut c.gap, "Gap (B − A)"))
                    .on_disabled_hover_text("Needs two laps");
                ui.add(theme::checkbox(&mut c.speed, "Speed"));
                ui.end_row();
                ui.add(theme::checkbox(&mut c.pedals, "Pedals"));
                ui.add(theme::checkbox(&mut c.steering, "Steering"));
                ui.end_row();
                let mut split = !c.pedals_combined;
                ui.add_enabled(c.pedals, theme::checkbox(&mut split, "Split pedals"))
                    .on_hover_text("Throttle and brake in separate charts");
                c.pedals_combined = !split;
                ui.add(theme::checkbox(&mut c.steer_force, "Steering force"));
                ui.end_row();
                ui.add(theme::checkbox(&mut c.gear, "Gear"));
                ui.add_enabled(
                    has_balance(Some(lap_a)) || has_balance(lap_b),
                    theme::checkbox(&mut c.balance, "Balance"),
                )
                .on_hover_text(
                    "Steering compared with what this car needs there, in degrees.\n\
                     + less lock (oversteer), − more lock (understeer)",
                )
                .on_disabled_hover_text(NO_BALANCE);
                ui.end_row();
                ui.add(theme::checkbox(&mut c.yaw_rate, "Yaw rate"));
                ui.add(theme::checkbox(&mut c.lat_g, "Lateral g"));
                ui.end_row();
                ui.add(theme::checkbox(&mut c.rotation, "Rotation"));
                ui.add_enabled(
                    lap_b.is_some_and(|l| l.pos.is_some()) && lap_a.pos.is_some(),
                    theme::checkbox(&mut c.line, "Line (B − A)"),
                )
                .on_hover_text(
                    "Meters between the two laps' lines.\n\
                     + B is to the left of A, − to the right",
                )
                .on_disabled_hover_text("Needs two laps with GPS position");
                ui.end_row();
            });
    }

    /// Whether more than one lap of yours is compared with lap A; one has no median of its own.
    fn several_laps(&self) -> bool {
        self.cached_segments.iter().any(|s| s.clean_lap_count > 1)
    }

    fn stint_section(&mut self, ui: &mut egui::Ui, analysis: &DebriefAnalysis) {
        // From your own best lap, whichever lap is A. The theoretical best of one lap is itself.
        let theo = self
            .cached_theo_best
            .filter(|_| self.cached_envelope.is_some());
        let lap_times = !charts::clean_laps(analysis).is_empty();
        if theo.is_none() && analysis.fuel.is_none() && !lap_times {
            return;
        }
        section_gap(ui);
        if lap_times {
            charts::lap_times(ui, analysis, self.cached_theo_best);
            ui.add_space(6.0);
        }
        if let Some((best, theo)) = analysis.best_clean_lap_sec.zip(theo) {
            value_row(
                ui,
                "Theoretical best",
                &format_lap_time(Some(theo)),
                INK_COLOR,
            );
            let gain = (best - theo).max(0.0);
            let color = if gain > 0.0005 { GAIN_GREEN } else { INK_MUTED };
            value_row(ui, "Potential gain", &format!("{gain:.3}s"), color);
        }
        if let Some(fuel) = analysis.fuel {
            let text = format!("{:.2} L", fuel.median_l_per_lap);
            value_row(ui, "Fuel per lap", &text, INK_COLOR).on_hover_text(format!(
                "Median of {} clean laps, max {:.2} L",
                fuel.lap_count, fuel.max_l_per_lap
            ));
            ui.horizontal(|ui| {
                ui.label(RichText::new("Fuel for").color(INK_MUTED));
                ui.add(
                    egui::DragValue::new(&mut self.race_minutes)
                        .range(1..=1440)
                        .suffix(" min"),
                );
                let (laps, liters) = fuel.race_fuel_liters(self.race_minutes, 1);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(RichText::new(format!("{liters:.1} L")).monospace())
                        .on_hover_text(format!(
                            "{laps} laps and 1 spare. {:.1} L at your highest burn",
                            f64::from(laps + 1) * fuel.max_l_per_lap
                        ));
                });
            });
        }
        if let Some(ffb) = analysis.ffb {
            let color = match ffb.clip_pct {
                p if p >= 10.0 => BRAKE_RED,
                p if p >= 2.0 || ffb.suggested_max_force_nm.is_some() => ABS_AMBER,
                _ => INK_COLOR,
            };
            let text = format!("{:.1}%", ffb.clip_pct);
            value_row(ui, "Force feedback clipping", &text, color).on_hover_text(format!(
                "Share of cornering with the force at its limit.\n\
                 99th percentile cornering torque {:.1} N·m, max force {:.1} N·m",
                ffb.p99_torque_nm, ffb.max_ffb_nm
            ));
            if let Some(nm) = ffb.suggested_max_force_nm {
                let text = format!("at least {nm:.0} N·m");
                value_row(ui, "Raise max force to", &text, color);
            }
        }
    }

    /// Map, corner losses and the open corner, then the charts.
    fn workspace(&mut self, ctx: &egui::Context, analysis: &DebriefAnalysis, a: &ResampledLap) {
        let b = self.comp_lap.and_then(|n| analysis.resampled_laps.get(&n));
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(BG_COLOR).inner_margin(10.0))
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing = Vec2::splat(GAP);
                // With enough height the corner stays in view while the charts scroll.
                if ui.available_height() >= 720.0 && ui.available_width() >= SIDE_BY_SIDE {
                    self.corners_row(ui, analysis, a, b, true);
                    self.telemetry(ui, analysis, a, b, true);
                } else {
                    egui::ScrollArea::vertical()
                        .auto_shrink(false)
                        .show(ui, |ui| {
                            ui.set_max_width(ui.available_width() - SCROLL_BAR);
                            self.corners_row(ui, analysis, a, b, false);
                            self.telemetry(ui, analysis, a, b, false);
                        });
                }
            });
    }

    /// The open corner. Without one, the corner that costs the most on the stretch in view, or
    /// the nearest one when that has none.
    fn shown_corner(&self, track_len: f64) -> Option<&CornerSegment> {
        let all = self.cached_segments.iter();
        let is_open = |s: &&CornerSegment| self.active_segment_id.as_ref() == Some(&s.id);
        if let Some(open) = all.clone().find(is_open) {
            return Some(open);
        }
        let [from, to] = self.zoomed;
        let apex = |s: &CornerSegment| s.apex_pct * track_len;
        let in_view = all.clone().filter(|s| (from..=to).contains(&apex(s)));
        // Of equal ones `max_by` takes the last, and a lap on its own loses nothing anywhere.
        in_view
            .rev()
            .max_by(|a, b| a.median_loss_sec.total_cmp(&b.median_loss_sec))
            .or_else(|| {
                let away = |s: &CornerSegment| (apex(s) - (from + to) / 2.0).abs();
                all.min_by(|a, b| away(a).total_cmp(&away(b)))
            })
    }

    fn corners_row(
        &mut self,
        ui: &mut egui::Ui,
        analysis: &DebriefAnalysis,
        a: &ResampledLap,
        b: Option<&ResampledLap>,
        fill: bool,
    ) {
        let w = ui.available_width();
        let map_w = (w * 0.27).clamp(230.0, 360.0);
        let side_by_side = w >= SIDE_BY_SIDE;
        let h = if fill {
            (ui.available_height() * 0.28).clamp(242.0, 270.0)
        } else if side_by_side {
            242.0
        } else {
            205.0
        };
        let table_w = if side_by_side {
            (w * 0.34).clamp(340.0, 440.0)
        } else {
            w - map_w - GAP
        };
        let shown = self
            .shown_corner(analysis.meta.track_length_meters)
            .cloned();
        ui.horizontal_top(|ui| {
            panel(ui, Vec2::new(map_w, h), |ui| {
                self.map_panel(ui, analysis, b.unwrap_or(a), shown.as_ref());
            });
            panel(ui, Vec2::new(table_w, h), |ui| {
                self.losses_panel(ui, analysis, a, b, shown.as_ref());
            });
            if let (true, Some(seg)) = (side_by_side, &shown) {
                let rest = w - map_w - table_w - 2.0 * GAP;
                panel(ui, Vec2::new(rest, h), |ui| {
                    self.corner_panel(ui, analysis, a, b, seg);
                });
            }
        });
        if let (false, Some(seg)) = (side_by_side, &shown) {
            panel(ui, Vec2::new(w, 0.0), |ui| {
                self.corner_panel(ui, analysis, a, b, seg);
            });
        }
    }

    fn map_panel(
        &mut self,
        ui: &mut egui::Ui,
        analysis: &DebriefAnalysis,
        lap: &ResampledLap,
        shown: Option<&CornerSegment>,
    ) {
        if !has_balance(Some(lap)) && self.track_trace == TrackTraceMode::Balance {
            self.track_trace = TrackTraceMode::Pedals;
        }
        ui.horizontal(|ui| {
            let play = if self.playing { "Pause" } else { "Play" };
            if ui.button(play).clicked() {
                self.playing = !self.playing;
            }
            egui::ComboBox::from_id_salt("playback_speed")
                .selected_text(format!("{}x", self.playback_speed))
                .width(58.0)
                .show_ui(ui, |ui| {
                    for spd in [0.25f32, 0.5, 1.0, 2.0] {
                        ui.selectable_value(&mut self.playback_speed, spd, format!("{spd}x"));
                    }
                });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                egui::ComboBox::from_id_salt("track_trace")
                    .selected_text(self.track_trace.name())
                    .width(84.0)
                    .show_ui(ui, |ui| {
                        for mode in TrackTraceMode::ALL {
                            ui.add_enabled_ui(
                                mode != TrackTraceMode::Balance || has_balance(Some(lap)),
                                |ui| {
                                    ui.selectable_value(&mut self.track_trace, mode, mode.name())
                                        .on_disabled_hover_text(NO_BALANCE);
                                },
                            );
                        }
                    });
            });
        });
        ui.spacing_mut().interact_size.y = 16.0;
        let legend_h = 16.0;
        if let Some(outline) = &analysis.track_outline {
            let track_len = analysis.meta.track_length_meters;
            let size = Vec2::new(ui.available_width(), ui.available_height() - legend_h - 6.0);
            let clicked = draw_telemetry_track_map(
                ui,
                size,
                outline,
                lap,
                self.track_trace,
                analysis.steer_fit.map_or(f32::MAX, |f| f.notable_deg),
                &self.cached_segments,
                shown,
                self.cursor_meters.map(|m| (m / track_len).clamp(0.0, 1.0)),
            );
            if let Some(seg) = clicked.and_then(|i| self.cached_segments.get(i).cloned()) {
                self.toggle_corner(&seg, track_len);
            }
        }
        ui.horizontal(|ui| {
            ui.set_height(legend_h);
            for (color, what) in self.track_trace.legend() {
                let (dot, _) = ui.allocate_exact_size(Vec2::splat(8.0), egui::Sense::hover());
                ui.painter().circle_filled(dot.center(), 4.0, color);
                ui.label(RichText::new(what).size(12.0).color(INK_MUTED));
                ui.add_space(4.0);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let is_b = Some(lap.lap_number) == self.comp_lap;
                let (text, color) = if is_b {
                    ("Lap B", COMP_ORANGE)
                } else {
                    ("Lap A", REF_BLUE)
                };
                ui.label(RichText::new(text).size(12.0).color(color));
            });
        });
    }

    fn losses_panel(
        &mut self,
        ui: &mut egui::Ui,
        analysis: &DebriefAnalysis,
        a: &ResampledLap,
        b: Option<&ResampledLap>,
        shown: Option<&CornerSegment>,
    ) {
        let track_len = analysis.meta.track_length_meters;
        let laps = compared_laps(analysis);
        let b = b.filter(|b| b.lap_number != a.lap_number);
        let typical = self.several_laps();
        ui.horizontal(|ui| {
            // As high as the buttons beside it, so the panels' first rows line up.
            ui.set_height(ui.spacing().interact_size.y);
            if typical {
                ui.label(RichText::new("Corner losses").size(15.0).strong())
                    .on_hover_text(format!("Your {laps} laps against lap A"));
            } else {
                let title = if b.is_some() {
                    "Corner losses"
                } else {
                    "Corners"
                };
                ui.label(RichText::new(title).size(15.0).strong());
            }
        });

        // Each corner with what lap B loses there.
        let mut sorted: Vec<(CornerSegment, f64)> = self
            .cached_segments
            .iter()
            .map(|seg| {
                let lost = b.map_or(0.0, |b| {
                    compare_corner(a, b, &self.cached_segments, seg, track_len).total_sec()
                });
                (seg.clone(), lost)
            })
            .collect();
        let sort_mode = match self.sort_mode {
            SortMode::LapB | SortMode::Median if b.is_none() && !typical => SortMode::TrackOrder,
            SortMode::LapB if b.is_none() => SortMode::Median,
            SortMode::Median if !typical => SortMode::LapB,
            mode => mode,
        };
        match sort_mode {
            SortMode::TrackOrder => sorted.sort_by_key(|(s, _)| s.index),
            SortMode::Median => {
                sorted.sort_by(|(a, _), (b, _)| b.median_loss_sec.total_cmp(&a.median_loss_sec))
            }
            SortMode::LapB => sorted.sort_by(|(_, a), (_, b)| b.total_cmp(a)),
        }

        let w = ui.available_width();
        let cols = [0.46, 0.7].map(|f| w * f);
        let last = w - 6.0;
        let lap_b = if typical {
            (cols[0] + 12.0, cols[1])
        } else {
            (70.0, last)
        };
        let head = if typical {
            let slower = [Cell::head(last, "Laps slower", INK_MUTED).right()];
            table_row(ui, None, &slower).on_hover_text(format!(
                "How many {laps} laps lose more than 0.04 s to lap A"
            ))
        } else {
            table_row(ui, None, &[])
        };
        let head = head.rect;
        let median = format!("Time lost to lap A up to the next corner, in a typical {laps} lap");
        for (mode, name, from, to, hint) in [
            (SortMode::TrackOrder, "Turn", 0.0, 60.0, "In track order"),
            (SortMode::Median, "Median vs A", 70.0, cols[0], &median),
            (
                SortMode::LapB,
                "Lap B",
                lap_b.0,
                lap_b.1,
                "Time lap B loses to lap A up to the next corner",
            ),
        ] {
            if mode == SortMode::LapB && b.is_none() || mode == SortMode::Median && !typical {
                continue;
            }
            let x = head.left();
            let area = egui::Rect::from_x_y_ranges(x + from..=x + to, head.y_range());
            let resp = ui.interact(area, ui.id().with(name), egui::Sense::click());
            let sorted_by = sort_mode == mode;
            resp.widget_info(|| {
                egui::WidgetInfo::selected(egui::WidgetType::Button, true, sorted_by, name)
            });
            let color = if sorted_by || resp.hovered() || resp.has_focus() {
                INK_COLOR
            } else {
                INK_MUTED
            };
            let arrow = if sorted_by { "⏷" } else { "" };
            let (at, align, text) = if mode == SortMode::TrackOrder {
                let at = area.left_center() + Vec2::new(6.0, 0.0);
                (at, egui::Align2::LEFT_CENTER, format!("{name} {arrow}"))
            } else {
                let at = area.right_center();
                (at, egui::Align2::RIGHT_CENTER, format!("{arrow} {name}"))
            };
            let font = FontId::proportional(12.0);
            ui.painter().text(at, align, text, font, color);
            if resp.on_hover_text(hint).clicked() {
                self.sort_mode = mode;
            }
        }

        let found = analysis.lockups.as_deref().unwrap_or(&[]);
        let below = found.len().min(3) as f32 * ROW_H;
        egui::ScrollArea::vertical()
            .id_salt("corner_losses")
            .max_height((ui.available_height() - below - 6.0).max(60.0))
            .show(ui, |ui| {
                for (seg, lost) in &sorted {
                    let laps = format!("{}/{}", seg.recurrence_count, seg.clean_lap_count);
                    let median = format_delta(Some(seg.median_loss_sec), 3);
                    let mut row = vec![Cell::text(6.0, &seg.label)];
                    if typical {
                        let color = loss_color(seg.median_loss_sec, 0.04);
                        row.push(Cell::number(cols[0], &median, color));
                        row.push(Cell::number(last, &laps, INK_COLOR));
                    }
                    if b.is_some() {
                        let text = format_delta(Some(*lost), 3);
                        row.push(Cell::number(lap_b.1, &text, loss_color(*lost, 0.04)));
                    }
                    let is_shown = shown.is_some_and(|s| s.id == seg.id);
                    if table_row(ui, Some((&seg.label, is_shown)), &row).clicked() {
                        self.toggle_corner(seg, track_len);
                    }
                }
            });

        ui.add_space(4.0);
        egui::ScrollArea::vertical()
            .id_salt("lockups")
            .show(ui, |ui| {
                for l in found {
                    let text = lockup_text(l, &self.cached_segments);
                    if table_row(ui, Some((&text, false)), &[Cell::text(6.0, &text)])
                        .on_hover_text(
                            "Time against the median of your other laps, from just before \
                             the lockup to just after it",
                        )
                        .clicked()
                    {
                        self.comp_lap = Some(l.lap_number);
                        self.zoom_to([l.window.0, l.window.1].map(|p| f64::from(p) * track_len));
                        self.cursor_meters = Some(f64::from(l.pct) * track_len);
                    }
                }
            });
    }

    /// Zooms to the corner, or back to the full lap when it is open already.
    fn toggle_corner(&mut self, seg: &CornerSegment, track_len: f64) {
        if self.active_segment_id.as_deref() == Some(seg.id.as_str()) {
            self.zoom_to([0.0, track_len]);
            return;
        }
        let pad = track_len * 0.018;
        self.zoom_to([
            (seg.start_meters - pad).max(0.0),
            (seg.end_meters + pad).min(track_len),
        ]);
        self.active_segment_id = Some(seg.id.clone());
        self.cursor_meters = Some(seg.apex_pct * track_len);
    }

    /// What lap B did differently from lap A in one corner.
    fn corner_panel(
        &mut self,
        ui: &mut egui::Ui,
        analysis: &DebriefAnalysis,
        a: &ResampledLap,
        b: Option<&ResampledLap>,
        seg: &CornerSegment,
    ) {
        let track_len = analysis.meta.track_length_meters;
        let Some(b) = b.filter(|b| b.lap_number != a.lap_number) else {
            ui.label(RichText::new(&seg.label).size(19.0).strong());
            let why = if analysis.resampled_laps.len() > 1 {
                "Choose another lap as B to compare."
            } else {
                "This recording has no other lap to compare."
            };
            ui.label(RichText::new(why).color(INK_MUTED));
            return;
        };
        let c = compare_corner(a, b, &self.cached_segments, seg, track_len);
        let total = c.total_sec();
        ui.horizontal(|ui| {
            ui.label(RichText::new(&seg.label).size(19.0).strong());
            let text = match total {
                t if t.abs() < 0.005 => "B and A are level".to_string(),
                t if t > 0.0 => format!("B loses {t:.2} s"),
                t => format!("B gains {:.2} s", -t),
            };
            ui.label(
                RichText::new(text)
                    .size(19.0)
                    .color(loss_color(total, 0.005)),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let open = self.active_segment_id.as_ref() == Some(&seg.id);
                let text = if open {
                    "Full lap".to_string()
                } else {
                    format!("Zoom to {}", seg.label)
                };
                if ui.button(text).clicked() {
                    self.toggle_corner(seg, track_len);
                }
            });
        });
        ui.spacing_mut().interact_size.y = 16.0;
        ui.horizontal(|ui| {
            for (what, sec) in [
                ("Entry", c.entry_sec),
                ("Exit", c.exit_sec),
                ("Straight after", c.straight_sec),
            ] {
                ui.label(RichText::new(what).color(INK_MUTED));
                ui.label(
                    RichText::new(format_delta(Some(sec), 2))
                        .monospace()
                        .color(loss_color(sec, 0.01)),
                );
                ui.add_space(8.0);
            }
        });
        ui.add_space(4.0);
        egui::ScrollArea::vertical()
            .id_salt("corner_facts")
            .max_height(ui.available_height().max(100.0))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 3.0;
                let mut facts = corner_facts(&c);
                let varies: Vec<String> = [
                    seg.brake_point_spread_meters
                        .map(|m| format!("braking ±{m:.0} m")),
                    // 0 when fewer than two laps count.
                    (seg.apex_speed_spread_kph > 0.0)
                        .then(|| format!("min speed ±{:.0} km/h", seg.apex_speed_spread_kph)),
                ]
                .into_iter()
                .flatten()
                .collect();
                if !varies.is_empty() {
                    facts.push(("Your laps vary", varies.join(", "), INK_COLOR));
                }
                let row = |ui: &mut egui::Ui, what: &str, value: &mut dyn FnMut(&mut egui::Ui)| {
                    ui.horizontal_top(|ui| {
                        let name = ui.label(RichText::new(what).color(INK_MUTED));
                        ui.add_space(104.0 - name.rect.width());
                        value(ui);
                    });
                };
                for (what, text, color) in facts {
                    row(ui, what, &mut |ui| {
                        ui.add(egui::Label::new(RichText::new(&text).color(color)).wrap());
                    });
                }
                if let Some(n) = seg.faster_lap.filter(|n| *n != b.lap_number) {
                    row(ui, "Fastest here", &mut |ui| {
                        let link = ui.link(format!("Lap {n}")).on_hover_text("Use as lap B");
                        if link.clicked() {
                            self.comp_lap = Some(n);
                        }
                    });
                }
            });
    }

    /// The charts and the stint's lap times. `fill`: takes the height that is left and scrolls
    /// inside it.
    fn telemetry(
        &mut self,
        ui: &mut egui::Ui,
        analysis: &DebriefAnalysis,
        a: &ResampledLap,
        b: Option<&ResampledLap>,
        fill: bool,
    ) {
        let track_len = analysis.meta.track_length_meters;
        let request = ui
            .ctx()
            .data_mut(|d| d.remove_temp::<[f64; 2]>(egui::Id::new(DRAG_ZOOM_REQ)));
        if let Some([x0, x1]) = request {
            self.zoom_to([x0.max(0.0), x1.min(track_len)]);
        }
        let height = if fill { ui.available_height() } else { 0.0 };
        let size = Vec2::new(ui.available_width(), height);
        let b = b.filter(|b| b.lap_number != a.lap_number);
        let (chart_count, plots) = self.charts.available(a, b).heights();
        let any = chart_count > 0.0;
        panel(ui, size, |ui| {
            ui.horizontal(|ui| {
                for (tag, lap, color) in [("A", Some(a), REF_BLUE), ("B", b, COMP_ORANGE)] {
                    let Some(lap) = lap else {
                        continue;
                    };
                    let (line, _) =
                        ui.allocate_exact_size(Vec2::new(18.0, 12.0), egui::Sense::hover());
                    ui.painter()
                        .hline(line.x_range(), line.center().y, Stroke::new(2.5, color));
                    let name = lap_label_text(analysis, lap.lap_number);
                    ui.label(format!("{tag}  {name}"));
                    ui.add_space(10.0);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if !any {
                        return;
                    }
                    let how = "Drag across a chart to zoom in, double-click for this. \
                               The mouse's back button returns to the previous zoom.";
                    let zoomed = differs(self.zoomed, [0.0, track_len], 1.0);
                    if ui
                        .add_enabled(zoomed, egui::Button::new("Full lap"))
                        .on_hover_text(how)
                        .on_disabled_hover_text(how)
                        .clicked()
                    {
                        self.zoom_to([0.0, track_len]);
                    }
                    if let Some(m) = self.cursor_meters {
                        ui.label(RichText::new(format!("{m:.0} m")).monospace());
                    }
                });
            });

            // Below here are rows of text, not of buttons.
            ui.spacing_mut().interact_size.y = 14.0;
            let gap_from = self
                .cached_segments
                .iter()
                .find(|s| self.active_segment_id.as_ref() == Some(&s.id))
                .map(|s| (s.start_pct, s.label.clone()));
            let shown = self.shown_corner(track_len).cloned();
            let mut charts = Charts {
                link: egui::Id::new("studio_link"),
                set_bounds: self.pending_x_bounds.take(),
                track_len,
                a,
                b,
                cursor_m: self.cursor_meters,
                hovered_m: None,
                // A pointer left on a chart must not hold playback in place.
                follow_pointer: !self.playing
                    || ui.input(|i| i.pointer.delta() != Vec2::ZERO || i.pointer.any_down()),
                focus: shown.as_ref().map(|s| [s.start_meters, s.end_meters]),
                view: None,
                turns: self
                    .cached_segments
                    .iter()
                    .map(|s| s.apex_pct * track_len)
                    .collect(),
                scale: 1.0,
            };
            const TURNS_H: f32 = 20.0;
            let mut width = ui.available_width();
            if fill {
                let scales = if any { TURNS_H + DISTANCE_H } else { 0.0 };
                let room = ui.available_height() - scales - chart_count * charts::TITLE_H;
                let scale = room / plots.max(1.0);
                if scale < MIN_SCALE {
                    width -= SCROLL_BAR;
                }
                charts.scale = scale.max(MIN_SCALE);
            }
            if any {
                ui.scope(|ui| {
                    ui.set_max_width(width);
                    plot_turn_labels(
                        ui,
                        charts.link,
                        charts.set_bounds,
                        &self.cached_segments,
                        shown.as_ref(),
                        track_len,
                    );
                });
            }
            let stack = |ui: &mut egui::Ui| {
                ui.set_max_width(width);
                self.draw_charts(ui, &mut charts, gap_from, analysis);
                if any {
                    charts::distance_axis(ui, charts.link, charts.set_bounds, track_len);
                }
            };
            if fill {
                egui::ScrollArea::vertical()
                    .auto_shrink(false)
                    .show(ui, |ui| stack(ui));
            } else {
                stack(ui);
            }
            // The mouse wheel zooms and scrolls the charts without `zoom_to`.
            if let Some([from, to]) = charts.view {
                let shown = [from.max(0.0), to.min(track_len)];
                let (zooming, now) = ui.input(|i| (i.zoom_delta() != 1.0, i.time));
                if zooming && differs(self.zoomed, shown, 1e-6) {
                    if now - self.wheel_zoomed_at > 0.5 {
                        self.remember_zoom();
                    }
                    self.wheel_zoomed_at = now;
                }
                self.forget_zooms_at_full_lap(shown);
                self.zoomed = shown;
                let left_view = |s: &CornerSegment| {
                    self.active_segment_id.as_ref() == Some(&s.id)
                        && (s.end_meters < from || s.start_meters > to)
                };
                if self.cached_segments.iter().any(left_view) {
                    self.active_segment_id = None;
                }
            }
            if charts.hovered_m.is_some() && charts.hovered_m != self.cursor_meters {
                self.cursor_meters = charts.hovered_m;
                // The charts above the pointer still show the old spot.
                ui.ctx().request_repaint();
            }
        });
    }
}

impl eframe::App for StintDebriefApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.render_ui(ctx);
    }
}

/// Whether an end of two stretches of track is more than `by` (m) apart.
fn differs(a: [f64; 2], b: [f64; 2], by: f64) -> bool {
    (a[0] - b[0]).abs().max((a[1] - b[1]).abs()) > by
}

/// Which laps the corner losses and the speed range come from, see `comparable_laps`.
fn compared_laps(analysis: &DebriefAnalysis) -> &'static str {
    if analysis.clean_lap_count > 0 {
        "clean"
    } else {
        "complete"
    }
}

const GAP: f32 = 10.0;
/// How many of the latest recordings are offered.
const RECENT_RECORDINGS: usize = 5;
const ROW_H: f32 = 21.0;
/// From this width on, the open corner sits next to the corner table.
const SIDE_BY_SIDE: f32 = 960.0;
/// The scroll bar floats over the content, so content that scrolls leaves this free for it.
const SCROLL_BAR: f32 = 10.0;
/// Charts lower than this scroll instead.
const MIN_SCALE: f32 = 0.75;
/// Room the distance scale takes.
const DISTANCE_H: f32 = 20.0;

/// What the sidebar asks for that needs the session back in place.
#[derive(Default)]
struct Asked {
    lap_a: Option<i32>,
    overlay: Option<OverlayAction>,
}

/// Orange when B loses more than `notable` seconds, green when it gains.
fn loss_color(sec: f64, notable: f64) -> Color32 {
    match sec {
        s if s > notable => COMP_ORANGE,
        s if s < -notable => GAIN_GREEN,
        _ => INK_COLOR,
    }
}

fn bar_frame(fill: Color32) -> egui::Frame {
    egui::Frame::new()
        .fill(fill)
        .inner_margin(egui::Margin::symmetric(14, 8))
}

/// A panel of this outer size; with height 0 it is as high as its content.
fn panel(ui: &mut egui::Ui, size: Vec2, add: impl FnOnce(&mut egui::Ui)) {
    panel_frame().show(ui, |ui| {
        ui.spacing_mut().item_spacing = Vec2::new(8.0, 4.0);
        // Margin and border on both sides.
        ui.set_width(size.x - 24.0);
        if size.y > 0.0 {
            ui.set_height(size.y - 24.0);
        }
        ui.vertical(add);
    });
}

fn section_gap(ui: &mut egui::Ui) {
    ui.add_space(6.0);
    ui.separator();
    ui.add_space(6.0);
}

fn value_row(ui: &mut egui::Ui, what: &str, value: &str, color: Color32) -> egui::Response {
    ui.horizontal(|ui| {
        ui.spacing_mut().interact_size.y = 20.0;
        ui.label(RichText::new(what).color(INK_MUTED));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(RichText::new(value).monospace().color(color));
        });
    })
    .response
}

/// Content in the middle of the window.
fn centered(ctx: &egui::Context, add: impl FnOnce(&mut egui::Ui)) {
    egui::CentralPanel::default()
        .frame(egui::Frame::new().fill(BG_COLOR))
        .show(ctx, |ui| {
            ui.add_space((ui.available_height() * 0.5 - 130.0).max(24.0));
            ui.vertical_centered(add);
        });
}

struct Cell {
    x: f32,
    align: egui::Align2,
    text: String,
    font: FontId,
    color: Color32,
}

impl Cell {
    fn text(x: f32, text: &str) -> Self {
        Self {
            x,
            align: egui::Align2::LEFT_CENTER,
            text: text.to_string(),
            font: FontId::proportional(13.5),
            color: INK_COLOR,
        }
    }

    fn head(x: f32, text: &str, color: Color32) -> Self {
        Self {
            font: FontId::proportional(12.0),
            color,
            ..Self::text(x, text)
        }
    }

    /// `x` is the right edge.
    fn number(x: f32, text: &str, color: Color32) -> Self {
        Self {
            font: FontId::monospace(12.5),
            color,
            ..Self::text(x, text)
        }
        .right()
    }

    fn right(self) -> Self {
        Self {
            align: egui::Align2::RIGHT_CENTER,
            ..self
        }
    }
}

/// A full-width table row. `pick`: its name and whether it is selected, when it can be clicked.
fn table_row(ui: &mut egui::Ui, pick: Option<(&str, bool)>, cells: &[Cell]) -> egui::Response {
    let sense = if pick.is_some() {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    ui.spacing_mut().item_spacing.y = 0.0;
    let size = Vec2::new(ui.available_width(), ROW_H);
    let (rect, resp) = ui.allocate_exact_size(size, sense);
    if let Some((name, selected)) = pick {
        resp.widget_info(|| {
            egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, true, selected, name)
        });
        let fill = if selected {
            Some(ui.visuals().selection.bg_fill)
        } else if resp.hovered() || resp.has_focus() {
            Some(ui.visuals().widgets.inactive.weak_bg_fill)
        } else {
            None
        };
        if let Some(fill) = fill {
            ui.painter().rect_filled(rect, 4.0, fill);
        }
    }
    for c in cells {
        let pos = egui::pos2(rect.left() + c.x, rect.center().y);
        ui.painter()
            .text(pos, c.align, &c.text, c.font.clone(), c.color);
    }
    resp
}

/// The track and car of a Garage 61 lap.
fn g61_combo_text(lap: &G61LapSummary) -> egui::text::LayoutJob {
    let track = format!("{} {}", lap.track_name, lap.track_variant);
    combo_text(track.trim(), &lap.car_name)
}

/// How long ago, `3 h ago`.
fn ago(at: SystemTime) -> String {
    let minutes = at.elapsed().unwrap_or_default().as_secs() / 60;
    match minutes {
        0..60 => format!("{minutes} min ago"),
        60..1440 => format!("{} h ago", minutes / 60),
        1440..2880 => "1 day ago".to_string(),
        _ => format!("{} days ago", minutes / 1440),
    }
}

fn combo_text(track: &str, car: &str) -> egui::text::LayoutJob {
    let mut text = egui::text::LayoutJob::default();
    for (part, color) in [(track, INK_COLOR), (car, INK_MUTED)] {
        let font = egui::TextFormat::simple(FontId::proportional(14.0), color);
        text.append(part, if text.is_empty() { 0.0 } else { 10.0 }, font);
    }
    text
}

/// The day a Garage 61 lap was driven, `19 Dec`.
fn day(lap: &G61LapSummary) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let mut parts = lap.start_time.get(..10).unwrap_or("").split('-').skip(1);
    let mut next = || parts.next()?.parse::<usize>().ok();
    let month = next().and_then(|m| MONTHS.get(m.wrapping_sub(1)));
    match (month, next()) {
        (Some(month), Some(day)) => format!("{day} {month}"),
        _ => String::new(),
    }
}

/// Your laps with one car and track, by session: a heading that a click folds or unfolds.
fn g61_group(
    ui: &mut egui::Ui,
    laps: &[G61LapSummary],
    unfolded: &mut Option<(i64, i64)>,
    can_set_a: bool,
    click: &mut Option<G61Click>,
) {
    let by_time =
        |a: &&G61LapSummary, b: &&G61LapSummary| a.lap_time_sec.total_cmp(&b.lap_time_sec);
    let Some(best) = laps.iter().min_by(by_time) else {
        return;
    };
    let combo = (best.track_id, best.car_id);
    let open = *unfolded == Some(combo);
    ui.horizontal(|ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if combo.0 > 0 && combo.1 > 0 {
                let button = ui
                    .button("Fastest laps")
                    .on_hover_text("Each driver's fastest lap here, to compare with yours");
                if button.clicked() {
                    *click = Some(G61Click::Others(best.clone()));
                }
            }
            ui.add_space(4.0);
            let time = RichText::new(format_lap_time(Some(best.lap_time_sec)));
            ui.label(time.monospace().strong().color(GAIN_GREEN));
            ui.add_space(4.0);
            ui.label(RichText::new(day(&laps[0])).color(INK_MUTED));
            ui.add_space(4.0);
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.label(RichText::new(if open { "⏷" } else { "⏵" }).color(INK_MUTED));
                let name = egui::Label::new(g61_combo_text(best))
                    .truncate()
                    .selectable(false);
                ui.add(name);
                let row = ui.interact(
                    ui.max_rect(),
                    ui.id().with(("g61_combo", combo)),
                    egui::Sense::click(),
                );
                if row.clicked() {
                    *unfolded = (!open).then_some(combo);
                }
            });
        });
    });
    if !open {
        return;
    }
    let own_buttons = |ui: &mut egui::Ui, lap: &G61LapSummary, click: &mut Option<G61Click>| {
        if ui.button("Open lap").clicked() {
            *click = Some(G61Click::Open(lap.id.clone()));
        }
        if can_set_a && ui.button("Use as lap A").clicked() {
            *click = Some(G61Click::UseAsA(lap.id.clone()));
        }
    };
    // On top as well as in its session, which can be far down the list.
    let note = format!(
        "Fastest, {} {}",
        best.session_name.to_lowercase(),
        day(best)
    );
    g61_lap_row(ui, best, &note, true, |ui| own_buttons(ui, best, click));
    for session in laps.chunk_by(|a, b| a.session == b.session) {
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.add_space(8.0);
            ui.label(RichText::new(session[0].session_name).strong());
            ui.label(RichText::new(day(&session[0])).color(INK_MUTED));
        });
        for lap in session {
            let note = if lap.id == best.id { "fastest" } else { "" };
            g61_lap_row(ui, lap, note, false, |ui| own_buttons(ui, lap, click));
        }
    }
    ui.add_space(8.0);
}

/// Each driver's fastest lap, yours being `mine`, and a way to compare it with a file.
fn g61_rivals(
    ui: &mut egui::Ui,
    mine: &G61LapSummary,
    rivals: &[G61LapSummary],
    kept: &[KeptLap],
    download_dirs: &[PathBuf],
    loaded: bool,
    can_set_a: bool,
    click: &mut Option<G61Click>,
) {
    ui.add(egui::Label::new(g61_combo_text(mine)).truncate());
    ui.add_space(8.0);
    let listed = rivals.iter().chain([mine]).map(|l| (l, None));
    let mut ranking: Vec<(&G61LapSummary, Option<&PathBuf>)> = listed
        .chain(kept.iter().map(|k| (&k.lap, Some(&k.path))))
        .collect();
    ranking.sort_by(|a, b| a.0.lap_time_sec.total_cmp(&b.0.lap_time_sec));
    egui::ScrollArea::vertical()
        .id_salt("g61_rivals")
        .auto_shrink([false, true])
        .max_height((ui.ctx().screen_rect().height() - 360.0).max(90.0))
        .show(ui, |ui| {
            ui.set_max_width(ui.available_width() - SCROLL_BAR);
            for (lap, file) in ranking {
                if lap.id == mine.id {
                    g61_lap_row(ui, lap, "You", true, |_| {});
                    continue;
                }
                let name = match lap.driver_name.as_str() {
                    "" => "Unknown driver",
                    name => name,
                };
                g61_lap_row(ui, lap, name, false, |ui| {
                    if ui.button("Compare").clicked() {
                        *click = Some(G61Click::Compare(match file {
                            Some(path) => Rival::Csv(path.clone()),
                            None => Rival::Listed(lap.clone()),
                        }));
                    }
                    if can_set_a && ui.button("Use as lap A").clicked() {
                        *click = Some(match file {
                            Some(path) => G61Click::UseFileAsA(path.clone()),
                            None => G61Click::UseAsA(lap.id.clone()),
                        });
                    }
                    if let Some(path) = file {
                        if ui.button("Remove").clicked() {
                            *click = Some(G61Click::Remove(path.clone()));
                        }
                    }
                });
            }
        });
    if loaded && rivals.is_empty() && kept.is_empty() {
        ui.label(
            "Garage 61 gives this app only your laps and your teammates', and they have none here.",
        );
    }
    ui.add_space(8.0);
    ui.separator();
    ui.add_space(4.0);
    ui.label(
        "Someone missing? Open this track and car on Garage 61 and download the CSV of their lap. \
         It opens here against yours and stays in this list.",
    );
    if !download_dirs.is_empty() {
        let dirs: Vec<_> = download_dirs.iter().map(|d| d.to_string_lossy()).collect();
        let text = format!("Waiting for it in {}", dirs.join(" and "));
        ui.label(RichText::new(text).color(INK_MUTED));
    }
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        let site = theme::primary_button("Open Garage 61", Vec2::ZERO);
        if ui.add(site).clicked() {
            ui.ctx().open_url(egui::OpenUrl::new_tab(mine.laps_page()));
        }
        if ui.button("Choose a CSV…").clicked() {
            let file = rfd::FileDialog::new().add_filter("Garage 61 CSV", &["csv"]);
            *click = file.pick_file().map(|p| G61Click::Compare(Rival::Csv(p)));
        }
    });
}

/// One lap of a Garage 61 list; `buttons` adds what can be done with it, from the right.
fn g61_lap_row(
    ui: &mut egui::Ui,
    lap: &G61LapSummary,
    note: &str,
    highlight: bool,
    buttons: impl FnOnce(&mut egui::Ui),
) {
    let (fill, color) = match (highlight, note) {
        (true, _) => (GAIN_GREEN.gamma_multiply(0.16), GAIN_GREEN),
        (false, "fastest") => (Color32::TRANSPARENT, GAIN_GREEN),
        _ => (Color32::TRANSPARENT, INK_COLOR),
    };
    let frame = egui::Frame::new()
        .fill(fill)
        .corner_radius(4)
        .inner_margin(egui::Margin::symmetric(8, if highlight { 4 } else { 0 }));
    frame.show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                buttons(ui);
                ui.add_space(12.0);
                ui.label(RichText::new(lap_conditions(lap)).color(INK_MUTED));
                ui.add_space(12.0);
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    let time = RichText::new(format_lap_time(Some(lap.lap_time_sec)))
                        .monospace()
                        .color(color);
                    ui.label(if highlight {
                        time.size(16.0).strong()
                    } else {
                        time
                    });
                    ui.add_space(8.0);
                    ui.add(egui::Label::new(RichText::new(note).color(color)).truncate());
                });
            });
        });
    });
}

/// What B did differently from A in a corner.
fn corner_facts(c: &CornerCompare) -> Vec<(&'static str, String, Color32)> {
    let shift = |m: f64| match m.round() {
        // One chart point is 3-7 m on most tracks; less than that isn't a difference.
        m if m.abs() < 5.0 => "same point".to_string(),
        m if m > 0.0 => format!("{m:.0} m later"),
        m => format!("{:.0} m earlier", -m),
    };
    let mut facts = Vec::new();
    facts.extend(c.brake_m.map(|m| ("Braking", shift(m), INK_COLOR)));
    facts.extend(c.release_m.map(|m| ("Off the brake", shift(m), INK_COLOR)));
    facts.extend(
        c.throttle_m
            .map(|m| ("Back on throttle", shift(m), INK_COLOR)),
    );
    for (what, kph) in [
        ("Slowest point", c.min_speed_kph),
        ("Exit speed", c.exit_speed_kph),
    ] {
        let (text, color) = match kph {
            v if v.abs() < 0.5 => ("same".to_string(), INK_COLOR),
            v if v > 0.0 => (format!("{v:.1} km/h faster"), GAIN_GREEN),
            v => (format!("{:.1} km/h slower", -v), COMP_ORANGE),
        };
        facts.push((what, text, color));
    }
    if let Some(wider) = c.wider_m {
        let parts: Vec<String> = std::iter::zip(wider, ["entry", "apex", "exit"])
            .filter(|(m, _)| m.abs() >= 0.3)
            .map(|(m, at)| {
                let way = if m > 0.0 { "wider" } else { "tighter" };
                format!("{:.1} m {way} at {at}", m.abs())
            })
            .collect();
        let text = if parts.is_empty() {
            "same".to_string()
        } else {
            parts.join(", ")
        };
        facts.push(("Line", text, INK_COLOR));
    }
    // 0 is neutral, or a file without gears.
    if c.gear.0 != c.gear.1 && c.gear.0 != 0 && c.gear.1 != 0 {
        facts.push(("Gear", format!("A {}, B {}", c.gear.0, c.gear.1), INK_COLOR));
    }
    if let Some((a, b)) = c.abs_sec.filter(|(a, b)| a.max(*b) >= 0.05) {
        // Same colour as the ABS parts of the brake trace.
        facts.push(("ABS on", format!("A {a:.1} s, B {b:.1} s"), ABS_AMBER));
    }
    facts
}

const NO_BALANCE: &str =
    "Needs a measured yaw rate, lateral g and enough cornering in the recording";

fn has_balance(lap: Option<&ResampledLap>) -> bool {
    lap.is_some_and(|l| l.balance_deg.is_some())
}

fn lap_label_text(analysis: &DebriefAnalysis, lap_num: i32) -> String {
    let tag = if lap_num == G61_LAP {
        match analysis.picked_label.as_deref() {
            // Named by `lap_label_text` in the debrief of an earlier recording.
            Some(own) if own.starts_with("Lap ") => "Earlier lap",
            Some(file) if file.starts_with("Garage 61 - ") => driver_of(file),
            Some(_) => "Picked lap",
            None => "Garage 61",
        }
        .to_string()
    } else {
        format!("Lap {}", lap_num)
    };
    if let Some(l) = analysis.laps.iter().find(|l| l.lap_number == lap_num) {
        let suffix: String = l
            .exclude_reasons
            .iter()
            .enumerate()
            .filter(|(i, r)| *i == 0 || **r == LapExcludeReason::Caution)
            .map(|(_, r)| format!(" [{}]", r.badge()))
            .collect();
        format!(
            "{}  {}{}",
            tag,
            format_lap_time(Some(l.lap_time_sec)),
            suffix
        )
    } else {
        tag
    }
}

/// Track temperature (°C) and fuel (L) that Garage 61 lists for a lap.
type Conditions = (Option<f64>, Option<f64>);

fn listed_conditions(lap: &G61LapSummary) -> Conditions {
    (lap.track_temp_c, lap.fuel_liters)
}

/// One Garage 61 lap as a session. The CSV itself has no track, car or conditions.
fn g61_session(
    lap_id: &str,
    csv: String,
    listed: Option<&G61LapSummary>,
) -> Result<LoadedSession, String> {
    let byte_len = csv.len() as u64;
    let mut analysis = analyze_g61_csv_laps(&[(lap_id.to_string(), csv)], 5000.0)?;
    if let Some(l) = listed {
        for lap in &mut analysis.laps {
            set_conditions(lap, listed_conditions(l));
        }
    }
    Ok(g61_loaded(analysis, lap_id, byte_len, listed))
}

fn g61_loaded(
    mut analysis: DebriefAnalysis,
    lap_id: &str,
    byte_len: u64,
    listed: Option<&G61LapSummary>,
) -> LoadedSession {
    if let Some(l) = listed {
        let track = format!("{} {}", l.track_name, l.track_variant);
        analysis.meta.track_name = track.trim().to_string();
        analysis.meta.car_name = l.car_name.clone();
    }
    LoadedSession {
        analysis,
        file_name: format!("g61_{lap_id}.csv"),
        byte_len,
        sessions: Vec::new(),
        session_idx: 0,
        g61_other_car: false,
        g61_track: listed.and_then(|l| l.iracing_track),
    }
}

/// Your other laps of the session `mine` is from, at most nine and the closest to it.
fn session_laps(mine: &G61LapSummary, laps: &[G61LapSummary]) -> Vec<G61LapSummary> {
    let combo = |l: &G61LapSummary| (l.track_id, l.car_id);
    let mut others: Vec<_> = laps
        .iter()
        .filter(|l| combo(l) == combo(mine) && l.session == mine.session)
        .filter(|l| l.lap_number != mine.lap_number && l.clean && l.can_view_telemetry)
        .cloned()
        .collect();
    others.sort_by_key(|l| (l.lap_number - mine.lap_number).abs());
    others.truncate(9);
    others
}

/// Your Garage 61 lap as B with another driver's as A. `laps` has yours and others of its
/// session, which show where you usually lose time.
fn compare_session(
    mine: &G61LapSummary,
    mut laps: Vec<(G61LapSummary, String)>,
    rival_csv: &str,
    rival_conditions: Conditions,
) -> Result<LoadedSession, String> {
    laps.sort_by_key(|(l, _)| l.lap_number);
    let csvs: Vec<(i32, &str)> = laps
        .iter()
        .map(|(l, csv)| (l.lap_number as i32, csv.as_str()))
        .collect();
    let mut analysis = analyze_g61_stint(&csvs, 5000.0)?;
    for lap in &mut analysis.laps {
        if let Some((l, _)) = laps
            .iter()
            .find(|(l, _)| l.lap_number as i32 == lap.lap_number)
        {
            set_conditions(lap, listed_conditions(l));
        }
    }
    analysis.default_comp_lap = Some(mine.lap_number as i32);
    import_g61_lap(&mut analysis, rival_csv, rival_conditions)?;
    let byte_len = laps.iter().map(|(_, csv)| csv.len() as u64).sum();
    Ok(g61_loaded(analysis, &mine.id, byte_len, Some(mine)))
}

/// Keeps a file that was compared, so it only has to be downloaded once.
fn keep_lap(dir: &std::path::Path, path: &std::path::Path, csv: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let same = |f: std::fs::DirEntry| std::fs::read(f.path()).is_ok_and(|c| c == csv.as_bytes());
    if std::fs::read_dir(dir)?.flatten().any(same) {
        return Ok(());
    }
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let mut to = dir.join(format!("{stem}.csv"));
    let mut n = 2;
    while to.exists() {
        to = dir.join(format!("{stem} {n}.csv"));
        n += 1;
    }
    std::fs::write(to, csv)
}

/// Garage 61 names files "Garage 61 - driver - car - track - time - ID".
fn driver_of(file_stem: &str) -> &str {
    let named = file_stem.strip_prefix("Garage 61 - ");
    named.map_or(file_stem, |rest| rest.split(" - ").next().unwrap_or(rest))
}

/// The files kept for the car and track of `mine`.
fn kept_laps(dir: &std::path::Path, mine: &G61LapSummary) -> Vec<KeptLap> {
    let files = std::fs::read_dir(dir).into_iter().flatten().flatten();
    let kept = files.filter_map(|f| {
        let path = f.path();
        let name = path.file_stem()?.to_string_lossy().into_owned();
        let csv = std::fs::read_to_string(&path).ok()?;
        let read = g61_session(&name, csv, None).ok()?;
        let lap = G61LapSummary {
            id: path.to_string_lossy().into_owned(),
            lap_time_sec: read.analysis.laps.first()?.lap_time_sec,
            driver_name: driver_of(&name).to_string(),
            track_temp_c: None,
            fuel_liters: None,
            ..mine.clone()
        };
        Some(KeptLap { path, lap })
    });
    kept.collect()
}

/// Adds a Garage 61 lap as the reference of a session.
fn import_g61_lap(
    analysis: &mut DebriefAnalysis,
    csv: &str,
    conditions: Conditions,
) -> Result<i32, String> {
    let n = overlay_g61_reference_lap(analysis, csv)?;
    for l in analysis.laps.iter_mut().filter(|l| l.lap_number == n) {
        set_conditions(l, conditions);
    }
    Ok(n)
}

fn set_conditions(lap: &mut LapSummary, (track_temp, fuel): Conditions) {
    lap.track_temp_c = track_temp.map(|v| v as f32);
    lap.fuel_start_liters = fuel.filter(|f| *f > 0.0).map(|v| v as f32);
}

/// "28 °C  12 L": track temperature and fuel of a Garage 61 lap, as far as known.
fn lap_conditions(lap: &G61LapSummary) -> String {
    [
        (lap.track_temp_c, "°C"),
        (lap.fuel_liters.filter(|f| *f > 0.0), "L"),
    ]
    .into_iter()
    .filter_map(|(v, unit)| Some(format!("{:.0} {unit}", v?)))
    .collect::<Vec<_>>()
    .join("  ")
}

/// "Lap 7 · T3 · +0.60s · FL locked 0.97s". Braking often starts before the corner's
/// window, so a lockup outside all of them belongs to the next corner.
pub(super) fn lockup_text(l: &Lockup, segments: &[CornerSegment]) -> String {
    let pct = f64::from(l.pct);
    let corner = segments
        .iter()
        .filter(|s| s.end_pct >= pct)
        .min_by(|a, b| a.end_pct.total_cmp(&b.end_pct))
        .or_else(|| segments.iter().min_by_key(|s| s.index))
        .map_or("?", |s| s.label.as_str());
    format!(
        "Lap {} · {corner} · {} · {} locked {:.2}s",
        l.lap_number,
        format_delta(Some(l.loss_sec), 2),
        l.wheels,
        l.lock_sec
    )
}

fn badge_box(ui: &mut egui::Ui, label: &str, bg: Color32) {
    egui::Frame::new()
        .fill(bg)
        .corner_radius(CornerRadius::same(4))
        .inner_margin(egui::Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.label(
                RichText::new(label)
                    .monospace()
                    .strong()
                    .size(11.5)
                    .color(BG_COLOR),
            );
        });
}

fn panel_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(SURFACE_COLOR)
        .stroke(Stroke::new(1.0, BORDER_COLOR))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(egui::Margin::same(11))
}

const COASTING: Color32 = Color32::from_rgb(0x56, 0x62, 0x6F);

fn rpm_color(norm: f32) -> Color32 {
    Color32::from_rgb(
        (60.0 + norm * 195.0) as u8,
        (180.0 - norm * 90.0) as u8,
        110,
    )
}

fn yaw_color(norm: f32) -> Color32 {
    Color32::from_rgb(
        (70.0 + norm * 185.0) as u8,
        (120.0 + norm * 30.0) as u8,
        (220.0 - norm * 140.0) as u8,
    )
}

impl TrackTraceMode {
    const ALL: [Self; 4] = [Self::Pedals, Self::Balance, Self::Rpm, Self::YawRate];

    fn name(self) -> &'static str {
        match self {
            Self::Pedals => "Pedals",
            Self::Balance => "Balance",
            Self::Rpm => "RPM",
            Self::YawRate => "Yaw rate",
        }
    }

    fn legend(self) -> [(Color32, &'static str); 2] {
        match self {
            Self::Pedals => [(GAIN_GREEN, "Throttle"), (BRAKE_RED, "Brake")],
            Self::Balance => [(COMP_ORANGE, "Oversteer"), (REF_BLUE, "Understeer")],
            Self::Rpm => [(rpm_color(0.0), "Low"), (rpm_color(1.0), "High")],
            Self::YawRate => [(yaw_color(0.0), "Low"), (yaw_color(1.0), "High")],
        }
    }

    fn color(self, l: &ResampledLap, bin: usize, notable_balance: f32) -> Color32 {
        match self {
            Self::Pedals if l.brake_pct[bin] > 8.0 => BRAKE_RED,
            Self::Pedals => {
                let throttle = (l.throttle_pct[bin] / 100.0).clamp(0.0, 1.0);
                COASTING.lerp_to_gamma(GAIN_GREEN, throttle)
            }
            Self::Balance => match l.balance_deg.as_ref().map_or(0.0, |v| v[bin]) {
                b if b > notable_balance => COMP_ORANGE,
                b if b < -notable_balance => REF_BLUE,
                _ => COASTING,
            },
            Self::Rpm => rpm_color(((l.rpm[bin] - 4000.0) / 4500.0).clamp(0.0, 1.0)),
            Self::YawRate => yaw_color((l.yaw_rate_deg_s[bin].abs() / 30.0).clamp(0.0, 1.0)),
        }
    }
}

/// Returns the index of the corner that was clicked.
#[allow(clippy::too_many_arguments)]
fn draw_telemetry_track_map(
    ui: &mut egui::Ui,
    size: Vec2,
    outline: &[TrackPoint2D],
    lap: &ResampledLap,
    mode: TrackTraceMode,
    notable_balance: f32,
    segments: &[CornerSegment],
    shown: Option<&CornerSegment>,
    cursor_pct: Option<f64>,
) -> Option<usize> {
    let (rect, map) = ui.allocate_exact_size(size, egui::Sense::hover());
    if outline.len() < 2 {
        return None;
    }
    let painter = ui.painter_at(rect);
    // The outline fills the panel, with room for the turn names around it.
    let mut bounds = egui::Rect::NOTHING;
    for p in outline {
        bounds.extend_with(egui::pos2(p.x, p.y));
    }
    let room = rect.shrink2(Vec2::new(30.0, 24.0));
    let scale =
        (room.width() / bounds.width().max(1e-3)).min(room.height() / bounds.height().max(1e-3));
    let to_pos =
        |p: &TrackPoint2D| rect.center() + (egui::pos2(p.x, p.y) - bounds.center()) * scale;
    let points: Vec<egui::Pos2> = outline.iter().map(to_pos).collect();

    // Only the corners can be clicked, not the space between them.
    let pointed = map.hover_pos().and_then(|at| {
        let (p, pos) = std::iter::zip(outline, &points)
            .min_by(|a, b| a.1.distance_sq(at).total_cmp(&b.1.distance_sq(at)))?;
        let inside = |s: &CornerSegment| (s.start_pct..=s.end_pct).contains(&p.pct);
        let i = segments.iter().position(inside)?;
        (pos.distance(at) < 14.0).then_some(i)
    });
    let clicked = pointed.filter(|_| {
        ui.interact(rect, map.id.with("corner"), egui::Sense::click())
            .clicked()
    });

    if let Some(seg) = shown {
        let part: Vec<egui::Pos2> = std::iter::zip(outline, &points)
            .filter(|(p, _)| p.pct >= seg.start_pct && p.pct <= seg.end_pct)
            .map(|(_, pos)| *pos)
            .collect();
        painter.add(egui::Shape::line(part, Stroke::new(10.0, INK_COLOR)));
    }
    for (p, pos) in std::iter::zip(outline, points.windows(2)) {
        let bin = (p.pct.clamp(0.0, 1.0) * (lap.bins - 1) as f64).round() as usize;
        let color = mode.color(lap, bin, notable_balance);
        painter.line_segment([pos[0], pos[1]], Stroke::new(4.5, color));
    }

    // Turn names beside the track, on the side with more room.
    let nearest = |pct: f64| {
        (0..outline.len())
            .min_by(|a, b| {
                let d = |i: usize| (outline[i].pct - pct).abs();
                d(*a).total_cmp(&d(*b))
            })
            .unwrap_or(0)
    };
    let mut taken: Vec<egui::Rect> = Vec::new();
    let others = segments
        .iter()
        .filter(|s| shown.is_none_or(|shown| shown.id != s.id));
    for seg in shown.into_iter().chain(others) {
        let i = nearest(seg.apex_pct);
        let along = points[(i + 2).min(points.len() - 1)] - points[i.saturating_sub(2)];
        let across = along.normalized().rot90();
        let bright = shown.is_some_and(|s| s.id == seg.id)
            || pointed.is_some_and(|i| segments[i].id == seg.id);
        let color = if bright { INK_COLOR } else { INK_MUTED };
        let text = painter.layout_no_wrap(seg.label.clone(), FontId::proportional(11.5), color);
        // Far enough that the name's box clears the track, whichever way it runs.
        let half = text.size() * 0.5;
        let reach = half.x * across.x.abs() + half.y * across.y.abs();
        let clear = |p: egui::Pos2| {
            let near = points.iter().map(|q| q.distance_sq(p));
            near.fold(f32::INFINITY, f32::min)
        };
        let slanted = |by: f32| egui::emath::Rot2::from_angle(by) * across;
        let mut sides = [0.0, 0.7, -0.7].map(|by| [slanted(by), -slanted(by)]);
        let sides = sides.as_flattened_mut();
        sides.sort_by(|a, b| {
            let room = |side: &Vec2| clear(points[i] + *side * (reach + 8.0));
            room(b).total_cmp(&room(a))
        });
        // As near as it fits without covering the track or another name.
        let free = sides
            .iter()
            .flat_map(|side| [8.0, 14.0, 20.0, 26.0].map(|gap| points[i] + *side * (reach + gap)))
            .map(|at| egui::Rect::from_center_size(at, text.size()))
            .find(|label| {
                rect.contains_rect(*label)
                    && !points.iter().any(|p| label.expand(4.0).contains(*p))
                    && !taken.iter().any(|r| r.intersects(*label))
            });
        if let Some(label) = free {
            painter.galley(label.min, text, color);
            taken.push(label);
        }
    }

    if let Some(pct) = cursor_pct {
        let pos = points[nearest(pct)];
        painter.circle(pos, 5.5, COMP_ORANGE, Stroke::new(1.6, INK_COLOR));
    }
    clicked
}
