use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::thread;

use eframe::egui::{self, Color32, CornerRadius, FontId, RichText, Stroke, Vec2};
use egui_plot::{HLine, Line, Plot, PlotBounds, PlotPoint, PlotPoints, Points, Polygon};

use crate::debrief::garage61::{
    analyze_g61_csv_laps, extract_lap_id, fetch_g61_lap_csv, g61_client_id, lap_is_from_car,
    list_g61_fast_laps, list_g61_laps, overlay_g61_reference_lap, parse_g61_csv_files,
    run_g61_oauth_pkce, G61LapSummary,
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
use crate::debrief::watcher::IbtFolderWatcher;
use crate::engine::{load_turns, save_turns};

pub(crate) const BG_COLOR: Color32 = Color32::from_rgb(0x0D, 0x10, 0x13);
pub(crate) const SURFACE_COLOR: Color32 = Color32::from_rgb(0x14, 0x19, 0x1E);
const SUBTLE_COLOR: Color32 = Color32::from_rgb(0x1B, 0x21, 0x27);
pub(crate) const BORDER_COLOR: Color32 = Color32::from_rgb(0x28, 0x31, 0x3A);
pub(crate) const INK_COLOR: Color32 = Color32::from_rgb(0xEB, 0xF0, 0xF4);
pub(crate) const INK_MUTED: Color32 = Color32::from_rgb(0x8E, 0x99, 0xA4);
pub(crate) const REF_BLUE: Color32 = Color32::from_rgb(0x4E, 0x8B, 0xFF);
pub(crate) const COMP_ORANGE: Color32 = Color32::from_rgb(0xFF, 0x7A, 0x3D);
pub(crate) const GAIN_GREEN: Color32 = Color32::from_rgb(0x2B, 0xD4, 0x94);
pub(crate) const BRAKE_RED: Color32 = Color32::from_rgb(0xF0, 0x4E, 0x5A);
const ABS_AMBER: Color32 = Color32::from_rgb(0xFF, 0xC8, 0x3D);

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
}

enum LoadResult {
    Ok(LoadedSession),
    OverlayG61Csv {
        label: String,
        csv: String,
        conditions: Conditions,
        other_car: bool,
    },
    G61OAuthToken(String),
    G61LapList(Vec<G61LapSummary>),
    G61FastLaps(Vec<G61LapSummary>),
    Err(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SortMode {
    BiggestLoss,
    TrackOrder,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TrackTraceMode {
    Pedals,
    Balance,
    Rpm,
    YawRate,
}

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

impl Default for ChartSelection {
    fn default() -> Self {
        Self {
            speed: false,
            pedals: true,
            pedals_combined: true,
            steering: true,
            steer_force: true,
            gear: false,
            balance: false,
            yaw_rate: false,
            lat_g: false,
            rotation: false,
            line: false,
            gap: false,
        }
    }
}

pub struct StintDebriefApp {
    session: Option<LoadedSession>,
    loading: bool,
    error: Option<String>,
    pending_rx: Option<Receiver<LoadResult>>,
    watcher: Option<IbtFolderWatcher>,

    ref_lap: Option<i32>,  // Lap A
    comp_lap: Option<i32>, // Lap B
    cached_segments: Vec<CornerSegment>,
    cached_envelope: Option<StintEnvelope>,
    cached_theo_best: Option<f64>,

    active_segment_id: Option<String>,
    pending_x_bounds: Option<[f64; 2]>,
    show_envelope: bool,
    sort_mode: SortMode,
    track_trace: TrackTraceMode,
    charts: ChartSelection,

    cursor_meters: Option<f64>,
    playing: bool,
    playback_speed: f32,
    race_minutes: u32,

    show_g61_panel: bool,
    g61_lap_input: String,
    g61_token: String,
    /// The token last taken from the settings file.
    settings_token: String,
    g61_laps: Vec<G61LapSummary>,
    g61_fast_laps: Vec<G61LapSummary>,

    /// Where the coach looks for a lap picked for the overlay (unset: no overlay section).
    overlay_cache: Option<PathBuf>,
    /// Label of the lap picked for this session's car and track.
    overlay_choice: Option<String>,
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
        apply_pitwall_theme(ctx);

        let watcher = IbtFolderWatcher::default_iracing_telemetry_dir()
            .and_then(|dir| IbtFolderWatcher::start(dir, ctx.clone()).ok());

        Self {
            session: None,
            loading: false,
            error: None,
            pending_rx: None,
            watcher,
            ref_lap: None,
            comp_lap: None,
            cached_segments: Vec::new(),
            cached_envelope: None,
            cached_theo_best: None,
            active_segment_id: None,
            pending_x_bounds: None,
            show_envelope: true,
            sort_mode: SortMode::BiggestLoss,
            track_trace: TrackTraceMode::Pedals,
            charts: ChartSelection::default(),
            cursor_meters: None,
            playing: false,
            playback_speed: 1.0,
            race_minutes: 45,
            show_g61_panel: false,
            g61_lap_input: String::new(),
            g61_token: std::env::var("GARAGE61_TOKEN").unwrap_or_default(),
            settings_token: String::new(),
            g61_laps: Vec::new(),
            g61_fast_laps: Vec::new(),
            overlay_cache: None,
            overlay_choice: None,
            overlay_error: None,
            overlay_changed: false,
        }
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
        });
    }

    fn throttle_color(&self) -> Color32 {
        GAIN_GREEN
    }

    fn brake_color(&self) -> Color32 {
        BRAKE_RED
    }

    fn spawn_load_file(&mut self, path: PathBuf, ctx: egui::Context) {
        self.loading = true;
        self.error = None;
        let (tx, rx) = mpsc::channel();
        self.pending_rx = Some(rx);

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
                    }),
                    Err(msg) => LoadResult::Err(msg),
                }
            } else {
                match parse_ibt_file(&path) {
                    Ok((parsed, byte_len)) => {
                        let sessions = analyze_sessions(&parsed);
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
                        })
                    }
                    Err(msg) => LoadResult::Err(msg),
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
                    }),
                    Err(msg) => LoadResult::Err(msg),
                }
            };
            let _ = tx.send(res);
            ctx.request_repaint();
        });
    }

    fn spawn_fetch_g61_api(
        &mut self,
        lap_override: Option<String>,
        overlay: bool,
        ctx: egui::Context,
    ) {
        let lap_input = lap_override.unwrap_or_else(|| self.g61_lap_input.clone());
        let token = self.g61_token.clone();
        // The CSV itself has neither.
        let lap_id = extract_lap_id(&lap_input).ok();
        let listed = self
            .g61_laps
            .iter()
            .chain(&self.g61_fast_laps)
            .find(|l| Some(&l.id) == lap_id.as_ref());
        let conditions = listed.map_or((None, None), |l| (l.track_temp_c, l.fuel_liters));
        let g61_car = listed.map(|l| l.car_id).filter(|id| *id > 0);
        let combo = self.session.as_ref().and_then(|s| s.analysis.meta.combo);
        self.loading = true;
        self.error = None;
        let (tx, rx) = mpsc::channel();
        self.pending_rx = Some(rx);

        thread::spawn(move || {
            let res = match fetch_g61_lap_csv(&lap_input, &token) {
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
                        let byte_len = csv.len() as u64;
                        match analyze_g61_csv_laps(&[(lap_id.clone(), csv)], 5000.0) {
                            Ok(mut analysis) => {
                                for l in &mut analysis.laps {
                                    set_conditions(l, conditions);
                                }
                                LoadResult::Ok(LoadedSession {
                                    analysis,
                                    file_name: format!("g61_{}.csv", lap_id),
                                    byte_len,
                                    sessions: Vec::new(),
                                    session_idx: 0,
                                    g61_other_car: false,
                                })
                            }
                            Err(msg) => LoadResult::Err(msg),
                        }
                    }
                }
                Err(msg) => LoadResult::Err(msg),
            };
            let _ = tx.send(res);
            ctx.request_repaint();
        });
    }

    fn spawn_g61_oauth_login(&mut self, ctx: egui::Context) {
        let cid = g61_client_id();
        self.loading = true;
        self.error = None;
        let (tx, rx) = mpsc::channel();
        self.pending_rx = Some(rx);

        thread::spawn(move || {
            let res = match run_g61_oauth_pkce(&cid) {
                Ok(token) => LoadResult::G61OAuthToken(token),
                Err(msg) => LoadResult::Err(msg),
            };
            let _ = tx.send(res);
            ctx.request_repaint();
        });
    }

    fn spawn_list_g61_laps(&mut self, ctx: egui::Context) {
        let token = self.g61_token.clone();
        self.loading = true;
        self.error = None;
        let (tx, rx) = mpsc::channel();
        self.pending_rx = Some(rx);

        thread::spawn(move || {
            let res = match list_g61_laps(&token, 15) {
                Ok(laps) => LoadResult::G61LapList(laps),
                Err(msg) => LoadResult::Err(msg),
            };
            let _ = tx.send(res);
            ctx.request_repaint();
        });
    }

    fn spawn_list_g61_fast_laps(&mut self, track_id: i64, car_id: i64, ctx: egui::Context) {
        let token = self.g61_token.clone();
        self.loading = true;
        self.error = None;
        let (tx, rx) = mpsc::channel();
        self.pending_rx = Some(rx);

        thread::spawn(move || {
            let res = match list_g61_fast_laps(&token, track_id, car_id, 15) {
                Ok(laps) if laps.is_empty() => LoadResult::Err(
                    "Garage 61 has no laps with visible telemetry for this car and track."
                        .to_string(),
                ),
                Ok(laps) => LoadResult::G61FastLaps(laps),
                Err(msg) => LoadResult::Err(msg),
            };
            let _ = tx.send(res);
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
        self.pending_x_bounds = Some([0.0, loaded.analysis.meta.track_length_meters]);
        self.cursor_meters = Some(loaded.analysis.meta.track_length_meters * 0.055);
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
        let combo = self.session.as_ref()?.analysis.meta.combo?;
        Some((self.overlay_cache.as_deref()?, combo))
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
        self.cached_segments = segs;
        self.cached_envelope = env;
        self.cached_theo_best = theo;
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
                match result {
                    LoadResult::Ok(loaded) => self.apply_loaded(loaded),
                    LoadResult::OverlayG61Csv {
                        label,
                        csv,
                        conditions,
                        other_car,
                    } => {
                        if let Some(ref mut session) = self.session {
                            let import = |analysis: &mut DebriefAnalysis| {
                                let ref_num = overlay_g61_reference_lap(analysis, &csv)?;
                                for l in &mut analysis.laps {
                                    if l.lap_number == ref_num {
                                        set_conditions(l, conditions);
                                    }
                                }
                                Ok::<i32, String>(ref_num)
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
                                    self.cached_segments = session.analysis.segments.clone();
                                    self.cached_envelope = session.analysis.envelope.clone();
                                    self.cached_theo_best = session.analysis.theoretical_best_sec;
                                    self.show_g61_panel = false;
                                }
                                Err(msg) => {
                                    self.error = Some(format!("{} overlay failed: {}", label, msg));
                                }
                            }
                        }
                    }
                    LoadResult::G61OAuthToken(token) => {
                        self.g61_token = token;
                        self.spawn_list_g61_laps(ctx.clone());
                    }
                    LoadResult::G61LapList(laps) => {
                        self.g61_laps = laps;
                    }
                    LoadResult::G61FastLaps(laps) => {
                        self.g61_fast_laps = laps;
                    }
                    LoadResult::Err(msg) => self.error = Some(msg),
                }
            }
        }

        if !self.loading {
            if let Some(ref watcher) = self.watcher {
                if let Some(path) = watcher.try_recv_ready() {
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
        self.render_ui_with(ctx, &mut |_| {});
    }

    /// Uses the Garage 61 token from the settings, unless `GARAGE61_TOKEN`, a login or the
    /// token field gave another one.
    pub fn set_settings_token(&mut self, token: &str) {
        let token = token.trim();
        if self.g61_token.trim().is_empty() || self.g61_token == self.settings_token {
            self.g61_token = token.to_string();
        }
        self.settings_token = token.to_string();
    }

    /// Stops lap playback (it repaints every frame while running).
    pub fn pause_playback(&mut self) {
        self.playing = false;
    }

    /// Renders the debrief; `app_bar` draws app-level controls at the right end of the top bar.
    pub fn render_ui_with(&mut self, ctx: &egui::Context, app_bar: &mut dyn FnMut(&mut egui::Ui)) {
        self.poll_background(ctx);
        self.advance_playback(ctx);

        // Spacebar toggles playback when not typing in an input
        if self.session.is_some()
            && !ctx.wants_keyboard_input()
            && ctx.input(|i| i.key_pressed(egui::Key::Space))
        {
            self.playing = !self.playing;
        }

        // Drag-and-drop .ibt or Garage 61 .csv
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect()
        });
        if let Some(path) = dropped.into_iter().next() {
            self.spawn_load_file(path, ctx.clone());
        }

        // Top bar
        egui::TopBottomPanel::top("topbar")
            .frame(
                egui::Frame::new()
                    .fill(SURFACE_COLOR)
                    .inner_margin(egui::Margin::symmetric(16, 10))
                    .stroke(Stroke::new(1.0, BORDER_COLOR)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("iRacing Coach")
                            .font(FontId::proportional(17.0))
                            .strong()
                            .color(INK_COLOR),
                    );

                    let mut switch_session: Option<usize> = None;
                    let mut file_label: Option<String> = None;
                    if let Some(ref session) = self.session {
                        ui.separator();
                        if session.sessions.len() > 1 {
                            for (i, a) in session.sessions.iter().enumerate() {
                                if ui
                                    .selectable_label(
                                        i == session.session_idx,
                                        format!("{} · {}", a.meta.session_type, a.clean_lap_count),
                                    )
                                    .on_hover_text(format!(
                                        "{} laps, {} clean",
                                        a.laps.len(),
                                        a.clean_lap_count
                                    ))
                                    .clicked()
                                {
                                    switch_session = Some(i);
                                }
                            }
                            ui.separator();
                        }
                        ui.label(
                            RichText::new(&session.analysis.meta.track_name)
                                .strong()
                                .color(INK_COLOR),
                        );
                        ui.label(RichText::new("/").color(BORDER_COLOR));
                        ui.label(RichText::new(&session.analysis.meta.car_name).color(INK_MUTED));
                        file_label = Some(format!(
                            "{} ({})",
                            session.file_name,
                            format_bytes(session.byte_len)
                        ));
                    }
                    if let Some(i) = switch_session {
                        self.switch_session(i);
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        app_bar(ui);
                        if ui
                            .add_enabled(!self.loading, egui::Button::new("Load sample"))
                            .clicked()
                        {
                            self.spawn_load_sample(ctx.clone());
                        }

                        let watch_label = if self.watcher.is_some() {
                            "Watching folder"
                        } else {
                            "Watch folder"
                        };
                        if ui.button(watch_label).clicked() {
                            if self.watcher.is_some() {
                                self.watcher = None;
                            } else if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                                match IbtFolderWatcher::start(dir, ctx.clone()) {
                                    Ok(w) => self.watcher = Some(w),
                                    Err(e) => self.error = Some(e),
                                }
                            }
                        }

                        if ui
                            .add_enabled(!self.loading, egui::Button::new("Garage 61"))
                            .clicked()
                        {
                            self.show_g61_panel = !self.show_g61_panel;
                        }

                        if ui
                            .add_enabled(!self.loading, egui::Button::new("Open .ibt / .csv"))
                            .clicked()
                        {
                            if let Some(path) = rfd::FileDialog::new()
                                .add_filter("Telemetry (.ibt, Garage 61 .csv)", &["ibt", "csv"])
                                .pick_file()
                            {
                                self.spawn_load_file(path, ctx.clone());
                            }
                        }
                        // The file name gets the room that is left.
                        if let Some(text) = file_label {
                            ui.with_layout(
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    let text =
                                        RichText::new(text).monospace().size(11.5).color(INK_MUTED);
                                    ui.add(egui::Label::new(text).truncate());
                                },
                            );
                        }
                    });
                });
            });

        // Garage 61 slide-down panel
        if self.show_g61_panel {
            egui::TopBottomPanel::top("g61_panel")
                .frame(
                    egui::Frame::new()
                        .fill(SUBTLE_COLOR)
                        .inner_margin(egui::Margin::symmetric(16, 10))
                        .stroke(Stroke::new(1.0, BORDER_COLOR)),
                )
                .show(ctx, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("Garage 61").strong().color(INK_COLOR));
                        if ui
                            .add_enabled(!self.loading, egui::Button::new("Sign in with Garage 61"))
                            .clicked()
                        {
                            self.spawn_g61_oauth_login(ctx.clone());
                        }
                        if ui
                            .add_enabled(
                                !self.loading && !self.g61_token.trim().is_empty(),
                                egui::Button::new("My recent laps"),
                            )
                            .clicked()
                        {
                            self.spawn_list_g61_laps(ctx.clone());
                        }
                        ui.separator();
                        ui.add(
                            egui::TextEdit::singleline(&mut self.g61_lap_input)
                                .hint_text("Lap ID or https://garage61.net/.../laps/<id>")
                                .desired_width(240.0),
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut self.g61_token)
                                .password(true)
                                .hint_text("Token (OAuth or PAT)")
                                .desired_width(160.0),
                        );
                        if ui
                            .add_enabled(!self.loading, egui::Button::new("Fetch API"))
                            .clicked()
                        {
                            self.spawn_fetch_g61_api(None, false, ctx.clone());
                        }
                        if self.session.is_some()
                            && ui
                                .add_enabled(!self.loading, egui::Button::new("Overlay as Ref A"))
                                .clicked()
                        {
                            self.spawn_fetch_g61_api(None, true, ctx.clone());
                        }
                        ui.separator();
                        if ui
                            .add_enabled(!self.loading, egui::Button::new("Import CSV(s)"))
                            .clicked()
                        {
                            if let Some(paths) = rfd::FileDialog::new()
                                .add_filter("Garage 61 CSV", &["csv"])
                                .pick_files()
                            {
                                self.spawn_load_g61_csv_files(paths, false, ctx.clone());
                            }
                        }
                        if self.session.is_some()
                            && ui
                                .add_enabled(!self.loading, egui::Button::new("Overlay CSV Ref"))
                                .clicked()
                        {
                            if let Some(path) = rfd::FileDialog::new()
                                .add_filter("Garage 61 CSV", &["csv"])
                                .pick_file()
                            {
                                self.spawn_load_g61_csv_files(vec![path], true, ctx.clone());
                            }
                        }
                    });

                    if !self.g61_laps.is_empty() {
                        ui.add_space(6.0);
                        let mut open_id: Option<String> = None;
                        let mut overlay_id: Option<String> = None;
                        let mut fast_combo: Option<(i64, i64)> = None;
                        egui::ScrollArea::vertical()
                            .id_salt("g61_my_laps")
                            .max_height(130.0)
                            .show(ui, |ui| {
                                for lap in &self.g61_laps {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(format_lap_time(Some(lap.lap_time_sec)))
                                                .monospace()
                                                .strong()
                                                .color(if lap.clean { GAIN_GREEN } else { INK_MUTED }),
                                        );
                                        ui.label(RichText::new(&lap.track_name).color(INK_COLOR));
                                        if !lap.track_variant.is_empty() {
                                            ui.label(
                                                RichText::new(&lap.track_variant)
                                                    .size(11.5)
                                                    .color(INK_MUTED),
                                            );
                                        }
                                        ui.label(
                                            RichText::new(format!("· {}{}", lap.car_name, lap_conditions(lap)))
                                                .size(11.5)
                                                .color(INK_MUTED),
                                        );
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                if ui.small_button("Open").clicked() {
                                                    open_id = Some(lap.id.clone());
                                                }
                                                if self.session.is_some()
                                                    && ui.small_button("Overlay A").clicked()
                                                {
                                                    overlay_id = Some(lap.id.clone());
                                                }
                                                if lap.track_id > 0
                                                    && lap.car_id > 0
                                                    && ui
                                                        .small_button("Fastest laps")
                                                        .on_hover_text(
                                                            "Fastest Garage 61 lap per driver on this car and track",
                                                        )
                                                        .clicked()
                                                {
                                                    fast_combo = Some((lap.track_id, lap.car_id));
                                                }
                                            },
                                        );
                                    });
                                }
                            });
                        if !self.g61_fast_laps.is_empty() {
                            ui.add_space(6.0);
                            ui.separator();
                            egui::ScrollArea::vertical()
                                .id_salt("g61_fast_laps")
                                .max_height(150.0)
                                .show(ui, |ui| {
                                    for lap in &self.g61_fast_laps {
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                RichText::new(format_lap_time(Some(
                                                    lap.lap_time_sec,
                                                )))
                                                .monospace()
                                                .strong()
                                                .color(INK_COLOR),
                                            );
                                            ui.label(
                                                RichText::new(if lap.driver_name.is_empty() {
                                                    "Unknown driver"
                                                } else {
                                                    lap.driver_name.as_str()
                                                })
                                                .color(INK_COLOR),
                                            );
                                            ui.label(
                                                RichText::new(format!(
                                                    "{} · {}{}",
                                                    lap.track_name,
                                                    lap.car_name,
                                                    lap_conditions(lap)
                                                ))
                                                .size(11.5)
                                                .color(INK_MUTED),
                                            );
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    if self.session.is_some()
                                                        && ui.small_button("Overlay A").clicked()
                                                    {
                                                        overlay_id = Some(lap.id.clone());
                                                    }
                                                },
                                            );
                                        });
                                    }
                                });
                        }
                        if let Some((track_id, car_id)) = fast_combo {
                            self.spawn_list_g61_fast_laps(track_id, car_id, ctx.clone());
                        } else if let Some(id) = open_id {
                            self.spawn_fetch_g61_api(Some(id), false, ctx.clone());
                        } else if let Some(id) = overlay_id {
                            self.spawn_fetch_g61_api(Some(id), true, ctx.clone());
                        }
                    }
                });
        }

        if let Some(ref err) = self.error {
            egui::TopBottomPanel::top("error_bar")
                .frame(
                    egui::Frame::new()
                        .fill(Color32::from_rgb(0x2E, 0x15, 0x15))
                        .inner_margin(egui::Margin::symmetric(16, 8)),
                )
                .show(ctx, |ui| {
                    ui.colored_label(Color32::from_rgb(0xFF, 0x8A, 0x80), err);
                });
        }

        if self.session.is_none() {
            egui::CentralPanel::default()
                .frame(egui::Frame::new().fill(BG_COLOR))
                .show(ctx, |ui| {
                    let avail = ui.available_size();
                    let top_pad = ((avail.y - 220.0) * 0.42).max(24.0);
                    ui.add_space(top_pad);
                    ui.vertical_centered(|ui| {
                        egui::Frame::new()
                            .fill(SURFACE_COLOR)
                            .stroke(Stroke::new(1.0, BORDER_COLOR))
                            .corner_radius(CornerRadius::same(10))
                            .inner_margin(egui::Margin::same(32))
                            .show(ui, |ui| {
                                ui.set_max_width(540.0);
                                ui.with_layout(egui::Layout::top_down(egui::Align::LEFT), |ui| {
                                    ui.label(
                                        RichText::new("Local iRacing .ibt & Garage 61 telemetry studio")
                                            .size(22.0)
                                            .strong()
                                            .color(INK_COLOR),
                                    );
                                    ui.add_space(8.0);
                                    ui.label(
                                        RichText::new(
                                            "Drop an .ibt or Garage 61 .csv file, sign in with Garage 61, or watch Documents\\iRacing\\telemetry.",
                                        )
                                        .color(INK_MUTED),
                                    );
                                    ui.add_space(18.0);
                                    ui.horizontal_wrapped(|ui| {
                                        if ui
                                            .add_enabled(
                                                !self.loading,
                                                egui::Button::new("Choose .ibt / .csv"),
                                            )
                                            .clicked()
                                        {
                                            if let Some(path) = rfd::FileDialog::new()
                                                .add_filter(
                                                    "Telemetry (.ibt, Garage 61 .csv)",
                                                    &["ibt", "csv"],
                                                )
                                                .pick_file()
                                            {
                                                self.spawn_load_file(path, ctx.clone());
                                            }
                                        }
                                        if ui
                                            .add_enabled(
                                                !self.loading,
                                                egui::Button::new("Load 9-lap Spa GT3 sample"),
                                            )
                                            .clicked()
                                        {
                                            self.spawn_load_sample(ctx.clone());
                                        }
                                        if ui
                                            .add_enabled(
                                                !self.loading,
                                                egui::Button::new("Sign in with Garage 61"),
                                            )
                                            .clicked()
                                        {
                                            self.show_g61_panel = true;
                                            self.spawn_g61_oauth_login(ctx.clone());
                                        }
                                    });
                                });
                            });
                    });
                });
            return;
        }

        // LEFT SIDEBAR (Almeida Racing Academy studio layout)
        let mut new_ref_lap: Option<i32> = None;
        let mut new_comp_lap: Option<i32> = None;
        let mut do_swap = false;
        let mut zoom_sector: Option<usize> = None;
        let mut overlay_action: Option<OverlayAction> = None;
        let can_pick_overlay = self.overlay_combo().is_some();

        egui::SidePanel::left("studio_sidebar")
            .default_width(284.0)
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(BG_COLOR)
                    .inner_margin(egui::Margin::same(10)),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    let session = self.session.as_ref().unwrap();
                    let analysis = &session.analysis;
                    let valid_laps: Vec<_> = analysis
                        .laps
                        .iter()
                        .filter(|l| analysis.resampled_laps.contains_key(&l.lap_number))
                        .collect();

                    // 1. Laps A / B Selector + Swap
                    panel_frame().show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Laps").strong().color(INK_COLOR));
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let b_can_be_a = valid_laps.iter().any(|l| {
                                        Some(l.lap_number) == self.comp_lap && is_complete(l)
                                    });
                                    if ui
                                        .add_enabled(
                                            b_can_be_a,
                                            egui::Button::new("Swap A and B").small(),
                                        )
                                        .on_disabled_hover_text("B is not a complete lap")
                                        .clicked()
                                    {
                                        do_swap = true;
                                    }
                                },
                            );
                        });
                        ui.add_space(6.0);

                        // Lap A (Reference)
                        let mut sel_a = self.ref_lap.unwrap_or(0);
                        ui.horizontal(|ui| {
                            badge_box(ui, "A", REF_BLUE);
                            egui::ComboBox::from_id_salt("lap_a_combo")
                                .selected_text(
                                    self.ref_lap
                                        .map_or("–".to_string(), |n| lap_label_text(analysis, n)),
                                )
                                .width(206.0)
                                .show_ui(ui, |ui| {
                                    for l in valid_laps.iter().filter(|l| is_complete(l)) {
                                        if ui
                                            .selectable_value(
                                                &mut sel_a,
                                                l.lap_number,
                                                lap_label_text(analysis, l.lap_number),
                                            )
                                            .changed()
                                        {
                                            new_ref_lap = Some(sel_a);
                                        }
                                    }
                                });
                        });

                        ui.add_space(4.0);

                        // Lap B (Comparison)
                        let mut sel_b = self.comp_lap.unwrap_or(sel_a);
                        ui.horizontal(|ui| {
                            badge_box(ui, "B", COMP_ORANGE);
                            egui::ComboBox::from_id_salt("lap_b_combo")
                                .selected_text(
                                    self.comp_lap
                                        .map_or("–".to_string(), |n| lap_label_text(analysis, n)),
                                )
                                .width(206.0)
                                .show_ui(ui, |ui| {
                                    for l in &valid_laps {
                                        if ui
                                            .selectable_value(
                                                &mut sel_b,
                                                l.lap_number,
                                                lap_label_text(analysis, l.lap_number),
                                            )
                                            .changed()
                                        {
                                            new_comp_lap = Some(sel_b);
                                        }
                                    }
                                });
                        });

                        // B vs A summary delta
                        if let (Some(la), Some(lb)) = (
                            analysis
                                .laps
                                .iter()
                                .find(|l| Some(l.lap_number) == self.ref_lap),
                            analysis
                                .laps
                                .iter()
                                .find(|l| Some(l.lap_number) == self.comp_lap),
                        ) {
                            let diff = lb.lap_time_sec - la.lap_time_sec;
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("B vs A").size(11.5).color(INK_MUTED));
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            RichText::new(format_delta(Some(diff), 3))
                                                .monospace()
                                                .strong()
                                                .color(if diff > 0.005 {
                                                    COMP_ORANGE
                                                } else if diff < -0.005 {
                                                    GAIN_GREEN
                                                } else {
                                                    INK_COLOR
                                                }),
                                        );
                                    },
                                );
                            });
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
                                let v = |x: Option<f32>| {
                                    x.map_or_else(
                                        || "—".to_string(),
                                        |x| format!("{x:.decimals$}"),
                                    )
                                };
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new(what).size(11.5).color(INK_MUTED));
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.label(
                                                RichText::new(format!(
                                                    "A {} · B {} {unit}",
                                                    v(a),
                                                    v(b)
                                                ))
                                                .monospace()
                                                .size(11.5),
                                            );
                                        },
                                    );
                                });
                            }
                        }

                        if can_pick_overlay {
                            ui.add_space(8.0);
                            ui.separator();
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("Overlay").size(11.5).color(INK_MUTED));
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let shown = self
                                            .overlay_choice
                                            .as_deref()
                                            .unwrap_or("Garage 61 lap");
                                        ui.label(RichText::new(shown).size(11.5).color(INK_COLOR));
                                    },
                                );
                            });
                            ui.horizontal(|ui| {
                                if let Some(a) = self.ref_lap {
                                    let a_label = lap_label_text(analysis, a);
                                    let same_car = a != G61_LAP || !session.g61_other_car;
                                    if self.overlay_choice.as_deref() != Some(a_label.as_str())
                                        && ui
                                            .add_enabled(
                                                same_car,
                                                egui::Button::new("Use lap A").small(),
                                            )
                                            .on_hover_text(
                                                "Shows lap A and its beeps on the in-car overlay \
                                                 for this car and track",
                                            )
                                            .on_disabled_hover_text(
                                                "Garage 61 does not confirm that lap A is from this car",
                                            )
                                            .clicked()
                                    {
                                        overlay_action = Some(OverlayAction::Use(a));
                                    }
                                }
                                if self.overlay_choice.is_some()
                                    && ui.small_button("Use Garage 61 lap").clicked()
                                {
                                    overlay_action = Some(OverlayAction::Clear);
                                }
                            });
                            if let Some(err) = &self.overlay_error {
                                ui.label(RichText::new(err).size(11.5).color(BRAKE_RED));
                            }
                        }
                    });

                    ui.add_space(8.0);

                    // 2. Sectors S1..S4
                    if let Some(ref_l) = self.ref_lap.and_then(|n| analysis.resampled_laps.get(&n))
                    {
                        let comp_l = self
                            .comp_lap
                            .and_then(|n| analysis.resampled_laps.get(&n))
                            .unwrap_or(ref_l);
                        let sa = sector_times_4(ref_l);
                        let sb = sector_times_4(comp_l);

                        panel_frame().show(ui, |ui| {
                            ui.label(RichText::new("Sectors").strong().color(INK_COLOR));
                            ui.add_space(4.0);
                            egui::Grid::new("sectors_grid")
                                .num_columns(3)
                                .spacing(Vec2::new(22.0, 4.0))
                                .show(ui, |ui| {
                                    ui.label("");
                                    ui.label(RichText::new("A").strong().color(REF_BLUE));
                                    ui.label(RichText::new("B − A").strong().color(COMP_ORANGE));
                                    ui.end_row();
                                    for s in 0..4 {
                                        if ui
                                            .selectable_label(false, format!("S{}", s + 1))
                                            .clicked()
                                        {
                                            zoom_sector = Some(s);
                                        }
                                        ui.label(
                                            RichText::new(format!("{:.3}", sa[s]))
                                                .monospace()
                                                .size(12.0),
                                        );
                                        let d = sb[s] - sa[s];
                                        ui.label(
                                            RichText::new(format_delta(Some(d), 3))
                                                .monospace()
                                                .size(12.0)
                                                .color(if d > 0.01 {
                                                    COMP_ORANGE
                                                } else if d < -0.01 {
                                                    GAIN_GREEN
                                                } else {
                                                    INK_MUTED
                                                }),
                                        );
                                        ui.end_row();
                                    }
                                });
                        });
                        ui.add_space(8.0);
                    }

                    let lap_a = self.ref_lap.and_then(|n| analysis.resampled_laps.get(&n));
                    let lap_b = self.comp_lap.and_then(|n| analysis.resampled_laps.get(&n));
                    // The track trace shows lap B when there is one.
                    let traced_balance = has_balance(lap_b.or(lap_a));
                    if !traced_balance && self.track_trace == TrackTraceMode::Balance {
                        self.track_trace = TrackTraceMode::Pedals;
                    }

                    // 3. Track Trace Mode
                    panel_frame().show(ui, |ui| {
                        ui.label(RichText::new("Track trace").strong().color(INK_COLOR));
                        ui.add_space(5.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.selectable_value(
                                &mut self.track_trace,
                                TrackTraceMode::Pedals,
                                "Pedals",
                            );
                            ui.add_enabled_ui(traced_balance, |ui| {
                                ui.selectable_value(
                                    &mut self.track_trace,
                                    TrackTraceMode::Balance,
                                    "Balance",
                                )
                                .on_disabled_hover_text(NO_BALANCE);
                            });
                            ui.selectable_value(&mut self.track_trace, TrackTraceMode::Rpm, "RPM");
                            ui.selectable_value(
                                &mut self.track_trace,
                                TrackTraceMode::YawRate,
                                "Yaw rate",
                            );
                        });
                    });

                    ui.add_space(8.0);

                    // 4. Modular Charts Checkbox Picker
                    panel_frame().show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Charts").strong().color(INK_COLOR));
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.small_button("Reset").clicked() {
                                        self.charts = ChartSelection::default();
                                    }
                                },
                            );
                        });
                        ui.add_space(4.0);
                        egui::Grid::new("charts_picker")
                            .num_columns(2)
                            .spacing(Vec2::new(8.0, 3.0))
                            .show(ui, |ui| {
                                ui.checkbox(&mut self.charts.speed, "Speed");
                                ui.checkbox(&mut self.charts.pedals, "Throttle & brake");
                                ui.end_row();
                                ui.checkbox(&mut self.charts.steering, "Steering");
                                ui.checkbox(&mut self.charts.steer_force, "Steering force");
                                ui.end_row();
                                ui.checkbox(&mut self.charts.gear, "Gear");
                                ui.add_enabled(
                                    has_balance(lap_a) || has_balance(lap_b),
                                    egui::Checkbox::new(&mut self.charts.balance, "Balance"),
                                )
                                .on_hover_text(
                                    "Steering compared with what this car needs there, in degrees.\n\
                                     + less lock (oversteer), − more lock (understeer)",
                                )
                                .on_disabled_hover_text(NO_BALANCE);
                                ui.end_row();
                                ui.checkbox(&mut self.charts.yaw_rate, "Yaw rate");
                                ui.checkbox(&mut self.charts.lat_g, "Lateral g");
                                ui.end_row();
                                ui.checkbox(&mut self.charts.rotation, "Rotation");
                                ui.checkbox(&mut self.charts.gap, "Gap (B − A)");
                                ui.end_row();
                                ui.add_enabled(
                                    lap_b.is_some_and(|l| l.pos.is_some())
                                        && lap_a.is_some_and(|l| l.pos.is_some()),
                                    egui::Checkbox::new(&mut self.charts.line, "Line (B − A)"),
                                )
                                .on_hover_text(
                                    "Meters between the two laps' lines.\n\
                                     + B is to the left of A, − to the right",
                                )
                                .on_disabled_hover_text("Needs two laps with GPS position");
                                ui.end_row();
                            });
                        ui.add_space(4.0);
                        ui.checkbox(
                            &mut self.charts.pedals_combined,
                            "Throttle & brake in one chart",
                        );
                    });

                    ui.add_space(8.0);

                    // 5. Compact Stint Metrics
                    panel_frame().show(ui, |ui| {
                        // From your own best lap, whichever lap is A.
                        let potential_gain = analysis
                            .best_clean_lap_sec
                            .zip(self.cached_theo_best)
                            .map(|(best, theo)| (best - theo).max(0.0));
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Theoretical best")
                                    .size(11.5)
                                    .color(INK_MUTED),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(
                                        RichText::new(format_lap_time(self.cached_theo_best))
                                            .monospace()
                                            .strong()
                                            .color(GAIN_GREEN),
                                    );
                                },
                            );
                        });
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Gain available").size(11.5).color(INK_MUTED));
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(
                                        RichText::new(
                                            potential_gain
                                                .map(|g| format_delta(Some(-g), 3))
                                                .unwrap_or_else(|| "—".to_string()),
                                        )
                                        .monospace()
                                        .strong()
                                        .color(COMP_ORANGE),
                                    );
                                },
                            );
                        });
                        if let Some(fuel) = analysis.fuel {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("Fuel / lap").size(11.5).color(INK_MUTED));
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            RichText::new(format!("{:.2} L", fuel.median_l_per_lap))
                                                .monospace()
                                                .strong(),
                                        )
                                        .on_hover_text(format!(
                                            "Median of {} clean laps, max {:.2} L",
                                            fuel.lap_count, fuel.max_l_per_lap
                                        ));
                                    },
                                );
                            });
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("Race").size(11.5).color(INK_MUTED));
                                ui.add(
                                    egui::DragValue::new(&mut self.race_minutes)
                                        .range(1..=1440)
                                        .suffix(" min"),
                                );
                                let (laps, liters) = fuel.race_fuel_liters(self.race_minutes, 1);
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            RichText::new(format!("{liters:.1} L ({laps}+1)"))
                                                .monospace()
                                                .strong(),
                                        )
                                        .on_hover_text(format!(
                                            "{laps} laps and 1 spare. {:.1} L at your highest burn",
                                            f64::from(laps + 1) * fuel.max_l_per_lap
                                        ));
                                    },
                                );
                            });
                        }
                        if let Some(ffb) = analysis.ffb {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("FFB clip").size(11.5).color(INK_MUTED));
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let raise = ffb
                                            .suggested_max_force_nm
                                            .map(|nm| format!(" → ≥{nm:.0} N·m"))
                                            .unwrap_or_default();
                                        let color = match ffb.clip_pct {
                                            p if p < 2.0 => GAIN_GREEN,
                                            p if p < 10.0 => ABS_AMBER,
                                            _ => BRAKE_RED,
                                        };
                                        ui.label(
                                            RichText::new(format!("{:.1}%{raise}", ffb.clip_pct))
                                                .monospace()
                                                .strong()
                                                .color(color),
                                        )
                                        .on_hover_text(format!(
                                            "99th percentile cornering torque {:.1} N·m \
                                             vs {:.1} N·m max force",
                                            ffb.p99_torque_nm, ffb.max_ffb_nm
                                        ));
                                    },
                                );
                            });
                        }
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!(
                                    "{} clean · {} excl",
                                    analysis.clean_lap_count, analysis.excluded_lap_count
                                ))
                                .size(11.0)
                                .color(INK_MUTED),
                            );
                            if let Some(d) = analysis.pace_drift_sec_per_lap {
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            RichText::new(format!(
                                                "{}/lap",
                                                format_delta(Some(d), 2)
                                            ))
                                            .monospace()
                                            .size(11.0)
                                            .color(INK_MUTED),
                                        );
                                    },
                                );
                            }
                        });
                    });
                });
            });

        if do_swap {
            let a = self.ref_lap;
            let b = self.comp_lap;
            if let Some(new_a) = b {
                self.recompute_for_ref_lap(new_a);
            }
            self.comp_lap = a;
        } else {
            if let Some(action) = overlay_action {
                self.apply_overlay_action(action);
            }
            if let Some(a) = new_ref_lap {
                self.recompute_for_ref_lap(a);
            }
            if let Some(b) = new_comp_lap {
                self.comp_lap = Some(b);
            }
        }
        if let Some(s) = zoom_sector {
            if let Some(ref session) = self.session {
                let len = session.analysis.meta.track_length_meters;
                self.active_segment_id = None;
                self.pending_x_bounds =
                    Some([(s as f64) * 0.25 * len, ((s + 1) as f64) * 0.25 * len]);
            }
        }

        // MAIN WORKSPACE
        let thr_col = self.throttle_color();
        let brk_col = self.brake_color();
        let mut reset_zoom_clicked = false;
        let mut new_cursor_meters: Option<f64> = None;

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(BG_COLOR)
                    .inner_margin(egui::Margin::same(10)),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    let session = self.session.as_ref().unwrap();
                    let analysis = &session.analysis;
                    let track_len = analysis.meta.track_length_meters;

                    let ref_lap = self.ref_lap.and_then(|n| analysis.resampled_laps.get(&n));
                    let comp_lap = self.comp_lap.and_then(|n| analysis.resampled_laps.get(&n));
                    if ref_lap.is_none() {
                        ui.label(
                            RichText::new("No complete lap in this recording").color(INK_MUTED),
                        );
                        return;
                    }

                    // Top row: Telemetry-colored 2D Track Map + Corner Losses Table side-by-side
                    let mut toggle_segment: Option<CornerSegment> = None;
                    let mut open_lockup: Option<Lockup> = None;
                    let mut open_best: Option<i32> = None;
                    let playing_mut = &mut self.playing;
                    let playback_spd_mut = &mut self.playback_speed;
                    let sort_mode_mut = &mut self.sort_mode;
                    let active_seg_id = self.active_segment_id.clone();
                    let cursor_m = self.cursor_meters;
                    let track_trace = self.track_trace;
                    let cached_segs = &self.cached_segments;

                    ui.columns(2, |cols| {
                        // Left: Track Map + Playback Bar
                        panel_frame().show(&mut cols[0], |ui| {
                            ui.horizontal(|ui| {
                                let play_txt = if *playing_mut { "Pause" } else { "Play" };
                                if ui.button(play_txt).clicked() {
                                    *playing_mut = !*playing_mut;
                                }
                                for spd in [0.25f32, 0.5, 1.0, 2.0] {
                                    ui.selectable_value(playback_spd_mut, spd, format!("{}x", spd));
                                }
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if let Some(cm) = cursor_m {
                                            ui.label(
                                                RichText::new(format!("{:.0} m", cm))
                                                    .monospace()
                                                    .strong()
                                                    .color(INK_COLOR),
                                            );
                                        }
                                    },
                                );
                            });
                            ui.add_space(4.0);
                            if let Some(ref outline) = analysis.track_outline {
                                let active_seg = active_seg_id
                                    .as_deref()
                                    .and_then(|id| cached_segs.iter().find(|s| s.id == id));
                                let cursor_pct = cursor_m.map(|m| (m / track_len).clamp(0.0, 1.0));
                                draw_telemetry_track_map(
                                    ui,
                                    outline,
                                    comp_lap.or(ref_lap),
                                    track_trace,
                                    analysis.steer_fit.map_or(f32::MAX, |f| f.notable_deg),
                                    thr_col,
                                    brk_col,
                                    active_seg,
                                    cursor_pct,
                                );
                            }
                        });

                        // Right: Ranked Corner Losses Table
                        panel_frame().show(&mut cols[1], |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("Corner losses")
                                        .strong()
                                        .size(13.5)
                                        .color(INK_COLOR),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if active_seg_id.is_some()
                                            && ui.small_button("Full lap").clicked()
                                        {
                                            reset_zoom_clicked = true;
                                        }
                                        ui.selectable_value(
                                            sort_mode_mut,
                                            SortMode::TrackOrder,
                                            "Order",
                                        );
                                        ui.selectable_value(
                                            sort_mode_mut,
                                            SortMode::BiggestLoss,
                                            "Loss",
                                        );
                                    },
                                );
                            });
                            ui.add_space(4.0);

                            let mut sorted = cached_segs.clone();
                            match *sort_mode_mut {
                                SortMode::BiggestLoss => sorted.sort_by(|a, b| {
                                    b.median_loss_sec.total_cmp(&a.median_loss_sec)
                                }),
                                SortMode::TrackOrder => sorted.sort_by_key(|s| s.index),
                            }

                            egui::ScrollArea::vertical()
                                .max_height(185.0)
                                .show(ui, |ui| {
                                    egui::Grid::new("corner_table_compact")
                                        .num_columns(5)
                                        .striped(true)
                                        .spacing(Vec2::new(12.0, 4.0))
                                        .show(ui, |ui| {
                                            for h in
                                                ["Turn", "Median loss", "Rec", "Brake ±m", "Apex"]
                                            {
                                                ui.label(
                                                    RichText::new(h).size(11.0).color(INK_MUTED),
                                                );
                                            }
                                            ui.end_row();
                                            for seg in sorted {
                                                let is_sel = active_seg_id.as_deref()
                                                    == Some(seg.id.as_str());
                                                if ui
                                                    .selectable_label(
                                                        is_sel,
                                                        RichText::new(&seg.label)
                                                            .monospace()
                                                            .strong(),
                                                    )
                                                    .clicked()
                                                {
                                                    toggle_segment = Some(seg.clone());
                                                }
                                                ui.label(
                                                    RichText::new(format_delta(
                                                        Some(seg.median_loss_sec),
                                                        3,
                                                    ))
                                                    .monospace()
                                                    .color(if seg.median_loss_sec > 0.04 {
                                                        COMP_ORANGE
                                                    } else {
                                                        INK_COLOR
                                                    }),
                                                );
                                                ui.label(
                                                    RichText::new(format!(
                                                        "{}/{}",
                                                        seg.recurrence_count, seg.clean_lap_count
                                                    ))
                                                    .monospace()
                                                    .size(11.5),
                                                );
                                                ui.label(
                                                    RichText::new(
                                                        seg.brake_point_spread_meters
                                                            .map(|v| format!("±{:.1}", v))
                                                            .unwrap_or_else(|| "—".to_string()),
                                                    )
                                                    .monospace()
                                                    .size(11.5),
                                                );
                                                ui.label(
                                                    RichText::new(format!(
                                                        "{:.1}",
                                                        seg.apex_speed_spread_kph
                                                    ))
                                                    .monospace()
                                                    .size(11.5),
                                                );
                                                ui.end_row();
                                            }
                                        });
                                });

                            let open = active_seg_id
                                .as_deref()
                                .and_then(|id| cached_segs.iter().find(|s| s.id == id));
                            if let Some(seg) = open {
                                ui.separator();
                                let other = comp_lap.filter(|b| {
                                    ref_lap.is_some_and(|a| a.lap_number != b.lap_number)
                                });
                                if let (Some(a), Some(b)) = (ref_lap, other) {
                                    let c = compare_corner(a, b, cached_segs, seg, track_len);
                                    for line in corner_lines(&c) {
                                        // Same colour as the ABS parts of the brake trace.
                                        let color = if line.starts_with("ABS") {
                                            ABS_AMBER
                                        } else {
                                            INK_COLOR
                                        };
                                        ui.label(
                                            RichText::new(line).monospace().size(11.5).color(color),
                                        );
                                    }
                                }
                                if let Some(n) = seg.faster_lap {
                                    let text = RichText::new(format!(
                                        "Fastest through {}: lap {n}",
                                        seg.label
                                    ))
                                    .size(11.5);
                                    if ui
                                        .selectable_label(
                                            comp_lap.is_some_and(|l| l.lap_number == n),
                                            text,
                                        )
                                        .on_hover_text("Sets B to this lap")
                                        .clicked()
                                    {
                                        open_best = Some(n);
                                    }
                                }
                            }

                            ui.separator();
                            match &analysis.lockups {
                                Err(why) => {
                                    ui.label(
                                        RichText::new(format!("Lockups not checked: {why}"))
                                            .size(11.0)
                                            .color(INK_MUTED),
                                    );
                                }
                                Ok(found) if found.is_empty() => {
                                    ui.label(
                                        RichText::new("No lockups with clear time loss")
                                            .size(11.0)
                                            .color(INK_MUTED),
                                    );
                                }
                                Ok(found) => {
                                    egui::ScrollArea::vertical()
                                        .id_salt("lockups")
                                        .max_height(66.0)
                                        .show(ui, |ui| {
                                            for l in found {
                                                let text =
                                                    RichText::new(lockup_text(l, cached_segs))
                                                        .monospace()
                                                        .size(11.5);
                                                if ui
                                                    .selectable_label(false, text)
                                                    .on_hover_text(
                                                        "Time against the median of your other \
                                                         laps, from just before the lockup to \
                                                         just after it",
                                                    )
                                                    .clicked()
                                                {
                                                    open_lockup = Some(l.clone());
                                                }
                                            }
                                        });
                                }
                            }
                        });
                    });

                    if let Some(n) = open_best {
                        self.comp_lap = Some(n);
                    }
                    if let Some(l) = open_lockup {
                        self.comp_lap = Some(l.lap_number);
                        self.active_segment_id = None;
                        self.pending_x_bounds =
                            Some([l.window.0, l.window.1].map(|p| f64::from(p) * track_len));
                        self.cursor_meters = Some(f64::from(l.pct) * track_len);
                    }
                    if let Some(seg) = toggle_segment {
                        if self.active_segment_id.as_deref() == Some(seg.id.as_str()) {
                            self.active_segment_id = None;
                            self.pending_x_bounds = Some([0.0, track_len]);
                        } else {
                            self.active_segment_id = Some(seg.id.clone());
                            let pad = track_len * 0.018;
                            self.pending_x_bounds = Some([
                                (seg.start_meters - pad).max(0.0),
                                (seg.end_meters + pad).min(track_len),
                            ]);
                            self.cursor_meters = Some(seg.apex_pct * track_len);
                        }
                    }

                    ui.add_space(10.0);

                    // Dynamic Synchronized Telemetry Stack
                    if let Some([x0, x1]) = ui
                        .ctx()
                        .data_mut(|d| d.remove_temp::<[f64; 2]>(egui::Id::new(DRAG_ZOOM_REQ)))
                    {
                        self.active_segment_id = None;
                        self.pending_x_bounds = Some([x0.max(0.0), x1.min(track_len)]);
                    }
                    let set_bounds = self.pending_x_bounds.take();
                    if let Some(ref_l) = ref_lap {
                        panel_frame().show(ui, |ui| {
                            let comp_r = comp_lap.unwrap_or(ref_l);

                            // Live crosshair coaching bar
                            ui.horizontal_wrapped(|ui| {
                                if let Some(cm) = cursor_m {
                                    let bin = ((cm / track_len).clamp(0.0, 1.0)
                                        * (ref_l.bins - 1) as f64)
                                        .round()
                                        as usize;
                                    ui.label(
                                        RichText::new(format!("{:.0} m", cm))
                                            .monospace()
                                            .strong()
                                            .color(INK_COLOR),
                                    );
                                    ui.separator();
                                    ui.label(
                                        RichText::new(format!(
                                            "Thr {:.0}/{:.0}%  Brk {:.0}/{:.0}%",
                                            ref_l.throttle_pct[bin],
                                            comp_r.throttle_pct[bin],
                                            ref_l.brake_pct[bin],
                                            comp_r.brake_pct[bin],
                                        ))
                                        .monospace()
                                        .size(11.5)
                                        .color(INK_MUTED),
                                    );
                                    ui.separator();
                                    ui.label(
                                        RichText::new(format!(
                                            "Steer {:+.0}/{:+.0}°",
                                            ref_l.steering_deg[bin], comp_r.steering_deg[bin],
                                        ))
                                        .monospace()
                                        .size(11.5)
                                        .color(REF_BLUE),
                                    );
                                    ui.separator();
                                    let src_tag = if analysis.meta.steer_force_estimated {
                                        "est."
                                    } else {
                                        "meas."
                                    };
                                    ui.label(
                                        RichText::new(format!(
                                            "Force {:+.1}/{:+.1} N·m ({:.0}/{:.0}% FFB, {})",
                                            ref_l.steer_force_nm[bin],
                                            comp_r.steer_force_nm[bin],
                                            ref_l.steer_force_pct[bin],
                                            comp_r.steer_force_pct[bin],
                                            src_tag,
                                        ))
                                        .monospace()
                                        .size(11.5)
                                        .strong()
                                        .color(COMP_ORANGE),
                                    );
                                    ui.separator();
                                    ui.label(
                                        RichText::new(format!(
                                            "Lat {:.2}G{}",
                                            comp_r.lat_g[bin],
                                            comp_r.balance_deg.as_ref().map_or(
                                                String::new(),
                                                |v| format!(" · Bal {:+.0}°", v[bin])
                                            )
                                        ))
                                        .monospace()
                                        .size(11.5)
                                        .color(INK_MUTED),
                                    );
                                }
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui.small_button("Reset zoom").clicked() {
                                            reset_zoom_clicked = true;
                                        }
                                    },
                                );
                            });
                            ui.add_space(6.0);

                            let gap_from = self
                                .active_segment_id
                                .as_deref()
                                .and_then(|id| self.cached_segments.iter().find(|s| s.id == id))
                                .map(|s| (s.start_pct, s.label.clone()));
                            let link_group = ui.id().with("studio_link");
                            let x_m =
                                |b: usize, bins: usize| (b as f64 / (bins - 1) as f64) * track_len;
                            let mut hovered_x: Option<f64> = None;

                            plot_turn_labels(
                                ui,
                                link_group,
                                set_bounds,
                                &self.cached_segments,
                                track_len,
                            );

                            // Pedals (combined or split)
                            if self.charts.pedals {
                                if self.charts.pedals_combined {
                                    Plot::new("p_pedals")
                                        .height(104.0)
                                        .link_axis(link_group, [true, false])
                                        .link_cursor(link_group, [true, false])
                                        .show_axes([false, true])
                                        .y_axis_min_width(Y_AXIS_WIDTH)
                                        .allow_boxed_zoom(false)
                                        .allow_drag(false)
                                        .allow_zoom([true, false])
                                        .allow_scroll([true, false])
                                        .allow_double_click_reset(false)
                                        .show(ui, |plot_ui| {
                                            drag_select_zoom(plot_ui);
                                            if let Some([x0, x1]) = set_bounds {
                                                plot_ui.set_plot_bounds(PlotBounds::from_min_max(
                                                    [x0, -4.0],
                                                    [x1, 105.0],
                                                ));
                                            }
                                            let r_thr: PlotPoints = (0..ref_l.bins)
                                                .map(|b| {
                                                    [
                                                        x_m(b, ref_l.bins),
                                                        ref_l.throttle_pct[b] as f64,
                                                    ]
                                                })
                                                .collect();
                                            let c_thr: PlotPoints = (0..comp_r.bins)
                                                .map(|b| {
                                                    [
                                                        x_m(b, comp_r.bins),
                                                        comp_r.throttle_pct[b] as f64,
                                                    ]
                                                })
                                                .collect();
                                            let c_brk: PlotPoints = (0..comp_r.bins)
                                                .map(|b| {
                                                    [
                                                        x_m(b, comp_r.bins),
                                                        comp_r.brake_pct[b] as f64,
                                                    ]
                                                })
                                                .collect();
                                            let r_brk: PlotPoints = (0..ref_l.bins)
                                                .map(|b| {
                                                    [x_m(b, ref_l.bins), ref_l.brake_pct[b] as f64]
                                                })
                                                .collect();
                                            plot_ui.line(
                                                Line::new(r_brk)
                                                    .name("A Brake %")
                                                    .color(brk_col.gamma_multiply(0.75))
                                                    .style(egui_plot::LineStyle::Dashed {
                                                        length: 6.0,
                                                    })
                                                    .width(1.2),
                                            );
                                            plot_ui.line(
                                                Line::new(r_thr)
                                                    .name("A Throttle %")
                                                    .color(REF_BLUE)
                                                    .fill(0.0)
                                                    .width(1.2),
                                            );
                                            plot_ui.line(
                                                Line::new(c_thr)
                                                    .name("B Throttle %")
                                                    .color(thr_col)
                                                    .width(1.7),
                                            );
                                            plot_ui.line(
                                                Line::new(c_brk)
                                                    .name("B Brake %")
                                                    .color(brk_col)
                                                    .width(1.7),
                                            );
                                            plot_abs(plot_ui, ref_l, "A ABS", track_len);
                                            if let Some(b) = comp_lap {
                                                plot_abs(plot_ui, b, "B ABS", track_len);
                                            }
                                            if let Some(p) = plot_ui.pointer_coordinate() {
                                                hovered_x = Some(p.x);
                                            }
                                        });
                                } else {
                                    // Separate Throttle & Brake charts
                                    plot_dual_channel(
                                        ui,
                                        "p_throttle",
                                        "Throttle (%)",
                                        80.0,
                                        link_group,
                                        set_bounds,
                                        [-4.0, 105.0],
                                        false,
                                        ref_l,
                                        comp_lap,
                                        track_len,
                                        |l| &l.throttle_pct,
                                        REF_BLUE,
                                        thr_col,
                                        &mut hovered_x,
                                    );
                                    plot_dual_channel(
                                        ui,
                                        "p_brake",
                                        "Brake (%)",
                                        80.0,
                                        link_group,
                                        set_bounds,
                                        [-4.0, 105.0],
                                        false,
                                        ref_l,
                                        comp_lap,
                                        track_len,
                                        |l| &l.brake_pct,
                                        REF_BLUE,
                                        brk_col,
                                        &mut hovered_x,
                                    );
                                }
                            }

                            if self.charts.steering {
                                plot_dual_channel(
                                    ui,
                                    "p_steer",
                                    "Steering (°)",
                                    108.0,
                                    link_group,
                                    set_bounds,
                                    [-45.0, 45.0],
                                    true,
                                    ref_l,
                                    comp_lap,
                                    track_len,
                                    |l| &l.steering_deg,
                                    REF_BLUE,
                                    COMP_ORANGE,
                                    &mut hovered_x,
                                );
                            }

                            if self.charts.steer_force {
                                let limit_nm = analysis.meta.max_ffb_nm as f64 * 0.85;
                                Plot::new("p_force")
                                    .height(114.0)
                                    .link_axis(link_group, [true, false])
                                    .link_cursor(link_group, [true, false])
                                    .show_axes([false, true])
                                    .y_axis_min_width(Y_AXIS_WIDTH)
                                    .allow_boxed_zoom(false)
                                    .allow_drag(false)
                                    .allow_zoom([true, false])
                                    .allow_scroll([true, false])
                                    .allow_double_click_reset(false)
                                    .show(ui, |plot_ui| {
                                        drag_select_zoom(plot_ui);
                                        if let Some([x0, x1]) = set_bounds {
                                            plot_ui.set_plot_bounds(PlotBounds::from_min_max(
                                                [x0, -24.0],
                                                [x1, 24.0],
                                            ));
                                        }
                                        plot_ui.hline(HLine::new(0.0).color(BORDER_COLOR));
                                        for lv in [limit_nm, -limit_nm] {
                                            plot_ui.hline(
                                                HLine::new(lv)
                                                    .color(Color32::from_rgba_unmultiplied(
                                                        0xFF, 0x7A, 0x3D, 75,
                                                    ))
                                                    .style(egui_plot::LineStyle::Dashed {
                                                        length: 4.0,
                                                    }),
                                            );
                                        }
                                        let rf: PlotPoints = (0..ref_l.bins)
                                            .map(|b| {
                                                [x_m(b, ref_l.bins), ref_l.steer_force_nm[b] as f64]
                                            })
                                            .collect();
                                        plot_ui.line(
                                            Line::new(rf)
                                                .name("A Steer force (N·m)")
                                                .color(REF_BLUE)
                                                .width(1.5),
                                        );
                                        if let Some(cl) = comp_lap {
                                            let cf: PlotPoints = (0..cl.bins)
                                                .map(|b| {
                                                    [x_m(b, cl.bins), cl.steer_force_nm[b] as f64]
                                                })
                                                .collect();
                                            plot_ui.line(
                                                Line::new(cf)
                                                    .name("B Steer force (N·m)")
                                                    .color(COMP_ORANGE)
                                                    .width(1.75),
                                            );
                                        }
                                        if let Some(p) = plot_ui.pointer_coordinate() {
                                            hovered_x = Some(p.x);
                                        }
                                    });
                            }

                            if self.charts.speed {
                                Plot::new("p_speed")
                                    .height(106.0)
                                    .link_axis(link_group, [true, false])
                                    .link_cursor(link_group, [true, false])
                                    .show_axes([false, true])
                                    .y_axis_min_width(Y_AXIS_WIDTH)
                                    .allow_boxed_zoom(false)
                                    .allow_drag(false)
                                    .allow_zoom([true, false])
                                    .allow_scroll([true, false])
                                    .allow_double_click_reset(false)
                                    .show(ui, |plot_ui| {
                                        drag_select_zoom(plot_ui);
                                        fit_y_bounds(
                                            plot_ui,
                                            set_bounds,
                                            speed_y_bounds(
                                                ref_l,
                                                comp_lap,
                                                self.show_envelope
                                                    .then_some(self.cached_envelope.as_ref())
                                                    .flatten(),
                                            ),
                                        );
                                        if self.show_envelope {
                                            if let Some(ref env) = self.cached_envelope {
                                                let mut poly = Vec::with_capacity(env.bins * 2);
                                                for b in 0..env.bins {
                                                    poly.push([
                                                        x_m(b, env.bins),
                                                        env.speed_max[b] as f64,
                                                    ]);
                                                }
                                                for b in (0..env.bins).rev() {
                                                    poly.push([
                                                        x_m(b, env.bins),
                                                        env.speed_min[b] as f64,
                                                    ]);
                                                }
                                                plot_ui.polygon(
                                                    Polygon::new(PlotPoints::new(poly))
                                                        .fill_color(
                                                            Color32::from_rgba_unmultiplied(
                                                                0x4E, 0x8B, 0xFF, 28,
                                                            ),
                                                        )
                                                        .stroke(Stroke::NONE),
                                                );
                                            }
                                        }
                                        let rp: PlotPoints = (0..ref_l.bins)
                                            .map(|b| {
                                                [x_m(b, ref_l.bins), ref_l.speed_kph[b] as f64]
                                            })
                                            .collect();
                                        plot_ui.line(
                                            Line::new(rp)
                                                .name("A Speed (km/h)")
                                                .color(REF_BLUE)
                                                .width(1.6),
                                        );
                                        if let Some(cl) = comp_lap {
                                            let cp: PlotPoints = (0..cl.bins)
                                                .map(|b| [x_m(b, cl.bins), cl.speed_kph[b] as f64])
                                                .collect();
                                            plot_ui.line(
                                                Line::new(cp)
                                                    .name("B Speed (km/h)")
                                                    .color(COMP_ORANGE)
                                                    .width(1.7),
                                            );
                                        }
                                        if let Some(p) = plot_ui.pointer_coordinate() {
                                            hovered_x = Some(p.x);
                                        }
                                    });
                            }

                            if self.charts.gear {
                                Plot::new("p_gear")
                                    .height(74.0)
                                    .link_axis(link_group, [true, false])
                                    .link_cursor(link_group, [true, false])
                                    .show_axes([false, true])
                                    .y_axis_min_width(Y_AXIS_WIDTH)
                                    .allow_boxed_zoom(false)
                                    .allow_drag(false)
                                    .allow_zoom([true, false])
                                    .allow_scroll([true, false])
                                    .allow_double_click_reset(false)
                                    .show(ui, |plot_ui| {
                                        drag_select_zoom(plot_ui);
                                        let max_gear = ref_l
                                            .gear
                                            .iter()
                                            .chain(comp_lap.iter().flat_map(|cl| cl.gear.iter()))
                                            .copied()
                                            .max()
                                            .unwrap_or(6)
                                            .max(6);
                                        fit_y_bounds(
                                            plot_ui,
                                            set_bounds,
                                            [0.5, max_gear as f64 + 0.5],
                                        );
                                        let rg: PlotPoints = (0..ref_l.bins)
                                            .map(|b| [x_m(b, ref_l.bins), ref_l.gear[b] as f64])
                                            .collect();
                                        plot_ui.line(
                                            Line::new(rg).name("A Gear").color(REF_BLUE).width(1.5),
                                        );
                                        if let Some(cl) = comp_lap {
                                            let cg: PlotPoints = (0..cl.bins)
                                                .map(|b| [x_m(b, cl.bins), cl.gear[b] as f64])
                                                .collect();
                                            plot_ui.line(
                                                Line::new(cg)
                                                    .name("B Gear")
                                                    .color(COMP_ORANGE)
                                                    .width(1.6),
                                            );
                                        }
                                        if let Some(p) = plot_ui.pointer_coordinate() {
                                            hovered_x = Some(p.x);
                                        }
                                    });
                            }

                            if self.charts.balance
                                && (has_balance(ref_lap) || has_balance(comp_lap))
                            {
                                plot_dual_channel(
                                    ui,
                                    "p_balance",
                                    "Balance (° of steering)",
                                    90.0,
                                    link_group,
                                    set_bounds,
                                    [-15.0, 15.0],
                                    true,
                                    ref_l,
                                    comp_lap,
                                    track_len,
                                    |l| l.balance_deg.as_deref().unwrap_or(&[]),
                                    REF_BLUE,
                                    COMP_ORANGE,
                                    &mut hovered_x,
                                );
                            }

                            if self.charts.yaw_rate {
                                plot_dual_channel(
                                    ui,
                                    "p_yaw",
                                    "Yaw rate (°/s)",
                                    86.0,
                                    link_group,
                                    set_bounds,
                                    [-45.0, 45.0],
                                    false,
                                    ref_l,
                                    comp_lap,
                                    track_len,
                                    |l| &l.yaw_rate_deg_s,
                                    REF_BLUE,
                                    COMP_ORANGE,
                                    &mut hovered_x,
                                );
                            }

                            if self.charts.lat_g {
                                plot_dual_channel(
                                    ui,
                                    "p_latg",
                                    "Lateral g (G)",
                                    86.0,
                                    link_group,
                                    set_bounds,
                                    [-2.5, 2.5],
                                    false,
                                    ref_l,
                                    comp_lap,
                                    track_len,
                                    |l| &l.lat_g,
                                    REF_BLUE,
                                    COMP_ORANGE,
                                    &mut hovered_x,
                                );
                            }

                            if self.charts.rotation {
                                plot_dual_channel(
                                    ui,
                                    "p_rotation",
                                    "Rotation (°/s²)",
                                    86.0,
                                    link_group,
                                    set_bounds,
                                    [-90.0, 90.0],
                                    false,
                                    ref_l,
                                    comp_lap,
                                    track_len,
                                    |l| &l.rotation_deg_s2,
                                    REF_BLUE,
                                    COMP_ORANGE,
                                    &mut hovered_x,
                                );
                            }

                            if self.charts.line {
                                if let Some(off) = comp_lap.and_then(|b| line_offset(ref_l, b)) {
                                    plot_difference(
                                        ui,
                                        "p_line",
                                        "B left (+) / right (−) of A (m)".to_string(),
                                        false,
                                        link_group,
                                        set_bounds,
                                        1.0,
                                        &off,
                                        track_len,
                                        &mut hovered_x,
                                    );
                                }
                            }

                            if self.charts.gap {
                                let gap: Vec<f64> = comp_lap.map_or(Vec::new(), |b| {
                                    std::iter::zip(&b.elapsed_time, &ref_l.elapsed_time)
                                        .map(|(b, a)| f64::from(b - a))
                                        .collect()
                                });
                                // With a corner open the gap starts from zero there.
                                let (zero, name) = match &gap_from {
                                    Some((pct, turn)) if !gap.is_empty() => (
                                        gap[(pct * (gap.len() - 1) as f64).round() as usize],
                                        format!("Gap B − A from {turn} (s)"),
                                    ),
                                    _ => (0.0, "Gap B − A (s)".to_string()),
                                };
                                let gap: Vec<f64> = gap.iter().map(|g| g - zero).collect();
                                plot_difference(
                                    ui,
                                    "p_gap",
                                    name,
                                    true,
                                    link_group,
                                    set_bounds,
                                    0.2,
                                    &gap,
                                    track_len,
                                    &mut hovered_x,
                                );
                            }

                            if let Some(x) = hovered_x {
                                new_cursor_meters = Some(x.clamp(0.0, track_len));
                            }
                        });
                    }

                    ui.add_space(10.0);

                    // Stint Pace Strip
                    panel_frame().show(ui, |ui| {
                        ui.label(
                            RichText::new("Stint pace (clean laps vs theoretical best)")
                                .strong()
                                .size(13.5)
                                .color(INK_COLOR),
                        );
                        Plot::new("plot_pace")
                            .height(105.0)
                            .x_axis_label("Lap")
                            .show(ui, |plot_ui| {
                                if let Some(theo) = self.cached_theo_best {
                                    plot_ui.hline(
                                        HLine::new(theo)
                                            .name("Theoretical best")
                                            .color(GAIN_GREEN)
                                            .style(egui_plot::LineStyle::Dashed { length: 6.0 }),
                                    );
                                }
                                let clean_line: PlotPoints = analysis
                                    .laps
                                    .iter()
                                    .filter(|l| l.is_clean && l.lap_number != G61_LAP)
                                    .map(|l| [l.lap_number as f64, l.lap_time_sec])
                                    .collect();
                                plot_ui.line(
                                    Line::new(clean_line)
                                        .name("Clean laps")
                                        .color(INK_COLOR)
                                        .width(1.6),
                                );
                                let pts: Vec<PlotPoint> = analysis
                                    .laps
                                    .iter()
                                    .filter(|l| l.is_clean && l.lap_number != G61_LAP)
                                    .map(|l| PlotPoint::new(l.lap_number as f64, l.lap_time_sec))
                                    .collect();
                                plot_ui.points(
                                    Points::new(PlotPoints::Owned(pts))
                                        .name("Lap")
                                        .color(REF_BLUE)
                                        .radius(4.0),
                                );
                            });
                    });
                });
            });

        if reset_zoom_clicked {
            if let Some(ref session) = self.session {
                self.active_segment_id = None;
                self.pending_x_bounds = Some([0.0, session.analysis.meta.track_length_meters]);
            }
        }
        if let Some(cm) = new_cursor_meters {
            self.cursor_meters = Some(cm);
        }
    }
}

impl eframe::App for StintDebriefApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.render_ui(ctx);
    }
}

/// The same for every chart, so a spot on the track is at the same x in all of them.
const Y_AXIS_WIDTH: f32 = 48.0;

/// Turn names above the charts, moving and zooming with them.
fn plot_turn_labels(
    ui: &mut egui::Ui,
    link_group: egui::Id,
    set_bounds: Option<[f64; 2]>,
    segments: &[CornerSegment],
    track_len: f64,
) {
    Plot::new("p_turns")
        .height(16.0)
        .link_axis(link_group, [true, false])
        .show_axes([false, true])
        .y_axis_min_width(Y_AXIS_WIDTH)
        .y_axis_formatter(|_, _| String::new())
        .show_grid(false)
        .show_background(false)
        .show_x(false)
        .show_y(false)
        .allow_boxed_zoom(false)
        .allow_drag(false)
        .allow_zoom(false)
        .allow_scroll(false)
        .allow_double_click_reset(false)
        .show(ui, |plot_ui| {
            if let Some([x0, x1]) = set_bounds {
                plot_ui.set_plot_bounds(PlotBounds::from_min_max([x0, 0.0], [x1, 1.0]));
            }
            let m_per_px = plot_ui.transform().dvalue_dpos()[0];
            let mut free_from = f64::NEG_INFINITY;
            let mut in_order: Vec<&CornerSegment> = segments.iter().collect();
            in_order.sort_by(|a, b| a.apex_pct.total_cmp(&b.apex_pct));
            for s in in_order {
                let x = s.apex_pct * track_len;
                let half = s.label.chars().count() as f64 * 3.6 * m_per_px;
                if x - half < free_from {
                    continue;
                }
                free_from = x + half + 4.0 * m_per_px;
                plot_ui.text(
                    egui_plot::Text::new(
                        PlotPoint::new(x, 0.5),
                        RichText::new(&s.label).size(11.0),
                    )
                    .color(INK_MUTED),
                );
            }
        });
}

/// Fits the speed plot vertically to the visible laps and envelope without clipping fast cars or hairpins.
fn speed_y_bounds(
    ref_l: &ResampledLap,
    comp_lap: Option<&ResampledLap>,
    envelope: Option<&StintEnvelope>,
) -> [f64; 2] {
    let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
    for &v in ref_l
        .speed_kph
        .iter()
        .chain(comp_lap.iter().flat_map(|cl| cl.speed_kph.iter()))
    {
        if v.is_finite() {
            lo = lo.min(v as f64);
            hi = hi.max(v as f64);
        }
    }
    if let Some(env) = envelope {
        for (&mn, &mx) in env.speed_min.iter().zip(&env.speed_max) {
            if mn.is_finite() {
                lo = lo.min(mn as f64);
            }
            if mx.is_finite() {
                hi = hi.max(mx as f64);
            }
        }
    }
    if lo.is_finite() && hi.is_finite() && hi > lo {
        let pad = ((hi - lo) * 0.06).max(5.0);
        [(lo - pad).max(0.0), hi + pad]
    } else {
        [40.0, 280.0]
    }
}

/// Keeps y fitted to `[y0, y1]`, preserving the linked x bounds when `set_bounds` is `None`.
fn fit_y_bounds(plot_ui: &mut egui_plot::PlotUi, set_bounds: Option<[f64; 2]>, [y0, y1]: [f64; 2]) {
    let h = y1 - y0;
    if !(y0.is_finite() && y1.is_finite() && h > 0.0) {
        return;
    }
    if let Some([x0, x1]) = set_bounds {
        plot_ui.set_plot_bounds(PlotBounds::from_min_max([x0, y0], [x1, y1]));
        return;
    }
    let now = plot_ui.plot_bounds();
    if now.height().is_finite()
        && now.height() > 0.0
        && (now.min()[1] - y0).abs().max((now.max()[1] - y1).abs()) > h * 0.001
    {
        // Only y: x belongs to the linked charts.
        let mid = now.center();
        let target_mid = 0.5 * (y0 + y1);
        plot_ui.translate_bounds(egui::vec2(0.0, (target_mid - mid.y) as f32));
        plot_ui.zoom_bounds(
            egui::vec2(1.0, (now.height() / h) as f32),
            PlotPoint::new(mid.x, target_mid),
        );
        plot_ui.ctx().request_repaint();
    }
}

/// Keeps y symmetric around zero: at least `floor`, more when `peak` of the visible x needs it.
fn fit_symmetric_y(
    plot_ui: &mut egui_plot::PlotUi,
    set_bounds: Option<[f64; 2]>,
    floor: f64,
    peak: impl Fn(f64, f64) -> f64,
) {
    let now = plot_ui.plot_bounds();
    let [x0, x1] = set_bounds.unwrap_or([now.min()[0], now.max()[0]]);
    let y = (peak(x0, x1) * 1.05).max(floor);
    fit_y_bounds(plot_ui, set_bounds, [-y, y]);
}

/// Zero and one round value each way, so a low chart still shows its scale.
fn symmetric_marks(input: egui_plot::GridInput) -> Vec<egui_plot::GridMark> {
    let top = input.bounds.1 * 0.95;
    if !(top.is_finite() && top > 0.0) {
        return Vec::new();
    }
    let decade = 10f64.powf(top.log10().floor());
    let step = [5.0, 2.0, 1.0]
        .into_iter()
        .map(|m| m * decade)
        .find(|s| *s <= top)
        .unwrap_or(decade);
    [-step, 0.0, step]
        .map(|value| egui_plot::GridMark {
            value,
            step_size: step,
        })
        .to_vec()
}

/// The parts of the brake trace where ABS was working.
fn plot_abs(plot_ui: &mut egui_plot::PlotUi, lap: &ResampledLap, name: &str, track_len: f64) {
    let Some(on) = &lap.abs_active else { return };
    let last = (lap.bins - 1) as f64;
    let mut b = 0;
    while b < lap.bins {
        if !on[b] {
            b += 1;
            continue;
        }
        let from = b;
        while b < lap.bins && on[b] {
            b += 1;
        }
        let pts: PlotPoints = (from..(b + 1).min(lap.bins))
            .map(|i| [i as f64 / last * track_len, f64::from(lap.brake_pct[i])])
            .collect();
        plot_ui.line(Line::new(pts).name(name).color(ABS_AMBER).width(2.6));
    }
}

/// One line around zero: how far lap B is from lap A at each point. `values` may be empty.
#[allow(clippy::too_many_arguments)]
fn plot_difference(
    ui: &mut egui::Ui,
    id: &str,
    name: String,
    x_axis: bool,
    link_group: egui::Id,
    set_bounds: Option<[f64; 2]>,
    floor: f64,
    values: &[f64],
    track_len: f64,
    hovered_x: &mut Option<f64>,
) {
    let x_m = |b: usize| b as f64 / (values.len() - 1) as f64 * track_len;
    let mut plot = Plot::new(id.to_string())
        .height(if x_axis { 108.0 } else { 86.0 })
        .custom_y_axes(vec![egui_plot::AxisHints::new_y()
            .label_spacing(egui::Rangef::new(10.0, 14.0))
            .formatter(|m, _| format!("{}", (m.value * 1000.0).round() / 1000.0))]);
    if x_axis {
        plot = plot.x_axis_label("Distance (m)");
    }
    plot.link_axis(link_group, [true, false])
        .link_cursor(link_group, [true, false])
        .show_axes([x_axis, true])
        .y_axis_min_width(Y_AXIS_WIDTH)
        .y_grid_spacer(symmetric_marks)
        .allow_boxed_zoom(false)
        .allow_drag(false)
        .allow_zoom([true, false])
        .allow_scroll([true, false])
        .allow_double_click_reset(false)
        .show(ui, |plot_ui| {
            drag_select_zoom(plot_ui);
            plot_ui.hline(HLine::new(0.0).color(BORDER_COLOR));
            fit_symmetric_y(plot_ui, set_bounds, floor, |x0, x1| {
                (0..values.len())
                    .filter(|b| (x0..=x1).contains(&x_m(*b)))
                    .map(|b| values[b].abs())
                    .fold(0.0, f64::max)
            });
            let pts: PlotPoints = (0..values.len()).map(|b| [x_m(b), values[b]]).collect();
            plot_ui.line(Line::new(pts).name(name).color(COMP_ORANGE).width(1.8));
            if let Some(p) = plot_ui.pointer_coordinate() {
                *hovered_x = Some(p.x);
            }
        });
}

const NO_BALANCE: &str =
    "Needs a measured yaw rate, lateral g and enough cornering in the recording";

fn has_balance(lap: Option<&ResampledLap>) -> bool {
    lap.is_some_and(|l| l.balance_deg.is_some())
}

#[allow(clippy::too_many_arguments)]
fn plot_dual_channel(
    ui: &mut egui::Ui,
    id: &str,
    name: &str,
    height: f32,
    link_group: egui::Id,
    set_bounds: Option<[f64; 2]>,
    y_bounds: [f64; 2],
    fit_y: bool,
    ref_l: &ResampledLap,
    comp_lap: Option<&ResampledLap>,
    track_len: f64,
    get_vec: impl Fn(&ResampledLap) -> &[f32],
    col_a: Color32,
    col_b: Color32,
    hovered_x: &mut Option<f64>,
) {
    let x_m = |b: usize, bins: usize| (b as f64 / (bins - 1) as f64) * track_len;
    let mut plot = Plot::new(id);
    if fit_y {
        plot = plot.y_grid_spacer(symmetric_marks);
    }
    plot.height(height)
        .link_axis(link_group, [true, false])
        .link_cursor(link_group, [true, false])
        .show_axes([false, true])
        .y_axis_min_width(Y_AXIS_WIDTH)
        .allow_boxed_zoom(false)
        .allow_drag(false)
        .allow_zoom([true, false])
        .allow_scroll([true, false])
        .allow_double_click_reset(false)
        .show(ui, |plot_ui| {
            drag_select_zoom(plot_ui);
            if fit_y {
                fit_symmetric_y(plot_ui, set_bounds, y_bounds[1], |x0, x1| {
                    std::iter::once(ref_l)
                        .chain(comp_lap)
                        .flat_map(|l| {
                            get_vec(l)
                                .iter()
                                .enumerate()
                                .filter(|(b, _)| (x0..=x1).contains(&x_m(*b, l.bins)))
                        })
                        .map(|(_, v)| f64::from(v.abs()))
                        .fold(0.0, f64::max)
                });
            } else if let Some([x0, x1]) = set_bounds {
                plot_ui.set_plot_bounds(PlotBounds::from_min_max(
                    [x0, y_bounds[0]],
                    [x1, y_bounds[1]],
                ));
            }
            if y_bounds[0] < 0.0 && y_bounds[1] > 0.0 {
                plot_ui.hline(HLine::new(0.0).color(BORDER_COLOR));
            }
            // Empty when the lap doesn't have this channel.
            let pa: PlotPoints = get_vec(ref_l)
                .iter()
                .enumerate()
                .map(|(b, v)| [x_m(b, ref_l.bins), f64::from(*v)])
                .collect();
            plot_ui.line(
                Line::new(pa)
                    .name(format!("A {}", name))
                    .color(col_a)
                    .width(1.5),
            );
            if let Some(cl) = comp_lap {
                let pb: PlotPoints = get_vec(cl)
                    .iter()
                    .enumerate()
                    .map(|(b, v)| [x_m(b, cl.bins), f64::from(*v)])
                    .collect();
                plot_ui.line(
                    Line::new(pb)
                        .name(format!("B {}", name))
                        .color(col_b)
                        .width(1.7),
                );
            }
            if id == "p_brake" {
                plot_abs(plot_ui, ref_l, "A ABS", track_len);
                if let Some(b) = comp_lap {
                    plot_abs(plot_ui, b, "B ABS", track_len);
                }
            }
            if let Some(p) = plot_ui.pointer_coordinate() {
                *hovered_x = Some(p.x);
            }
        });
}

fn lap_label_text(analysis: &DebriefAnalysis, lap_num: i32) -> String {
    let tag = if lap_num == G61_LAP {
        "G61".to_string()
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
            "{} — {}{}",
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

fn set_conditions(lap: &mut LapSummary, (track_temp, fuel): Conditions) {
    lap.track_temp_c = track_temp.map(|v| v as f32);
    lap.fuel_start_liters = fuel.filter(|f| *f > 0.0).map(|v| v as f32);
}

/// " · 28 °C · 12 L": track temperature and fuel of a Garage 61 lap, as far as known.
fn lap_conditions(lap: &G61LapSummary) -> String {
    let part =
        |v: Option<f64>, unit: &str| v.map_or(String::new(), |v| format!(" · {v:.0} {unit}"));
    part(lap.track_temp_c, "°C") + &part(lap.fuel_liters.filter(|f| *f > 0.0), "L")
}

/// B against A: where the time went, then what was done differently.
fn corner_lines(c: &CornerCompare) -> Vec<String> {
    let t = |v: f64| format_delta(Some(v), 2);
    let shift = |what: &str, m: Option<f64>| match m?.round() {
        // One chart point is 3-7 m on most tracks; less than that isn't a difference.
        m if m.abs() < 5.0 => Some(format!("{what} same point")),
        m => Some(format!(
            "{what} {:.0} m {}",
            m.abs(),
            if m > 0.0 { "later" } else { "earlier" }
        )),
    };
    let mut lines = vec![format!(
        "B − A: entry {} · exit {} · straight after {}",
        t(c.entry_sec),
        t(c.exit_sec),
        t(c.straight_sec)
    )];
    let pedals = [shift("Brake", c.brake_m), shift("Throttle", c.throttle_m)];
    if pedals.iter().any(Option::is_some) {
        lines.push(pedals.into_iter().flatten().collect::<Vec<_>>().join(" · "));
    }
    lines.push(format!(
        "Speed: min {:+.1} · exit {:+.1} km/h",
        c.min_speed_kph, c.exit_speed_kph
    ));
    if let Some(wider) = c.wider_m {
        let [entry, apex, exit] = wider.map(|m| match m {
            m if m.abs() < 0.3 => "same".to_string(),
            m if m > 0.0 => format!("{m:.1} m wider"),
            m => format!("{:.1} m tighter", -m),
        });
        lines.push(format!("Line: entry {entry} · apex {apex} · exit {exit}"));
    }
    // 0 is neutral, or a file without gears.
    if c.gear.0 != c.gear.1 && c.gear.0 != 0 && c.gear.1 != 0 {
        lines.push(format!("Gear: A {} · B {}", c.gear.0, c.gear.1));
    }
    if let Some((a, b)) = c.abs_sec.filter(|(a, b)| a.max(*b) >= 0.05) {
        lines.push(format!("ABS: A {a:.1}s · B {b:.1}s"));
    }
    lines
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

fn draw_telemetry_track_map(
    ui: &mut egui::Ui,
    outline: &[TrackPoint2D],
    lap: Option<&ResampledLap>,
    mode: TrackTraceMode,
    notable_balance: f32,
    thr_col: Color32,
    brk_col: Color32,
    active_seg: Option<&CornerSegment>,
    cursor_pct: Option<f64>,
) {
    let size = Vec2::new(ui.available_width().min(260.0), 178.0);
    let (rect, _resp) = ui.allocate_exact_size(size, egui::Sense::hover());
    let painter = ui.painter_at(rect);
    let pad = 10.0;
    let inner = (rect.width().min(rect.height()) - pad * 2.0).max(40.0);
    let ox = rect.left() + (rect.width() - inner) * 0.5;
    let oy = rect.top() + (rect.height() - inner) * 0.5;
    let to_pos = |p: &TrackPoint2D| egui::pos2(ox + p.x * inner, oy + p.y * inner);

    if outline.len() >= 2 {
        // Draw colored telemetry ribbon per track segment
        for w in outline.windows(2) {
            let p0 = to_pos(&w[0]);
            let p1 = to_pos(&w[1]);
            let col = if let Some(l) = lap {
                let bin = ((w[0].pct.clamp(0.0, 1.0)) * (l.bins - 1) as f64).round() as usize;
                match mode {
                    TrackTraceMode::Pedals => {
                        if l.brake_pct[bin] > 8.0 {
                            brk_col
                        } else if l.throttle_pct[bin] > 65.0 {
                            thr_col
                        } else {
                            Color32::from_rgb(0x52, 0x5E, 0x6B)
                        }
                    }
                    TrackTraceMode::Balance => {
                        let bal = l.balance_deg.as_ref().map_or(0.0, |v| v[bin]);
                        if bal > notable_balance {
                            COMP_ORANGE
                        } else if bal < -notable_balance {
                            REF_BLUE
                        } else {
                            Color32::from_rgb(0x47, 0x52, 0x5E)
                        }
                    }
                    TrackTraceMode::Rpm => {
                        let norm = ((l.rpm[bin] - 4000.0) / 4500.0).clamp(0.0, 1.0);
                        Color32::from_rgb(
                            (60.0 + norm * 195.0) as u8,
                            (180.0 - norm * 90.0) as u8,
                            110,
                        )
                    }
                    TrackTraceMode::YawRate => {
                        let norm = (l.yaw_rate_deg_s[bin].abs() / 30.0).clamp(0.0, 1.0);
                        Color32::from_rgb(
                            (70.0 + norm * 185.0) as u8,
                            (120.0 + norm * 30.0) as u8,
                            (220.0 - norm * 140.0) as u8,
                        )
                    }
                }
            } else {
                Color32::from_rgb(0x3D, 0x48, 0x54)
            };
            painter.line_segment([p0, p1], Stroke::new(4.2, col));
        }
    }

    if let Some(seg) = active_seg {
        let seg_pts: Vec<egui::Pos2> = outline
            .iter()
            .filter(|p| p.pct >= seg.start_pct && p.pct <= seg.end_pct)
            .map(to_pos)
            .collect();
        if seg_pts.len() >= 2 {
            painter.add(egui::Shape::line(seg_pts, Stroke::new(6.0, INK_COLOR)));
        }
    }

    if let Some(cp) = cursor_pct {
        if let Some(best) = outline
            .iter()
            .min_by(|a, b| (a.pct - cp).abs().total_cmp(&(b.pct - cp).abs()))
        {
            let pos = to_pos(best);
            painter.circle_filled(pos, 5.5, COMP_ORANGE);
            painter.circle_stroke(pos, 5.5, Stroke::new(1.6, INK_COLOR));
        }
    }
}

fn apply_pitwall_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG_COLOR;
    visuals.window_fill = SURFACE_COLOR;
    visuals.faint_bg_color = SUBTLE_COLOR;
    visuals.extreme_bg_color = Color32::from_rgb(0x09, 0x0B, 0x0D);
    visuals.widgets.noninteractive.bg_fill = SURFACE_COLOR;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER_COLOR);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, INK_COLOR);
    visuals.widgets.inactive.bg_fill = SUBTLE_COLOR;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER_COLOR);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(0x23, 0x2B, 0x33);
    visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(0x4E, 0x8B, 0xFF, 55);
    visuals.selection.stroke = Stroke::new(1.0, REF_BLUE);
    ctx.set_visuals(visuals);
}

const DRAG_ZOOM_START: &str = "drag_zoom_start";
const DRAG_ZOOM_REQ: &str = "drag_zoom_req";

/// Garage 61-style zoom on every distance chart: drag across a stretch of track to zoom
/// all linked charts to it, double-click to go back to the full lap.
fn drag_select_zoom(plot_ui: &mut egui_plot::PlotUi) {
    let resp = plot_ui.response().clone();
    let ctx = plot_ui.ctx().clone();
    let start_id = egui::Id::new(DRAG_ZOOM_START);
    let req_id = egui::Id::new(DRAG_ZOOM_REQ);
    let pointer_x = plot_ui.pointer_coordinate().map(|p| p.x);

    if resp.double_clicked() {
        ctx.data_mut(|d| d.insert_temp(req_id, [0.0, f64::MAX]));
        return;
    }
    if resp.drag_started_by(egui::PointerButton::Primary) {
        if let Some(x) = pointer_x {
            ctx.data_mut(|d| d.insert_temp(start_id, [x, x]));
        }
    }
    let Some([x0, last]) = ctx.data(|d| d.get_temp::<[f64; 2]>(start_id)) else {
        return;
    };
    if !(resp.dragged() || resp.drag_stopped()) {
        return;
    }
    let x1 = pointer_x.unwrap_or(last);
    ctx.data_mut(|d| d.insert_temp(start_id, [x0, x1]));
    if resp.drag_stopped() {
        ctx.data_mut(|d| d.remove_temp::<[f64; 2]>(start_id));
        if (x1 - x0).abs() > 5.0 {
            ctx.data_mut(|d| d.insert_temp(req_id, [x0.min(x1), x0.max(x1)]));
        }
        return;
    }
    let b = plot_ui.plot_bounds();
    let (y0, y1) = (b.min()[1], b.max()[1]);
    plot_ui.polygon(
        egui_plot::Polygon::new(egui_plot::PlotPoints::from(vec![
            [x0, y0],
            [x1, y0],
            [x1, y1],
            [x0, y1],
        ]))
        .fill_color(Color32::from_rgba_unmultiplied(0xFF, 0xCF, 0x77, 28))
        .stroke(egui::Stroke::new(
            1.0,
            Color32::from_rgba_unmultiplied(0xFF, 0xCF, 0x77, 120),
        )),
    );
}
