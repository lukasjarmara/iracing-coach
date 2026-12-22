//! The 60 Hz coaching engine shared by live and replay modes:
//! beeps first (zero lag), then lap recording, live delta, radio delivery and a short
//! `LiveState` update for the overlay.

use crate::beeps::{BeepEvent, BeepMark, BeepPlayer, BeepScheduler, CueFilter};
use crate::config::Config;
use crate::debrief::ibt::format_lap_time;
use crate::garage61::{write_atomic, Garage61Client, RateLimited};
use crate::irsdk::{IrsdkEvent, IrsdkReader, LiveSample, SessionInfo};
use crate::nim::{can_deliver, speak_async, DeliveryContext, NimCoach, RadioCall};
use crate::overlay::{lock, NextCueHud, SharedState, TracePoint};
use crate::telemetry::{
    build_cues, compare_laps, cue_windows, detect_corners, estimate_track_length_m, lap_csv,
    load_g61_csv, validate_reference_coverage, Corner, CornerCue, LapComparison, RefLookup, Sample,
};
use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Cooperative shutdown flag shared by the overlay (main thread) and the telemetry worker.
pub type Shutdown = Arc<AtomicBool>;

fn stopping(flag: &Shutdown) -> bool {
    flag.load(Ordering::Relaxed)
}

/// Sleep up to `d`, waking early (within ~25 ms) when shutdown is requested.
pub fn sleep_interruptible(d: Duration, flag: &Shutdown) {
    let start = Instant::now();
    while !stopping(flag) {
        let remaining = d.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return;
        }
        std::thread::sleep(remaining.min(Duration::from_millis(25)));
    }
}

/// A loaded reference lap with everything derived from it.
#[derive(Debug, Clone)]
pub struct Reference {
    pub samples: Arc<Vec<Sample>>,
    /// Every corner (Turn 1..N) detected from LatAccel (empty without that channel).
    pub corners: Vec<Corner>,
    /// Brake / brush / lift cues in lap order, each tied to its Turn.
    pub cues: Vec<CornerCue>,
    pub lookup: Arc<RefLookup>,
    pub track_length_m: f64,
    pub source: String,
    /// Found on Garage 61 by the coach, not picked by the driver: a fast dry lap.
    pub automatic: bool,
}

/// Laps of one track come out within about 2% of its length.
const TRACK_LENGTH_TOLERANCE: f64 = 0.1;

/// False when the lap in `csv` is from a track of another length.
pub fn fits_track(csv: &Path, hz: f64, track_length_m: Option<f64>) -> bool {
    let Some(track) = track_length_m.filter(|l| *l > 100.0) else {
        return true;
    };
    // An unreadable lap gets its own error where it is loaded.
    load_g61_csv(csv, hz).map_or(true, |lap| {
        (estimate_track_length_m(&lap) / track - 1.0).abs() <= TRACK_LENGTH_TOLERANCE
    })
}

impl Reference {
    /// `turns` are the known turns of this car and track; without them the lap's own are used.
    pub fn from_samples(
        samples: Vec<Sample>,
        track_length_m: Option<f64>,
        cfg: &Config,
        source: &str,
        turns: Option<Vec<Corner>>,
    ) -> Result<Self> {
        validate_reference_coverage(&samples)?;
        let len = track_length_m
            .filter(|l| l.is_finite() && *l > 100.0)
            .unwrap_or_else(|| estimate_track_length_m(&samples));
        let corners = turns.unwrap_or_else(|| detect_corners(&samples, cfg.corner_min_lat_g));
        // Lifts are always detected (they also feed the radio quiet zone and the
        // comparison); `include_lift_zones` only decides whether they beep.
        let cues = build_cues(&samples, &corners, cfg.min_brake_pct, cfg.min_gap_pct, true);
        let lookup = RefLookup::build(&samples, len)
            .ok_or_else(|| anyhow!("reference lap has too few samples"))?;
        Ok(Reference {
            samples: Arc::new(samples),
            corners,
            cues,
            lookup: Arc::new(lookup),
            track_length_m: len,
            source: source.to_string(),
            automatic: false,
        })
    }

    pub fn load(
        path: &Path,
        track_length_m: Option<f64>,
        cfg: &Config,
        turns: Option<Vec<Corner>>,
    ) -> Result<Self> {
        let samples = load_g61_csv(path, cfg.sample_hz)?;
        Self::from_samples(
            samples,
            track_length_m,
            cfg,
            &path.display().to_string(),
            turns,
        )
    }

    pub fn describe(&self) -> String {
        let mut s = format!(
            "Reference {} | lap {:.3}s | track ~{:.0} m | {} turns | {} cues\n",
            self.source,
            self.lookup.lap_time_s,
            self.track_length_m,
            self.corners.len(),
            self.cues.len()
        );
        if self.corners.is_empty() {
            s.push_str("  (no LatAccel channel: turns numbered from the braking points)\n");
        }
        for c in &self.cues {
            s.push_str(&format!(
                "  Turn {:<2} {:5.1}% (~{:5.0} m) | {:<5} | peak brake {:3.0}% | G{}\n",
                c.turn,
                c.start_pct * 100.0,
                c.start_pct * self.track_length_m,
                c.kind.label(),
                c.peak_brake_pct,
                c.target_gear,
            ));
        }
        s
    }
}

/// The lap picked in the app for this exact car and track (written by the debrief).
pub fn chosen_reference_path(cache_dir: &Path, car_id: i32, track_id: i32) -> PathBuf {
    cache_dir.join(format!("chosen_car_{car_id}__track_{track_id}.csv"))
}

/// The driver's own best lap for this exact car and track, saved by the live coach. Wet laps
/// are kept apart: dry braking points are no use in the rain.
pub fn own_lap_path(cache_dir: &Path, (car_id, track_id): (i32, i32), wet: bool) -> PathBuf {
    let wet = if wet { "__wet" } else { "" };
    cache_dir.join(format!("own_car_{car_id}__track_{track_id}{wet}.csv"))
}

fn turns_path(cache_dir: &Path, (car_id, track_id): (i32, i32)) -> PathBuf {
    cache_dir.join(format!("turns_car_{car_id}__track_{track_id}.json"))
}

/// The turns found the first time this car was seen on this track. A slight kink counts as a
/// turn on one lap and not on the next; numbering every lap by one list keeps T6 the same turn
/// for the beeps, the radio and the debrief.
pub fn load_turns(cache_dir: &Path, combo: (i32, i32)) -> Option<Vec<Corner>> {
    let text = std::fs::read_to_string(turns_path(cache_dir, combo)).ok()?;
    let turns: Vec<Corner> = serde_json::from_str(&text).ok()?;
    let on_track = turns
        .iter()
        .flat_map(|c| [c.start_pct, c.apex_pct, c.end_pct])
        .all(|pct| (0.0..=1.0).contains(&pct));
    (on_track && !turns.is_empty()).then_some(turns)
}

pub fn save_turns(cache_dir: &Path, combo: (i32, i32), turns: &[Corner]) {
    if turns.is_empty() {
        return;
    }
    let saved = serde_json::to_vec(turns)
        .map_err(Into::into)
        .and_then(|json| write_atomic(&turns_path(cache_dir, combo), &json));
    if let Err(e) = saved {
        eprintln!("[REF] could not save the turn numbers: {e:#}");
    }
}

/// Resolve the reference CSV: `--ref` > the lap picked in the app for this combo > config
/// `reference_csv` > Garage 61 cache/download for the exact iRacing `(car_id, track_id)` combo.
pub fn resolve_reference(
    cfg: &Config,
    cli_ref: Option<&Path>,
    combo: Option<(i32, i32)>,
    track_len: Option<f64>,
) -> Result<Reference> {
    let garage61 = Garage61Client::new(&cfg.garage61_token, &cfg.cache_dir);
    resolve_reference_with_client(cfg, cli_ref, combo, track_len, &garage61)
}

fn resolve_reference_with_client(
    cfg: &Config,
    cli_ref: Option<&Path>,
    combo: Option<(i32, i32)>,
    track_len: Option<f64>,
    garage61: &Garage61Client,
) -> Result<Reference> {
    let chosen = combo
        .map(|(car, track)| chosen_reference_path(Path::new(&cfg.cache_dir), car, track))
        .filter(|p| p.is_file());
    let file_name = |p: &Path| {
        p.file_stem().map_or_else(
            || p.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        )
    };
    let mut automatic = false;
    let (path, source): (PathBuf, String) = if let Some(p) = cli_ref {
        (p.to_path_buf(), file_name(p))
    } else if let Some(p) = chosen {
        let label = std::fs::read_to_string(p.with_extension("txt"))
            .unwrap_or_else(|_| "the lap you picked".into());
        (p, label)
    } else if let Some(p) = cfg
        .reference_csv
        .as_deref()
        .filter(|p| !p.trim().is_empty())
        // One lap for every track: it is only of use on its own.
        .filter(|p| fits_track(Path::new(p), cfg.sample_hz, track_len))
    {
        (PathBuf::from(p), file_name(Path::new(p)))
    } else if let Some((car_id, track_id)) = combo {
        let path = garage61.get_reference_csv(
            car_id,
            track_id,
            cfg.g61_target_rank,
            cfg.g61_max_age,
            cfg.sample_hz,
        )?;
        automatic = true;
        (path, "a Garage 61 lap".into())
    } else {
        bail!("iRacing did not report CarID/TrackID yet");
    };
    let cache_dir = Path::new(&cfg.cache_dir);
    let turns = combo.and_then(|c| load_turns(cache_dir, c));
    let known = turns.is_some();
    let mut r = Reference::load(&path, track_len, cfg, turns)?;
    r.source = source;
    r.automatic = automatic;
    if let Some(combo) = combo.filter(|_| !known) {
        save_turns(cache_dir, combo, &r.corners);
    }
    Ok(r)
}

/// Same as `resolve_reference` but on a background thread (downloads never stall beeps).
fn resolve_reference_async(
    cfg: Config,
    cli_ref: Option<PathBuf>,
    combo: (i32, i32),
    track_len: Option<f64>,
    garage61: Garage61Client,
) -> Receiver<Result<Reference>> {
    let (tx, rx) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("reference".into())
        .spawn(move || {
            let _ = tx.send(resolve_reference_with_client(
                &cfg,
                cli_ref.as_deref(),
                Some(combo),
                track_len,
                &garage61,
            ));
        });
    if let Err(e) = spawned {
        let (tx2, rx2) = mpsc::channel();
        let _ = tx2.send(Err(anyhow!("could not spawn reference thread: {e}")));
        return rx2;
    }
    rx
}

/// First retry delay after a failed reference lookup.
const RETRY_BASE: Duration = Duration::from_secs(15);
/// Retry delays double per failure up to this bound.
const RETRY_MAX: Duration = Duration::from_secs(10 * 60);

/// Bounded exponential backoff: 15 s, 30 s, 60 s, ... capped at 10 min.
pub fn retry_backoff(failures: u32) -> Duration {
    let shift = failures.saturating_sub(1).min(16);
    RETRY_BASE.saturating_mul(1u32 << shift).min(RETRY_MAX)
}

/// Reference resolution state for the current iRacing combo.
#[derive(Debug)]
pub enum RefState {
    /// Lookup not started yet (or due again).
    Idle,
    Pending {
        result: Receiver<Result<Reference>>,
        prior_failures: u32,
    },
    Resolved,
    Failed {
        failures: u32,
        failed_at: Instant,
        wait: Duration,
    },
}

/// Tracks which `(car_id, track_id)` is loaded and when a failed lookup may be retried.
/// A failure never sticks: it is retried with backoff (honoring `Retry-After` on 429)
/// and everything is forgotten when iRacing disconnects.
#[derive(Debug)]
pub struct ComboTracker {
    pub key: Option<(i32, i32)>,
    pub track_len: Option<f64>,
    pub state: RefState,
}

impl Default for ComboTracker {
    fn default() -> Self {
        ComboTracker {
            key: None,
            track_len: None,
            state: RefState::Idle,
        }
    }
}

impl ComboTracker {
    /// New session info. Returns true when the combo changed (caller drops the old ref).
    pub fn observe(&mut self, key: (i32, i32), track_len: Option<f64>) -> bool {
        if self.key == Some(key) {
            self.track_len = self.track_len.or(track_len);
            return false;
        }
        *self = ComboTracker {
            key: Some(key),
            track_len,
            state: RefState::Idle,
        };
        true
    }

    /// Forget everything (iRacing disconnected).
    pub fn reset(&mut self) {
        *self = ComboTracker::default();
    }

    /// Should a lookup be started now?
    pub fn due(&self, now: Instant) -> bool {
        self.key.is_some()
            && match self.state {
                RefState::Idle => true,
                RefState::Failed {
                    failed_at, wait, ..
                } => now.saturating_duration_since(failed_at) >= wait,
                RefState::Pending { .. } | RefState::Resolved => false,
            }
    }

    fn start_lookup(&mut self, result: Receiver<Result<Reference>>) {
        let prior_failures = match self.state {
            RefState::Failed { failures, .. } => failures,
            _ => 0,
        };
        self.state = RefState::Pending {
            result,
            prior_failures,
        };
    }

    /// Record a failed lookup; returns the wait before the next attempt.
    pub fn failed(&mut self, err: &anyhow::Error, now: Instant) -> Duration {
        let failures = match self.state {
            RefState::Pending { prior_failures, .. } => prior_failures.saturating_add(1),
            RefState::Failed { failures, .. } => failures.saturating_add(1),
            _ => 1,
        };
        let mut wait = retry_backoff(failures);
        if let Some(RateLimited(ra)) = err.downcast_ref::<RateLimited>() {
            wait = wait.max(*ra);
        }
        self.state = RefState::Failed {
            failures,
            failed_at: now,
            wait,
        };
        wait
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct EngineOptions {
    /// Play audio cues.
    pub audio: bool,
    /// Generate radio calls after each lap.
    pub radio: bool,
    /// Speak radio calls (Windows TTS).
    pub tts: bool,
    /// Print cues/comparisons to the console.
    pub log: bool,
    /// Generate radio calls synchronously and deliver immediately (CLI replay).
    pub headless: bool,
}

/// The car and track the coach is in and the lap its beeps follow, for the main window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LiveCombo {
    pub car_id: i32,
    pub track_id: i32,
    pub car: String,
    /// The car's folder in iRacing's `setups`.
    #[serde(default)]
    pub car_folder: String,
    pub track: String,
    pub track_length_m: Option<f64>,
    pub beeps_from: Option<String>,
    pub lap_s: Option<f64>,
}

pub fn live_path(cache_dir: &Path) -> PathBuf {
    cache_dir.join("live.json")
}

pub fn read_live(cache_dir: &Path) -> Option<LiveCombo> {
    serde_json::from_slice(&std::fs::read(live_path(cache_dir)).ok()?).ok()
}

/// Writes what the coach is in to `path` off the engine thread; `None` removes it.
fn live_writer(path: PathBuf) -> Sender<Option<LiveCombo>> {
    let (tx, rx) = mpsc::channel::<Option<LiveCombo>>();
    let _ = std::thread::Builder::new()
        .name("live-combo".into())
        .spawn(move || {
            while let Ok(mut latest) = rx.recv() {
                while let Ok(newer) = rx.try_recv() {
                    latest = newer;
                }
                let done = match latest {
                    Some(c) => serde_json::to_vec(&c)
                        .map_err(Into::into)
                        .and_then(|json| write_atomic(&path, &json)),
                    None => match std::fs::remove_file(&path) {
                        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
                        _ => Ok(()),
                    },
                };
                if let Err(e) = done {
                    eprintln!("[live] {e:#}");
                }
            }
        });
    tx
}

/// Laps driven off pit road before a lap starts, for it to become the reference by itself:
/// the first lap after leaving the pits is on cold tyres.
const WARM_UP_LAPS: f64 = 0.5;

const NO_REFERENCE: &str = "No reference lap yet. Finish a clean lap to set one.";
/// Seconds a delivered radio call stays on the overlay.
const RADIO_SHOW_S: f64 = 12.0;
/// Seconds the time won or lost in a corner stays on the overlay.
const CORNER_SHOW_S: f64 = 4.0;

pub struct CoachEngine {
    cfg: Config,
    opts: EngineOptions,
    state: SharedState,
    player: BeepPlayer,
    scheduler: Option<BeepScheduler>,
    reference: Option<Reference>,
    /// The Garage 61 lap, put aside while the track is wet.
    dry_reference: Option<Reference>,
    /// Lap time of the reference when it is the driver's own best lap.
    own_best_s: Option<f64>,
    session_track_m: Option<f64>,
    /// `(car_id, track_id)` of the live session.
    combo: Option<(i32, i32)>,
    car_folder: String,
    /// The known turns of `combo`.
    turns: Option<Vec<Corner>>,
    wet: bool,
    nim: NimCoach,
    radio_tx: Sender<RadioCall>,
    radio_rx: Receiver<RadioCall>,
    pending_radio: Option<String>,
    /// Session time the radio call on the overlay was delivered.
    radio_at: Option<f64>,
    /// Session time the corner delta on the overlay appeared.
    corner_at: Option<f64>,
    /// Bumped on every session/reference change or disconnect.
    session_gen: u64,
    /// Bumped on every lap start or lap reset. Radio calls are only delivered during the
    /// lap they were made for (tagged `(session_gen, lap_seq)`).
    lap_seq: u64,
    lap_buf: Vec<Sample>,
    lap_start: Option<f64>,
    lap_valid: bool,
    /// Incident count at the start of the lap.
    lap_incidents: i32,
    /// The lap's start was seen, not estimated from where the telemetry began.
    lap_from_line: bool,
    /// Laps driven since the car left the pits, joined or was reset.
    driven_since_pits: f64,
    /// The lap started after `WARM_UP_LAPS` of driving.
    lap_warm: bool,
    live: Option<Sender<Option<LiveCombo>>>,
    last_pct: Option<f32>,
    last_time: Option<f64>,
    wraps: i64,
    pub last_comparison: Option<LapComparison>,
    pub cues_fired: usize,
}

impl CoachEngine {
    pub fn new(cfg: Config, opts: EngineOptions, state: SharedState) -> Self {
        let (radio_tx, radio_rx) = mpsc::channel();
        let nim = NimCoach::new(&cfg.nvidia_nim_api_key, &cfg.nvidia_nim_model);
        {
            let mut st = lock(&state);
            st.trace_seconds = f64::from(cfg.overlay.trace_seconds);
        }
        CoachEngine {
            player: BeepPlayer::new(opts.audio && cfg.enable_beeps),
            cfg,
            opts,
            state,
            scheduler: None,
            reference: None,
            dry_reference: None,
            own_best_s: None,
            session_track_m: None,
            combo: None,
            car_folder: String::new(),
            turns: None,
            wet: false,
            nim,
            radio_tx,
            radio_rx,
            pending_radio: None,
            radio_at: None,
            corner_at: None,
            session_gen: 0,
            lap_seq: 0,
            lap_buf: Vec::with_capacity(8192),
            lap_start: None,
            lap_valid: false,
            lap_incidents: 0,
            lap_from_line: false,
            driven_since_pits: 0.0,
            lap_warm: false,
            live: None,
            last_pct: None,
            last_time: None,
            wraps: 0,
            last_comparison: None,
            cues_fired: 0,
        }
    }

    pub fn reference(&self) -> Option<&Reference> {
        self.reference.as_ref()
    }

    /// The lap found for this car and track. Dry braking points are no use in the rain.
    fn use_found_lap(&mut self, r: Reference) {
        if r.automatic && self.wet {
            self.dry_reference = Some(r);
            if self.reference.is_none() {
                self.set_status(NO_REFERENCE, true);
            }
            return;
        }
        let status = {
            let st = lock(&self.state);
            format!("LIVE {} \u{b7} {}", st.track, st.car)
        };
        self.set_status(&status, true);
        self.set_reference(Some(r));
    }

    pub fn set_reference(&mut self, r: Option<Reference>) {
        self.new_session_gen();
        self.scheduler = r.as_ref().map(|r| {
            BeepScheduler::new(
                &r.cues,
                r.lookup.clone(),
                r.track_length_m,
                f64::from(self.cfg.brake_offset_m),
                CueFilter {
                    include_light: self.cfg.include_light_zones,
                    include_lift: self.cfg.include_lift_zones,
                },
            )
        });
        {
            let mut st = lock(&self.state);
            st.reference = r.as_ref().map(|r| r.lookup.clone());
            st.beep_plan = Arc::new(
                self.scheduler
                    .as_ref()
                    .map(|s| s.plan())
                    .unwrap_or_default(),
            );
            st.track_length_m = r.as_ref().map(|r| r.track_length_m).unwrap_or(0.0);
            if r.is_none() {
                st.next_cue = None;
                st.delta_s = None;
                st.corner = None;
            }
        }
        self.reference = r;
        self.own_best_s = None;
        self.publish_live();
    }

    /// Keep `cache_dir`'s `live.json` up to date for the main window.
    pub fn publish_live_in(&mut self, cache_dir: &Path) {
        self.live = Some(live_writer(live_path(cache_dir)));
    }

    fn publish_live(&self) {
        let Some(tx) = &self.live else {
            return;
        };
        let live = self.combo.map(|(car_id, track_id)| {
            let st = lock(&self.state);
            LiveCombo {
                car_id,
                track_id,
                car: st.car.clone(),
                car_folder: self.car_folder.clone(),
                track: st.track.clone(),
                track_length_m: self.session_track_m,
                beeps_from: self.reference.as_ref().map(|r| r.source.clone()),
                lap_s: self.reference.as_ref().map(|r| r.lookup.lap_time_s),
            }
        });
        let _ = tx.send(live);
    }

    /// With no other reference for this car and track, the driver's best lap so far becomes it.
    /// It is saved for the next time this car is driven here, also while another lap is followed.
    fn learn_own_lap(&mut self, lap_time_s: f64, incidents: i32) {
        if !self.lap_from_line
            || !self.lap_warm
            || !self.lap_complete()
            || incidents > self.lap_incidents
            || self.own_best_s.is_some_and(|best| lap_time_s >= best)
        {
            return;
        }
        if self.own_best_s.is_none() && self.reference.is_some() {
            self.save_if_best();
            return;
        }
        let samples = std::mem::take(&mut self.lap_buf);
        if self.turns.is_none() {
            // The debrief may have saved them since the session started.
            self.turns = self.saved_turns();
        }
        match Reference::from_samples(
            samples,
            self.session_track_m,
            &self.cfg,
            "your best lap",
            self.turns.clone(),
        ) {
            Ok(r) => {
                if let Some((path, combo)) = self.own_lap_path().zip(self.combo) {
                    let samples = r.samples.clone();
                    let cache_dir = PathBuf::from(&self.cfg.cache_dir);
                    let new_turns = self.turns.is_none().then(|| r.corners.clone());
                    // Off this thread: a slow disk must not delay beeps.
                    let _ = std::thread::Builder::new().spawn(move || {
                        if let Err(e) = write_atomic(&path, lap_csv(&samples).as_bytes()) {
                            eprintln!("[REF] could not save your best lap: {e:#}");
                        }
                        if let Some(turns) = new_turns {
                            save_turns(&cache_dir, combo, &turns);
                        }
                    });
                }
                self.keep_turns(&r);
                self.set_own_lap(r, lap_time_s);
            }
            Err(e) => eprintln!("[REF] own lap not usable: {e:#}"),
        }
    }

    /// Save the lap just driven unless the one saved earlier is as fast.
    fn save_if_best(&mut self) {
        let Some(path) = self.own_lap_path() else {
            return;
        };
        let samples = std::mem::take(&mut self.lap_buf);
        let (cfg, track_m) = (self.cfg.clone(), self.session_track_m);
        // Off this thread: reading the saved lap must not delay beeps.
        let _ = std::thread::Builder::new().spawn(move || {
            let lap = match Reference::from_samples(samples, track_m, &cfg, "", None) {
                Ok(lap) => lap,
                Err(e) => return eprintln!("[REF] own lap not usable: {e:#}"),
            };
            // A lap that is there but cannot be opened now could be the faster one.
            if let Err(e) = std::fs::File::open(&path) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    return eprintln!("[REF] your best lap could not be read: {e}");
                }
            }
            let saved = Reference::load(&path, track_m, &cfg, None);
            if saved.is_ok_and(|s| s.lookup.lap_time_s <= lap.lookup.lap_time_s) {
                return;
            }
            if let Err(e) = write_atomic(&path, lap_csv(&lap.samples).as_bytes()) {
                eprintln!("[REF] could not save your best lap: {e:#}");
            }
        });
    }

    fn saved_turns(&self) -> Option<Vec<Corner>> {
        load_turns(Path::new(&self.cfg.cache_dir), self.combo?)
    }

    fn keep_turns(&mut self, r: &Reference) {
        if self.turns.is_none() && !r.corners.is_empty() {
            self.turns = Some(r.corners.clone());
        }
    }

    fn own_lap_path(&self) -> Option<PathBuf> {
        Some(own_lap_path(
            Path::new(&self.cfg.cache_dir),
            self.combo?,
            self.wet,
        ))
    }

    fn set_own_lap(&mut self, mut r: Reference, lap_time_s: f64) {
        r.source = "your best lap".into();
        print!("{}", r.describe());
        self.set_reference(Some(r));
        self.own_best_s = Some(lap_time_s);
        let time = format_lap_time(Some(lap_time_s));
        self.set_status(&format!("LIVE \u{b7} your best lap {time}"), true);
    }

    /// Coach from the best lap saved earlier, until another reference is found.
    fn load_own_lap(&mut self) {
        self.turns = self.saved_turns();
        let Some(path) = self.own_lap_path().filter(|p| p.is_file()) else {
            return;
        };
        match Reference::load(&path, self.session_track_m, &self.cfg, self.turns.clone()) {
            Ok(r) => {
                if let (None, Some(combo)) = (&self.turns, self.combo) {
                    save_turns(Path::new(&self.cfg.cache_dir), combo, &r.corners);
                }
                self.keep_turns(&r);
                let lap_time_s = r.lookup.lap_time_s;
                self.set_own_lap(r, lap_time_s);
            }
            Err(e) => eprintln!("[REF] saved lap not usable: {e:#}"),
        }
    }

    pub fn set_status(&self, status: &str, connected: bool) {
        let mut st = lock(&self.state);
        st.status = status.to_string();
        st.connected = connected;
    }

    pub fn set_session(&mut self, si: &SessionInfo) {
        self.session_track_m = Some(f64::from(si.track_length_m));
        self.car_folder = si.car_path.clone();
        // An update can come without the IDs; the car and track are still the same.
        if let Some(combo) = si.combo().filter(|c| self.combo != Some(*c)) {
            self.combo = Some(combo);
            self.turns = None;
            self.dry_reference = None;
            self.reset_lap_tracking();
        }
        {
            let mut st = lock(&self.state);
            st.track = si.track_display_name.clone();
            st.car = si.car_screen_name.clone();
        }
        self.publish_live();
    }

    /// Lost the sim: forget lap progress, countdown state and queued radio calls.
    pub fn disconnected(&mut self, msg: &str) {
        self.reset_session_progress();
        self.combo = None;
        self.turns = None;
        self.dry_reference = None;
        self.publish_live();
        let mut st = lock(&self.state);
        st.status = msg.to_string();
        st.connected = false;
    }

    fn reset_session_progress(&mut self) {
        self.new_session_gen();
        self.reset_lap_tracking();
        self.last_time = None;
        self.wraps = 0;
        self.last_comparison = None;
        let mut st = lock(&self.state);
        st.delta_s = None;
        st.last_lap_delta_s = None;
        st.next_cue = None;
        st.last_cue = None;
        st.corner = None;
        st.radio = None;
        st.trace.clear();
        st.beeps.clear();
    }

    /// Invalidate every radio call made for an earlier session.
    fn new_session_gen(&mut self) {
        self.session_gen += 1;
        self.pending_radio = None;
    }

    /// A new lap (or a reset of the current one): calls for earlier laps are stale.
    fn new_lap_seq(&mut self) {
        self.lap_seq += 1;
        self.pending_radio = None;
    }

    /// This lap no longer counts, up to the next start/finish.
    fn drop_lap(&mut self) {
        self.new_lap_seq();
        self.lap_valid = false;
        self.lap_start = None;
        self.lap_buf.clear();
    }

    fn reset_lap_tracking(&mut self) {
        if self.last_pct.is_some() || self.lap_start.is_some() {
            self.new_lap_seq();
        }
        self.lap_buf.clear();
        self.lap_start = None;
        self.lap_valid = false;
        self.driven_since_pits = 0.0;
        self.last_pct = None;
        if let Some(s) = &mut self.scheduler {
            s.reset();
        }
    }

    fn track_len(&self) -> f64 {
        self.reference
            .as_ref()
            .map(|r| r.track_length_m)
            .unwrap_or(3000.0)
    }

    /// Process one 60 Hz telemetry frame. Returns the cue that was played, if any.
    pub fn tick(&mut self, s: &LiveSample) -> Option<BeepEvent> {
        let pct = s.lap_dist_pct;
        if !s.session_time.is_finite() {
            return None;
        }
        if self.last_time.is_some_and(|last| s.session_time < last) {
            // The sim can restart its clock while the telemetry connection remains open.
            self.reset_session_progress();
        }
        if s.wet != self.wet {
            self.wet = s.wet;
            // Half dry and half wet: no best lap for either.
            self.lap_valid = false;
            let found = self.reference.as_ref().is_some_and(|r| r.automatic);
            if found {
                self.dry_reference = self.reference.take();
            }
            if found || self.own_best_s.is_some() {
                self.set_reference(None);
                self.set_status(NO_REFERENCE, true);
            }
            if let Some(r) = self.dry_reference.take_if(|_| !s.wet) {
                self.use_found_lap(r);
            }
            if self.reference.is_none() {
                self.load_own_lap();
            }
        }
        if !s.is_on_track || !pct.is_finite() || pct < 0.0 {
            if self.last_pct.is_some() {
                self.reset_lap_tracking();
                let mut st = lock(&self.state);
                st.speed_kmh = 0.0;
                st.delta_s = None;
                st.next_cue = None;
                st.corner = None;
                st.radio = None;
                st.trace.clear();
                st.beeps.clear();
            }
            return None;
        }
        if self.last_time == Some(s.session_time) && self.last_pct == Some(pct) {
            self.lap_valid &= !(s.on_pit_road || s.neutralized);
            return None;
        }

        // Tow / reset / teleport.
        let jumped = self
            .last_pct
            .is_some_and(|last| (pct - last).abs() > 0.05 && !(last > 0.9 && pct < 0.1));

        // 1) Beeps first: nothing below can delay a cue.
        let mut cue = None;
        if let Some(sch) = &mut self.scheduler {
            if jumped || s.neutralized {
                sch.reset();
            }
            if !s.neutralized {
                if let Some(ev) = sch.update(pct, s.speed, s.session_time) {
                    if !s.on_pit_road {
                        self.player.play(ev.tone);
                        cue = Some(ev);
                    }
                }
            }
        }
        if let Some(ev) = &cue {
            self.cues_fired += 1;
            if self.opts.log {
                println!(
                    "  [BEEP] Turn {} {} ({:4.1}% | G{}) -> {} (t={:+.2}s, {:.0} m)",
                    ev.cue.turn,
                    ev.cue.kind.label(),
                    ev.cue.start_pct * 100.0,
                    ev.cue.target_gear,
                    if ev.step_s > 0.0 {
                        format!("{:.2}s", ev.step_s)
                    } else {
                        ev.tone.label().to_string()
                    },
                    ev.time_to_cue_s,
                    ev.dist_to_cue_m
                );
            }
        }

        // 2) Lap boundaries. A lap that ends neutralized does not count either.
        self.lap_valid &= !s.neutralized;
        let mut corner_done = None;
        let len = self.track_len();
        match self.last_pct {
            Some(last) if last > 0.9 && pct < 0.1 => {
                // Interpolate the S/F crossing between the previous and this sample.
                let to_line = 1.0 - f64::from(last);
                let past = f64::from(pct);
                let frac = if to_line + past > 1e-9 {
                    to_line / (to_line + past)
                } else {
                    1.0
                };
                let previous_time = self.last_time.unwrap_or(s.session_time);
                let dt = (s.session_time - previous_time).max(0.0);
                let crossing = previous_time + frac * dt;
                let corner = self.corner_delta(1.0, crossing);
                if corner.is_some() {
                    corner_done = corner;
                }
                let cmp = self.finish_lap();
                if let Some(t0) = self.lap_start {
                    self.learn_own_lap(crossing - t0, s.incidents);
                }
                self.wraps += 1;
                self.start_lap(crossing);
                self.lap_from_line = true;
                // After a spin or an off the biggest loss says nothing about the driving.
                if let Some(cmp) = cmp.filter(|_| s.incidents <= self.lap_incidents) {
                    self.dispatch_radio(cmp);
                }
            }
            _ if jumped => self.drop_lap(),
            // Not from a standstill: the time since the line is unknown there.
            None if pct < 0.02 && s.speed > 5.0 => {
                self.start_lap(s.session_time - f64::from(pct) * len / f64::from(s.speed))
            }
            _ => {}
        }
        if s.neutralized {
            // Slow on purpose. The next lap from the line counts again.
            self.drop_lap();
            let mut st = lock(&self.state);
            st.last_lap_delta_s = None;
            st.corner = None;
            st.radio = None;
            self.corner_at = None;
            self.radio_at = None;
        }
        if self.lap_buf.is_empty() {
            self.lap_incidents = s.incidents;
        }
        match self.last_pct {
            _ if s.on_pit_road || jumped => self.driven_since_pits = 0.0,
            Some(last) => {
                // Over the line, `pct` starts again from 0.
                let d = f64::from(pct - last);
                self.driven_since_pits += if d < -0.5 { d + 1.0 } else { d.max(0.0) };
            }
            None => {}
        }
        self.last_pct = Some(pct);
        self.last_time = Some(s.session_time);
        if s.on_pit_road {
            self.lap_valid = false;
        }

        // 3) Record the lap + live delta.
        let elapsed = self.lap_start.map(|t0| s.session_time - t0);
        if let (Some(e), true) = (elapsed, self.lap_valid) {
            self.lap_buf.push(Sample {
                dist: f64::from(pct),
                speed_ms: s.speed,
                brake: s.brake,
                throttle: s.throttle,
                steer_rad: s.steering_wheel_angle,
                gear: s.gear,
                lat_accel: s.lat_accel,
                abs_active: Some(s.abs_active),
                elapsed_s: e,
            });
        }
        // `elapsed_at` clamps at 1.0 (full lap time) instead of wrapping to 0.0.
        let delta = match (elapsed, &self.reference) {
            (Some(e), Some(r)) => Some(e - r.lookup.elapsed_at(f64::from(pct))),
            _ => None,
        };

        if corner_done.is_none() {
            corner_done = self.corner_delta(f64::from(pct), s.session_time);
        }

        // 4) Radio: accept calls for THIS session + lap only; deliver on track, off pit
        // road, on a straight, traffic clear, off the brakes and >= 4.5 s (reference time)
        // before the next cue. Otherwise the call stays queued for a later straight of
        // this same lap (e.g. S/F is too close to Turn 1 -> wait for the back straight).
        while let Ok(call) = self.radio_rx.try_recv() {
            if call.session_gen == self.session_gen && call.lap == self.lap_seq {
                self.pending_radio = Some(call.text);
            }
        }
        let mut delivered = None;
        let time_to_next_cue_s = self
            .scheduler
            .as_ref()
            .map(|sch| sch.time_to_next_cue_s(pct))
            .unwrap_or(f64::INFINITY);
        if self.pending_radio.is_some()
            && can_deliver(&DeliveryContext {
                lat_accel_ms2: s.lat_accel,
                car_left_right: s.car_left_right,
                on_track: s.is_on_track,
                on_pit_road: s.on_pit_road,
                brake: s.brake,
                time_to_next_cue_s,
            })
        {
            delivered = self.pending_radio.take();
            if let Some(msg) = &delivered {
                println!("[RADIO] {msg}");
                if self.opts.tts && self.cfg.enable_voice_coach {
                    speak_async(msg);
                }
            }
        }

        let next_cue = self
            .scheduler
            .as_ref()
            .filter(|_| !s.neutralized)
            .and_then(|sch| sch.next_cue(pct))
            .map(|nc| NextCueHud {
                turn: nc.cue.turn,
                kind: nc.cue.kind,
                gear: nc.cue.target_gear,
                dist_m: nc.dist_m,
                time_s: nc.time_s,
            });

        // 5) Publish to the overlay (short critical section).
        {
            let mut st = lock(&self.state);
            st.connected = true;
            st.speed_kmh = s.speed * 3.6;
            st.delta_s = delta;
            st.next_cue = next_cue;
            if corner_done.is_some() {
                st.corner = corner_done;
                self.corner_at = Some(s.session_time);
            } else if self
                .corner_at
                .is_some_and(|t| s.session_time - t > CORNER_SHOW_S)
            {
                st.corner = None;
                self.corner_at = None;
            }
            if let Some(msg) = delivered {
                st.radio = Some(msg);
                self.radio_at = Some(s.session_time);
            } else if self
                .radio_at
                .is_some_and(|t| s.session_time - t > RADIO_SHOW_S)
            {
                st.radio = None;
                self.radio_at = None;
            }
            if let Some(ev) = &cue {
                st.last_cue = Some(ev.tone.label().to_string());
            }
            let pos = self.wraps as f64 + f64::from(pct);
            st.push_trace(TracePoint {
                pos,
                t: s.session_time,
                brake: s.brake,
                throttle: s.throttle,
                steer_deg: s.steering_wheel_angle.to_degrees(),
                speed_kmh: s.speed * 3.6,
                abs: s.abs_active,
            });
            if let Some(ev) = &cue {
                st.beeps.push_back(BeepMark::fired(ev, pos));
            }
        }
        cue
    }

    /// Time won or lost in the corner whose window ended between the last recorded sample and
    /// `pct` (reached at session time `t`). A window that runs over the line ends at the line.
    fn corner_delta(&self, pct: f64, t: f64) -> Option<(usize, f64)> {
        let (r, t0) = (self.reference.as_ref()?, self.lap_start?);
        // The sample at `pct` itself is already recorded, except at the line.
        let buf = match self.lap_buf.split_last() {
            Some((last, rest)) if last.dist >= pct => rest,
            _ => &self.lap_buf[..],
        };
        let prev = buf.last()?.dist;
        if !self.lap_valid {
            return None;
        }
        let (cue, (start, _)) = r
            .cues
            .iter()
            .zip(cue_windows(&r.cues))
            .find(|(_, (_, end))| (prev..pct).contains(&(end.min(1.0) - 1e-9)))?;
        let gap = |dist: f64, elapsed: f64| elapsed - r.lookup.elapsed_at(dist);
        let before = if start <= 0.0 {
            0.0
        } else {
            // Nothing recorded inside the window: a gap in the telemetry.
            let s = self
                .lap_buf
                .get(self.lap_buf.partition_point(|s| s.dist < start))?;
            gap(s.dist, s.elapsed_s)
        };
        Some((cue.turn, gap(pct, t - t0) - before))
    }

    fn start_lap(&mut self, t0: f64) {
        self.new_lap_seq();
        self.lap_start = Some(t0);
        self.lap_from_line = false;
        self.lap_warm = self.driven_since_pits >= WARM_UP_LAPS;
        self.lap_valid = true;
        self.lap_buf.clear();
    }

    /// Finalize the current lap (call at the end of a replay to evaluate the last lap).
    pub fn finish(&mut self) {
        if let Some(cmp) = self.finish_lap() {
            self.dispatch_radio(cmp);
        }
        self.lap_valid = false;
    }

    fn lap_complete(&self) -> bool {
        self.lap_valid
            && self.lap_buf.len() >= 200
            && self.lap_buf.first().map(|s| s.dist < 0.03).unwrap_or(false)
            && self.lap_buf.last().map(|s| s.dist > 0.97).unwrap_or(false)
    }

    /// Evaluate the lap just completed; returns the comparison if it was a full lap.
    fn finish_lap(&mut self) -> Option<LapComparison> {
        if !self.lap_complete() {
            return None;
        }
        let r = self.reference.as_ref()?;
        let cmp = compare_laps(
            &self.lap_buf,
            &r.samples,
            &r.cues,
            r.track_length_m,
            self.cfg.sample_hz,
        )?;
        lock(&self.state).last_lap_delta_s = Some(cmp.total_delta_s);
        if self.opts.log {
            println!(
                "[LAP] {:.3}s vs ref {:.3}s ({:+.3}s) {}",
                cmp.driver_lap_s,
                cmp.ref_lap_s,
                cmp.total_delta_s,
                cmp.to_compact_json()
            );
        }
        self.last_comparison = Some(cmp.clone());
        Some(cmp)
    }

    /// Generate the radio call for a finished lap, tagged with the current lap so it is
    /// dropped if another lap starts (or the session changes) before it can be spoken.
    fn dispatch_radio(&mut self, cmp: LapComparison) {
        if !self.opts.radio {
            return;
        }
        if self.opts.headless {
            let call = self.nim.radio_call(&cmp);
            println!("[RADIO] {call}");
            lock(&self.state).radio = Some(call);
        } else {
            self.nim
                .radio_call_async(cmp, self.session_gen, self.lap_seq, self.radio_tx.clone());
        }
    }
}

/// Live iRacing loop. Runs on the engine thread until `shutdown` is set.
pub fn run_live(
    mut engine: CoachEngine,
    cfg: Config,
    cli_ref: Option<PathBuf>,
    shutdown: Shutdown,
) {
    engine.publish_live_in(Path::new(&cfg.cache_dir));
    let mut reader = IrsdkReader::new();
    let garage61 = Garage61Client::new(&cfg.garage61_token, &cfg.cache_dir);
    let mut combo = ComboTracker::default();
    let mut last_msg = String::new();
    engine.set_status("Waiting for iRacing", false);
    println!("Waiting for iRacing (start a session and get in the car)...");

    while !stopping(&shutdown) {
        let now = Instant::now();
        if combo.due(now) {
            if let Some(key) = combo.key {
                combo.start_lookup(resolve_reference_async(
                    cfg.clone(),
                    cli_ref.clone(),
                    key,
                    combo.track_len,
                    garage61.clone(),
                ));
            }
        }
        let result = match &combo.state {
            RefState::Pending { result, .. } => match result.try_recv() {
                Ok(r) => Some(r),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some(Err(anyhow!("reference thread died"))),
            },
            _ => None,
        };
        match result {
            Some(Ok(r)) => {
                print!("{}", r.describe());
                engine.use_found_lap(r);
                combo.state = RefState::Resolved;
            }
            Some(Err(e)) => {
                let wait = combo.failed(&e, now);
                eprintln!(
                    "[REF] no reference lap: {e:#} (retrying in {}s)",
                    wait.as_secs()
                );
                if engine.own_best_s.is_none() {
                    engine.set_status(NO_REFERENCE, true);
                }
            }
            None => {}
        }

        match reader.poll(50) {
            IrsdkEvent::Disconnected(msg) => {
                if msg != last_msg {
                    println!("[iRacing] {msg}");
                    last_msg = msg.clone();
                }
                if combo.key.is_some() {
                    engine.set_reference(None);
                }
                combo.reset();
                engine.disconnected(&msg);
                sleep_interruptible(Duration::from_secs(1), &shutdown);
            }
            IrsdkEvent::NoNewData => {}
            IrsdkEvent::Sample {
                sample,
                session_info,
            } => {
                if let Some(si) = session_info {
                    engine.set_session(&si);
                    match si.combo() {
                        Some(key) => {
                            let len =
                                (si.track_length_m > 100.0).then_some(f64::from(si.track_length_m));
                            if combo.observe(key, len) {
                                println!(
                                    "[iRacing] {} (CarID {}) @ {} (TrackID {})",
                                    si.car_screen_name, key.0, si.track_display_name, key.1
                                );
                                last_msg.clear();
                                engine.set_reference(None);
                                engine.set_status(
                                    &format!(
                                        "Looking for a reference lap: {}, {}",
                                        si.car_screen_name, si.track_display_name
                                    ),
                                    true,
                                );
                                engine.wet = sample.wet;
                                engine.load_own_lap();
                            }
                        }
                        None if combo.key.is_none() => {
                            engine.set_status("Waiting for the car and track", true);
                        }
                        None => {}
                    }
                }
                engine.tick(&sample);
            }
        }
    }
}

/// Feed a recorded lap through the engine as if it were live telemetry.
/// `realtime` paces samples on the wall clock (scaled by `speed`); `loop_forever` repeats
/// the lap (each wrap completes a lap -> comparison -> radio call) until `shutdown`.
pub fn run_replay(
    engine: &mut CoachEngine,
    lap: &[Sample],
    realtime: bool,
    speed: f64,
    loop_forever: bool,
    shutdown: &Shutdown,
) -> Result<()> {
    let Some(last) = lap.last() else {
        return Ok(());
    };
    let hz = engine.cfg.sample_hz;
    let lap_time = last.elapsed_s + 1.0 / hz;
    let speed = if speed.is_finite() && speed > 0.0 {
        speed
    } else {
        1.0
    };
    let start = Instant::now();
    let mut base = 0.0;
    let mut n: i32 = 0;
    loop {
        for s in lap {
            if stopping(shutdown) {
                return Ok(());
            }
            let t = base + s.elapsed_s;
            if realtime {
                let target = Duration::try_from_secs_f64(t / speed).map_err(|_| {
                    anyhow!("replay timing is out of range. Increase --replay-speed or check the CSV timestamps")
                })?;
                let now = start.elapsed();
                if target > now {
                    sleep_interruptible(target - now, shutdown);
                }
            }
            engine.tick(&LiveSample {
                session_time: t,
                lap_dist_pct: s.dist as f32,
                speed: s.speed_ms,
                brake: s.brake,
                throttle: s.throttle,
                steering_wheel_angle: s.steer_rad,
                gear: s.gear,
                lat_accel: s.lat_accel,
                lap: n,
                car_left_right: Some(1),
                is_on_track: true,
                on_pit_road: false,
                abs_active: s.abs_active.unwrap_or(false),
                incidents: 0,
                wet: false,
                neutralized: false,
            });
        }
        if !loop_forever {
            engine.finish();
            return Ok(());
        }
        base += lap_time;
        n += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay::LiveState;
    use crate::telemetry::testutil::synthetic_lap;
    use std::sync::Mutex;

    fn no_stop() -> Shutdown {
        Arc::new(AtomicBool::new(false))
    }

    fn live(s: &Sample, t: f64) -> LiveSample {
        LiveSample {
            session_time: t,
            lap_dist_pct: s.dist as f32,
            speed: s.speed_ms,
            brake: s.brake,
            throttle: s.throttle,
            steering_wheel_angle: s.steer_rad,
            lat_accel: s.lat_accel,
            gear: s.gear,
            car_left_right: Some(1),
            is_on_track: true,
            ..Default::default()
        }
    }

    fn engine_with(reference: &[Sample], radio: bool) -> (CoachEngine, SharedState) {
        let cfg = Config {
            brake_offset_m: 0.0,
            ..Config::default()
        };
        let state: SharedState = Arc::new(Mutex::new(LiveState::default()));
        let opts = EngineOptions {
            audio: false,
            radio,
            tts: false,
            log: false,
            headless: true,
        };
        let mut e = CoachEngine::new(cfg.clone(), opts, state.clone());
        let r =
            Reference::from_samples(reference.to_vec(), Some(3000.0), &cfg, "test", None).unwrap();
        e.set_reference(Some(r));
        (e, state)
    }

    #[test]
    fn replay_of_reference_fires_every_cue_and_has_zero_delta() {
        let lap = synthetic_lap(3000.0, &[(0.2, 0.9, 0.02), (0.6, 0.2, 0.01)], 1.0);
        let (mut e, state) = engine_with(&lap, true);
        run_replay(&mut e, &lap, false, 1.0, false, &no_stop()).unwrap();
        // Turn 1 brake: 3 beats, Turn 2 brush: 3 beats.
        assert_eq!(e.cues_fired, 6);
        let cmp = e.last_comparison.clone().expect("lap evaluated");
        assert!(cmp.total_delta_s.abs() < 0.05, "{cmp:?}");
        let st = lock(&state);
        assert!(st.delta_s.unwrap().abs() < 0.05);
        assert!(st.radio.is_some());
        assert!(!st.trace.is_empty());
        let finals: Vec<usize> = st
            .beep_plan
            .iter()
            .filter(|b| b.last)
            .map(|b| b.turn)
            .collect();
        assert_eq!(finals, vec![1, 2]);
        assert_eq!(st.beep_plan.len(), 6);
        drop(st);
        // Steering (radians from iRacing) lands in the live trace in degrees.
        let last = *lap.last().unwrap();
        let mut steer = live(&last, last.elapsed_s + 1.0 / 60.0);
        steer.steering_wheel_angle = 1.0;
        e.tick(&steer);
        let p = *lock(&state).trace.back().unwrap();
        assert!((p.steer_deg - 1.0f32.to_degrees()).abs() < 1e-3);
    }

    #[test]
    fn beeps_fire_on_their_planned_overlay_marks() {
        let lap = synthetic_lap(3000.0, &[(0.2, 0.9, 0.02), (0.6, 0.2, 0.01)], 1.0);
        let (mut e, state) = engine_with(&lap, false);
        let plan = lock(&state).beep_plan.clone();
        let mut fired = 0;
        for s in &lap {
            if e.tick(&live(s, s.elapsed_s)).is_some() {
                let b = *lock(&state).beeps.back().expect("fired beat recorded");
                let nearest = plan
                    .iter()
                    .filter(|p| p.turn == b.turn && p.last == b.last)
                    .map(|p| (p.pos - b.pos.rem_euclid(1.0)).abs() * 3000.0)
                    .fold(f64::INFINITY, f64::min);
                // Within one 60 Hz tick of travel.
                assert!(
                    nearest <= f64::from(s.speed_ms) / 60.0 + 0.5,
                    "{b:?} {nearest} m"
                );
                fired += 1;
            }
        }
        assert_eq!(fired, plan.len());
    }

    #[test]
    fn corner_delta_shows_after_the_corner_and_then_clears() {
        let zones = [(0.2, 0.9, 0.02), (0.6, 0.9, 0.02), (0.95, 0.9, 0.02)];
        let reference = synthetic_lap(3000.0, &zones, 1.0);
        let slow = synthetic_lap(
            3000.0,
            &[(0.2, 0.9, 0.02), (0.58, 0.9, 0.04), (0.95, 0.9, 0.02)],
            1.0,
        );
        let (mut e, state) = engine_with(&reference, false);
        let mut seen: Vec<(usize, f64, f64)> = Vec::new();
        let mut cleared = false;
        let lap_time = slow.last().unwrap().elapsed_s + 1.0 / 60.0;
        let next_lap = slow.iter().take(60).map(|s| (s, lap_time));
        for (s, t0) in slow.iter().map(|s| (s, 0.0)).chain(next_lap) {
            e.tick(&live(s, t0 + s.elapsed_s));
            match lock(&state).corner {
                Some((turn, d)) if seen.last().is_none_or(|l| l.0 != turn) => {
                    seen.push((turn, d, s.dist));
                }
                None if !seen.is_empty() => cleared = true,
                _ => {}
            }
        }
        // The last corner's window runs over the line, so it closes there.
        let turns: Vec<usize> = seen.iter().map(|s| s.0).collect();
        assert_eq!(turns, vec![1, 2, 3], "{seen:?}");
        assert!(seen[0].1.abs() < 0.03 && seen[2].1.abs() < 0.03, "{seen:?}");
        assert!(seen[1].1 > 0.3, "{seen:?}");
        assert!((0.6..0.75).contains(&seen[1].2), "{seen:?}");
        assert!(seen[2].2 < 0.05, "{seen:?}");
        assert!(cleared);
    }

    #[test]
    fn slower_replay_shows_positive_delta_and_radio_names_turn() {
        let reference = synthetic_lap(3000.0, &[(0.2, 0.9, 0.02), (0.6, 0.9, 0.02)], 1.0);
        let slow = synthetic_lap(3000.0, &[(0.2, 0.9, 0.02), (0.58, 0.9, 0.04)], 1.0);
        let (mut e, state) = engine_with(&reference, true);
        run_replay(&mut e, &slow, false, 1.0, false, &no_stop()).unwrap();
        let cmp = e.last_comparison.clone().unwrap();
        assert!(cmp.total_delta_s > 0.3, "{cmp:?}");
        assert_eq!(cmp.worst_turns[0].turn, 2);
        let st = lock(&state);
        assert!(st.delta_s.unwrap() > 0.3);
        assert!(
            st.radio.as_deref().unwrap().starts_with("Turn 2:"),
            "{:?}",
            st.radio
        );
    }

    #[test]
    fn pit_road_invalidates_lap_and_mutes_cues() {
        let lap = synthetic_lap(3000.0, &[(0.5, 0.9, 0.02)], 1.0);
        let (mut e, _state) = engine_with(&lap, false);
        for (i, s) in lap.iter().enumerate() {
            e.tick(&LiveSample {
                session_time: i as f64 / 60.0,
                lap_dist_pct: s.dist as f32,
                speed: s.speed_ms,
                on_pit_road: true,
                car_left_right: Some(1),
                is_on_track: true,
                ..Default::default()
            });
        }
        e.finish();
        assert_eq!(e.cues_fired, 0);
        assert!(e.last_comparison.is_none());
    }

    #[test]
    fn looping_replay_wraps_and_evaluates_each_lap() {
        let lap = synthetic_lap(3000.0, &[(0.3, 0.9, 0.02)], 1.0);
        let (mut e, _state) = engine_with(&lap, false);
        // Two passes via manual loop (run_replay with loop_forever never returns).
        for pass in 0..2 {
            for s in &lap {
                e.tick(&live(s, pass as f64 * 100.0 + s.elapsed_s));
            }
        }
        assert!(
            e.last_comparison.is_some(),
            "first lap evaluated at the S/F wrap"
        );
        assert_eq!(
            e.cues_fired, 6,
            "3-beat countdown repeats on the second lap"
        );
    }

    #[test]
    fn braking_across_start_finish_gives_one_final_cue_per_lap() {
        use crate::beeps::Tone;
        let lap = synthetic_lap(3000.0, &[(0.5, 0.9, 0.02), (0.98, 0.9, 0.04)], 1.0);
        let (mut e, _state) = engine_with(&lap, false);
        assert_eq!(e.reference().unwrap().cues.len(), 2);
        let lap_time = lap.last().unwrap().elapsed_s + 1.0 / 60.0;
        let mut finals = Vec::new();
        for pass in 0..3 {
            let mut n = 0;
            for s in &lap {
                if let Some(ev) = e.tick(&live(s, pass as f64 * lap_time + s.elapsed_s)) {
                    if ev.tone == Tone::BrakeNow {
                        n += 1;
                    }
                }
            }
            finals.push(n);
        }
        // Brake at 0.5 and the S/F-spanning brake at 0.98 each fire exactly once per lap.
        assert_eq!(finals, vec![2, 2, 2]);
        assert!(e.last_comparison.is_some());
    }

    #[test]
    fn a_telemetry_gap_before_the_line_does_not_crash() {
        // The last corner's window runs over the line and nothing is recorded inside it.
        let lap = synthetic_lap(3000.0, &[(0.3, 0.9, 0.02), (0.97, 0.9, 0.02)], 1.0);
        let (mut e, _) = engine_with(&lap, false);
        for s in lap.iter().filter(|s| s.dist < 0.94) {
            e.tick(&live(s, s.elapsed_s));
        }
        let end = lap.last().unwrap().elapsed_s;
        e.tick(&live(&lap[2], end + 0.05));
        assert_eq!(e.wraps, 1);
    }

    #[test]
    fn live_delta_does_not_jump_at_the_finish_line() {
        let lap = synthetic_lap(3000.0, &[(0.3, 0.9, 0.02)], 1.0);
        let (mut e, state) = engine_with(&lap, false);
        for s in &lap {
            e.tick(&live(s, s.elapsed_s));
        }
        // iRacing can report exactly 1.0 on the last sample before the wrap.
        let last = lap.last().unwrap();
        let mut at_line = live(last, last.elapsed_s + 1.0 / 60.0);
        at_line.lap_dist_pct = 1.0;
        e.tick(&at_line);
        let d = lock(&state).delta_s.unwrap();
        assert!(d.abs() < 0.1, "delta at the line: {d}");
    }

    #[test]
    fn the_first_lap_out_of_the_pits_is_not_the_reference() {
        let lap = synthetic_lap(3000.0, &[(0.3, 0.9, 0.02)], 1.0);
        let (mut e, _) = engine_with(&lap, false);
        e.set_reference(None);
        let lap_s = lap.last().unwrap().elapsed_s + 1.0 / 60.0;
        // Pit exit just before the line.
        for s in lap.iter().filter(|s| s.dist > 0.6) {
            let mut frame = live(s, s.elapsed_s);
            frame.on_pit_road = s.dist < 0.95;
            e.tick(&frame);
        }
        for pass in 1..=2 {
            for s in &lap {
                e.tick(&live(s, pass as f64 * lap_s + s.elapsed_s));
            }
        }
        assert!(e.reference().is_none(), "the out lap");
        for s in lap.iter().take(5) {
            e.tick(&live(s, 3.0 * lap_s + s.elapsed_s));
        }
        assert!(e.reference().is_some(), "the next lap");
    }

    /// Laps of 1.0 at racing speed; the frames for which `yellow` holds are neutralized.
    fn drive_laps(
        e: &mut CoachEngine,
        lap: &[Sample],
        laps: usize,
        yellow: impl Fn(f64) -> bool,
        mut each: impl FnMut(&CoachEngine, f64, bool),
    ) {
        let lap_s = lap.last().unwrap().elapsed_s + 1.0 / 60.0;
        for n in 0..laps {
            for s in lap {
                let at = n as f64 + s.dist;
                let mut frame = live(s, n as f64 * lap_s + s.elapsed_s);
                frame.neutralized = yellow(at);
                let beeped = e.tick(&frame).is_some();
                each(e, at, beeped);
            }
        }
    }

    #[test]
    fn the_coach_is_quiet_under_a_full_course_yellow() {
        let lap = synthetic_lap(3000.0, &[(0.3, 0.9, 0.02), (0.7, 0.9, 0.02)], 1.0);
        let (mut e, state) = engine_with(&lap, true);
        let mut beeps = Vec::new();
        // Yellow from the middle of lap 1 to the middle of lap 2.
        let yellow = |at| (1.5..2.5).contains(&at);
        drive_laps(&mut e, &lap, 5, yellow, |e, at, beeped| {
            if beeped {
                beeps.push(at);
            }
            let hud = lock(&state);
            assert_eq!(hud.next_cue.is_none(), yellow(at), "{at}");
            if yellow(at) {
                assert!(
                    hud.last_lap_delta_s.is_none() && hud.corner.is_none(),
                    "{at}"
                );
                assert!(hud.radio.is_none(), "{at}");
            }
            // The lap that ended under yellow has no delta, the next full one does.
            assert_eq!(hud.delta_s.is_none(), (1.5..3.0).contains(&at), "{at}");
            assert_eq!(e.lap_valid, !(1.5..3.0).contains(&at), "{at}");
        });
        let on = |from: f64, to: f64| beeps.iter().filter(|b| (from..to).contains(*b)).count();
        assert_eq!(on(0.0, 1.0), 6);
        assert_eq!(on(1.0, 2.0), 3, "only the corner before the yellow");
        assert_eq!(on(2.0, 3.0), 3, "only the corner after the green");
        assert_eq!(on(3.0, 4.0), 6);
    }

    #[test]
    fn a_lap_that_ends_under_yellow_does_not_count() {
        let lap = synthetic_lap(3000.0, &[(0.3, 0.9, 0.02)], 1.0);
        let (mut e, _) = engine_with(&lap, false);
        // The yellow comes out on the frame that crosses the line.
        drive_laps(&mut e, &lap, 2, |at| at >= 1.0, |_, _, _| {});
        assert!(e.last_comparison.is_none());
    }

    #[test]
    fn a_pace_lap_is_not_the_reference() {
        let lap = synthetic_lap(3000.0, &[(0.3, 0.9, 0.02)], 1.0);
        let (mut e, _) = engine_with(&lap, false);
        e.set_reference(None);
        // Green just before the third lap.
        drive_laps(
            &mut e,
            &lap,
            4,
            |at| at < 1.98,
            |e, at, _| {
                assert_eq!(e.reference().is_some(), at >= 3.0, "{at}");
            },
        );
    }

    #[test]
    fn no_radio_call_after_a_lap_with_an_incident() {
        let reference = synthetic_lap(3000.0, &[(0.3, 0.9, 0.02)], 1.0);
        let lap = synthetic_lap(3000.0, &[(0.3, 0.9, 0.02)], 0.9);
        let lap_s = lap.last().unwrap().elapsed_s + 1.0 / 60.0;
        for spun in [false, true] {
            let (mut e, state) = engine_with(&reference, true);
            for n in 0..2 {
                for s in lap.iter().take(if n == 0 { lap.len() } else { 5 }) {
                    let mut frame = live(s, f64::from(n) * lap_s + s.elapsed_s);
                    frame.incidents = i32::from(spun && (n == 1 || s.dist > 0.4));
                    e.tick(&frame);
                }
            }
            assert_eq!(lock(&state).radio.is_none(), spun);
            assert!(e.last_comparison.is_some(), "the lap time still counts");
        }
    }

    #[test]
    fn own_best_lap_is_the_reference_until_there_is_another() {
        let lap = |slow| synthetic_lap(3000.0, &[(0.3, 0.9, 0.02)], slow);
        let (mut e, state) = engine_with(&lap(1.0), false);
        e.set_reference(None);
        let mut t = 0.0;
        let mut drive = |e: &mut CoachEngine, slow: f64, incident_at: f64, count: i32| {
            let l = lap(slow);
            let before = e.cues_fired;
            for s in &l {
                let mut frame = live(s, t + s.elapsed_s);
                frame.incidents = if s.dist >= incident_at {
                    count
                } else {
                    count - 1
                };
                e.tick(&frame);
            }
            t += l.last().unwrap().elapsed_s + 1.0 / 60.0;
            e.cues_fired - before
        };
        // Each lap is judged when the next one starts.
        drive(&mut e, 0.8, 0.0, 0);
        assert_eq!(drive(&mut e, 1.1, 0.0, 0), 0, "nothing to beep from yet");
        assert!(
            e.reference().is_none(),
            "the start of that lap was not seen"
        );
        assert_eq!(
            drive(&mut e, 1.0, 0.0, 0),
            3,
            "the first lap is the reference"
        );
        let first = e.own_best_s.unwrap();
        drive(&mut e, 1.2, 0.0, 0);
        let best = e.own_best_s.unwrap();
        assert!(best < first - 1.0, "a faster lap replaces it");
        drive(&mut e, 0.9, 0.5, 1);
        assert_eq!(e.own_best_s, Some(best), "a slower lap does not");
        drive(&mut e, 1.0, 0.0, 1);
        assert_eq!(
            e.own_best_s,
            Some(best),
            "nor a faster one with an incident"
        );
        assert!(lock(&state).status.contains("your best lap"));
        // The race after practice: the clock restarts, the best lap stays.
        e.tick(&live(&lap(1.0)[0], 0.0));
        assert_eq!(e.own_best_s, Some(best));
        assert!(e.reference().is_some());

        let other = Reference::from_samples(lap(1.3), Some(3000.0), &e.cfg, "other", None).unwrap();
        e.set_reference(Some(other));
        drive(&mut e, 0.9, 0.0, 1);
        drive(&mut e, 0.9, 0.0, 1);
        assert_eq!(e.reference().unwrap().source, "other");
    }

    #[test]
    fn own_best_lap_is_kept_for_the_next_session_dry_and_wet_apart() {
        let dir = tempfile::tempdir().unwrap();
        let session = SessionInfo {
            track_length_m: 3000.0,
            car_id: Some(1),
            track_id: Some(2),
            ..Default::default()
        };
        let engine = || {
            let cfg = Config {
                cache_dir: dir.path().to_string_lossy().into_owned(),
                ..Config::default()
            };
            let state = Arc::new(Mutex::new(LiveState::default()));
            let mut e = CoachEngine::new(cfg, EngineOptions::default(), state);
            e.set_session(&session);
            e.load_own_lap();
            e
        };
        let lap = synthetic_lap(3000.0, &[(0.3, 0.9, 0.02)], 1.0);
        let lap_s = lap.last().unwrap().elapsed_s + 1.0 / 60.0;
        let mut first = engine();
        assert!(first.reference().is_none());
        for n in 0..3 {
            for s in &lap {
                first.tick(&live(s, n as f64 * lap_s + s.elapsed_s));
            }
        }
        // Written after the lap itself.
        let turns = turns_path(dir.path(), (1, 2));
        let deadline = Instant::now() + Duration::from_secs(10);
        while !turns.is_file() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }

        // A lap saved before the turns were kept.
        std::fs::remove_file(&turns).unwrap();
        let mut next = engine();
        assert_eq!(load_turns(dir.path(), (1, 2)), next.turns);
        assert!(next.turns.is_some());
        let dry = next.own_best_s.expect("the saved lap");
        assert!((dry - first.own_best_s.unwrap()).abs() < 0.05);
        let mut frame = live(&lap[0], 0.0);
        frame.wet = true;
        next.tick(&frame);
        assert!(next.reference().is_none(), "no wet lap yet");
        frame.wet = false;
        next.tick(&frame);
        assert_eq!(next.own_best_s, Some(dry));

        // A Garage 61 lap is a dry one too; a lap the driver picked stays.
        let found = |automatic| Reference {
            automatic,
            ..next_reference(&lap)
        };
        next.use_found_lap(found(true));
        frame.wet = true;
        next.tick(&frame);
        assert!(next.reference().is_none(), "dry braking points in the rain");
        frame.wet = false;
        next.tick(&frame);
        assert!(next.reference().is_some_and(|r| r.automatic));
        next.use_found_lap(found(false));
        frame.wet = true;
        next.tick(&frame);
        assert!(next.reference().is_some());
    }

    #[test]
    fn own_best_lap_is_saved_while_another_lap_is_followed() {
        let dir = tempfile::tempdir().unwrap();
        let lap = |slow| synthetic_lap(3000.0, &[(0.3, 0.9, 0.02)], slow);
        let (mut e, _) = engine_with(&lap(1.3), false);
        e.cfg.cache_dir = dir.path().to_string_lossy().into_owned();
        e.combo = Some((1, 2));
        let lap_time = |slow| lap(slow).last().unwrap().elapsed_s;
        // Written after the lap itself.
        let wait_for = |wet, slow| {
            let path = own_lap_path(dir.path(), (1, 2), wet);
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let saved = Reference::load(&path, Some(3000.0), &Config::default(), None);
                let saved = saved.map(|r| r.lookup.lap_time_s).ok();
                if saved.is_some_and(|s| (s - lap_time(slow)).abs() < 0.05) {
                    return;
                }
                assert!(Instant::now() < deadline, "{saved:?}, not lap {slow}");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let (mut t, mut incidents) = (0.0, 0);
        // Each lap is judged when the next one starts.
        let mut drive = |slow: f64, wet_from: f64, spun: bool| {
            let l = lap(slow);
            for (i, s) in l.iter().enumerate() {
                incidents += i32::from(spun && i == l.len() / 2);
                let mut frame = live(s, t + s.elapsed_s);
                frame.wet = s.dist >= wet_from;
                frame.incidents = incidents;
                e.tick(&frame);
            }
            t += l.last().unwrap().elapsed_s + 1.0 / 60.0;
        };
        let dry = 2.0;
        drive(0.7, dry, false); // cold tyres
        drive(1.0, dry, false);
        drive(0.9, dry, false);
        wait_for(false, 1.0);
        drive(0.8, dry, true);
        wait_for(false, 0.9);
        drive(1.1, dry, false);
        drive(0.7, 0.5, false); // half dry, half wet
        drive(1.2, 0.0, false);
        drive(1.2, 0.0, false);
        wait_for(true, 1.2);
        wait_for(false, 0.9);

        assert_eq!(e.reference().unwrap().source, "test");
        e.set_reference(None);
        e.load_own_lap();
        assert!(e.own_best_s.is_some());
    }

    fn next_reference(lap: &[Sample]) -> Reference {
        Reference::from_samples(lap.to_vec(), Some(3000.0), &Config::default(), "x", None).unwrap()
    }

    #[test]
    fn a_turn_keeps_its_number_when_a_lap_misses_an_earlier_one() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config {
            cache_dir: dir.path().to_string_lossy().into_owned(),
            ..Config::default()
        };
        let resolve = |zones: &[(f64, f32, f64)]| {
            let path = chosen_reference_path(dir.path(), 1, 2);
            std::fs::write(&path, lap_csv(&synthetic_lap(3000.0, zones, 1.0))).unwrap();
            resolve_reference(&cfg, None, Some((1, 2)), Some(3000.0)).unwrap()
        };
        let both = resolve(&[(0.3, 0.9, 0.02), (0.6, 0.9, 0.02)]);
        assert_eq!(both.cues.iter().map(|c| c.turn).collect::<Vec<_>>(), [1, 2]);
        let second = resolve(&[(0.6, 0.9, 0.02)]);
        assert_eq!(second.cues.iter().map(|c| c.turn).collect::<Vec<_>>(), [2]);
    }

    #[test]
    fn telemetry_without_the_player_in_the_car_does_not_coach() {
        let lap = synthetic_lap(3000.0, &[(0.5, 0.9, 0.02)], 1.0);
        let (mut engine, state) = engine_with(&lap, true);
        for sample in &lap {
            let mut spectator_frame = live(sample, sample.elapsed_s);
            spectator_frame.is_on_track = false;
            engine.tick(&spectator_frame);
        }
        engine.finish();

        assert_eq!(engine.cues_fired, 0);
        assert!(lock(&state).trace.is_empty());
        assert!(engine.last_comparison.is_none());
    }

    #[test]
    fn frozen_clock_does_not_grow_the_live_trace() {
        let lap = synthetic_lap(3000.0, &[(0.3, 0.9, 0.02)], 1.0);
        let (mut engine, state) = engine_with(&lap, false);
        let paused = live(&lap[0], 10.0);
        for _ in 0..1000 {
            engine.tick(&paused);
        }
        assert_eq!(lock(&state).trace.len(), 1);
        engine.tick(&live(&lap[1], 10.1));
        assert_eq!(lock(&state).trace.len(), 2);
    }

    #[test]
    fn invalid_session_timestamp_does_not_poison_lap_timing() {
        let lap = synthetic_lap(3000.0, &[(0.3, 0.9, 0.02)], 1.0);
        let (mut engine, state) = engine_with(&lap, false);
        engine.tick(&live(&lap[0], f64::NAN));
        engine.tick(&live(&lap[1], lap[1].elapsed_s));

        let hud = lock(&state);
        assert!(hud.delta_s.is_some_and(f64::is_finite), "{:?}", hud.delta_s);
        assert_eq!(hud.trace.len(), 1);
    }

    #[test]
    fn resetting_the_session_clock_clears_the_previous_lap() {
        let lap = synthetic_lap(3000.0, &[(0.3, 0.9, 0.02)], 1.0);
        let (mut engine, state) = engine_with(&lap, true);
        for sample in &lap[..100] {
            engine.tick(&live(sample, 120.0 + sample.elapsed_s));
        }
        engine
            .radio_tx
            .send(RadioCall {
                session_gen: engine.session_gen,
                lap: engine.lap_seq,
                text: "previous session".into(),
            })
            .unwrap();

        engine.tick(&live(&lap[100], 0.1));

        let hud = lock(&state);
        assert!(hud.delta_s.is_none(), "old lap delta: {:?}", hud.delta_s);
        assert!(hud.radio.is_none(), "old radio call: {:?}", hud.radio);
    }

    #[test]
    fn jump_towards_a_cue_beeps_once_and_leaving_the_car_clears_the_overlay() {
        let lap = synthetic_lap(3000.0, &[(0.3, 0.9, 0.02)], 1.0);
        let cue = lap.iter().position(|s| s.brake > 0.5).unwrap();
        for landing in cue - 120..cue {
            let (mut e, _) = engine_with(&lap, true);
            for s in &lap[..200] {
                e.tick(&live(s, s.elapsed_s));
            }
            let shift = lap[200].elapsed_s - lap[landing].elapsed_s;
            let mut steps: Vec<f64> = Vec::new();
            for s in &lap[landing..cue + 5] {
                steps.extend(e.tick(&live(s, s.elapsed_s + shift)).map(|ev| ev.step_s));
            }
            assert!(
                steps.windows(2).all(|w| w[1] < w[0]),
                "{landing}: {steps:?}"
            );
        }

        let (mut e, state) = engine_with(&lap, true);
        for s in &lap[..200] {
            e.tick(&live(s, s.elapsed_s));
        }
        assert!(lock(&state).next_cue.is_some());
        assert!(!lock(&state).trace.is_empty());
        let mut garage = live(&lap[200], lap[200].elapsed_s);
        garage.is_on_track = false;
        e.tick(&garage);
        let hud = lock(&state);
        assert!(
            hud.next_cue.is_none()
                && hud.speed_kmh == 0.0
                && hud.trace.is_empty()
                && hud.beeps.is_empty()
        );
    }

    #[test]
    fn stale_radio_calls_are_dropped_and_traffic_gates_delivery() {
        let lap = synthetic_lap(3000.0, &[(0.3, 0.9, 0.02)], 1.0);
        let (mut e, state) = engine_with(&lap, true);
        for s in &lap[..100] {
            e.tick(&live(s, s.elapsed_s));
        }
        let (gen, seq) = (e.session_gen, e.lap_seq);
        // Call made for an older lap -> dropped.
        e.radio_tx
            .send(RadioCall {
                session_gen: gen,
                lap: seq - 1,
                text: "old lap".into(),
            })
            .unwrap();
        // Call for an older session -> dropped.
        e.radio_tx
            .send(RadioCall {
                session_gen: gen - 1,
                lap: seq,
                text: "old session".into(),
            })
            .unwrap();
        e.tick(&live(&lap[100], lap[100].elapsed_s));
        assert!(lock(&state).radio.is_none());

        // Current call, but a car alongside / unknown traffic -> held back.
        e.radio_tx
            .send(RadioCall {
                session_gen: gen,
                lap: seq,
                text: "current".into(),
            })
            .unwrap();
        let mut alongside = live(&lap[101], lap[101].elapsed_s);
        alongside.car_left_right = Some(2);
        e.tick(&alongside);
        let mut unknown = live(&lap[102], lap[102].elapsed_s);
        unknown.car_left_right = None;
        e.tick(&unknown);
        assert!(lock(&state).radio.is_none());
        e.tick(&live(&lap[103], lap[103].elapsed_s));
        assert_eq!(lock(&state).radio.as_deref(), Some("current"));

        // A lap reset clears anything still pending.
        e.radio_tx
            .send(RadioCall {
                session_gen: gen,
                lap: seq,
                text: "pending".into(),
            })
            .unwrap();
        let mut corner = live(&lap[104], lap[104].elapsed_s);
        corner.lat_accel = 15.0;
        e.tick(&corner);
        assert_eq!(e.pending_radio.as_deref(), Some("pending"));
        let mut towed = live(&lap[104], lap[104].elapsed_s + 1.0);
        towed.lap_dist_pct = 0.9;
        e.tick(&towed);
        assert!(e.pending_radio.is_none());

        // The delivered call leaves the overlay, giving its room back to the status.
        towed.session_time += RADIO_SHOW_S;
        e.tick(&towed);
        assert!(lock(&state).radio.is_none());
    }

    /// Lime Rock style: Turn 1 brakes ~2 s after S/F. A call queued at the line must NOT
    /// be spoken into Turn 1; it waits for the next straight >= 4.5 s before a cue.
    #[test]
    fn radio_waits_for_a_long_straight_after_start_finish() {
        let lap = synthetic_lap(3000.0, &[(0.035, 0.9, 0.02), (0.5, 0.9, 0.02)], 1.0);
        let (mut e, state) = engine_with(&lap, false);
        let mut spoken_at = None;
        for (i, s) in lap.iter().enumerate() {
            e.tick(&live(s, s.elapsed_s));
            if i == 2 {
                // Lap just started: the radio call for the previous lap arrives now.
                e.radio_tx
                    .send(RadioCall {
                        session_gen: e.session_gen,
                        lap: e.lap_seq,
                        text: "Turn 2: brake 5 meters later.".into(),
                    })
                    .unwrap();
            }
            if spoken_at.is_none() && lock(&state).radio.is_some() {
                spoken_at = Some(s.dist);
                let ttc = e
                    .scheduler
                    .as_ref()
                    .unwrap()
                    .time_to_next_cue_s(s.dist as f32);
                assert!(ttc >= 4.5, "spoke {ttc:.2}s before a cue");
            }
        }
        let at = spoken_at.expect("delivered on the straight after Turn 1");
        // Not before Turn 1 (brake point 0.035) and not in Turn 1 itself.
        assert!(at > 0.06 && at < 0.5, "spoken at {at}");
    }

    #[test]
    fn combo_tracker_retries_with_bounded_backoff() {
        assert_eq!(retry_backoff(1), Duration::from_secs(15));
        assert_eq!(retry_backoff(2), Duration::from_secs(30));
        assert_eq!(retry_backoff(40), RETRY_MAX);

        let t0 = Instant::now();
        let mut c = ComboTracker::default();
        assert!(!c.due(t0), "no combo yet");
        assert!(c.observe((67, 476), Some(2410.0)));
        assert!(!c.observe((67, 476), None), "same combo");
        assert!(c.due(t0));
        c.start_lookup(mpsc::channel().1);
        let w1 = c.failed(&anyhow!("network down"), t0);
        assert_eq!(w1, Duration::from_secs(15));
        assert!(!c.due(t0 + Duration::from_secs(14)));
        assert!(c.due(t0 + w1), "transient failures are retried");
        c.start_lookup(mpsc::channel().1);
        let w2 = c.failed(&anyhow!("still down"), t0 + w1);
        assert_eq!(w2, Duration::from_secs(30));
        c.start_lookup(mpsc::channel().1);
        let w3 = c.failed(
            &anyhow!(RateLimited(Duration::from_secs(300))),
            t0 + w1 + w2,
        );
        assert_eq!(w3, Duration::from_secs(300), "Retry-After honored");
        c.state = RefState::Resolved;
        assert!(!c.due(t0 + Duration::from_secs(3600)));
        // Disconnect forgets everything; the same combo is resolved again afterwards.
        c.reset();
        assert!(c.key.is_none());
        assert!(c.observe((67, 476), None));
        assert!(c.due(t0));
    }

    #[test]
    fn partial_reference_is_rejected() {
        let lap = synthetic_lap(3000.0, &[(0.3, 0.9, 0.02)], 1.0);
        let partial: Vec<Sample> = lap.iter().copied().filter(|s| s.dist < 0.7).collect();
        let cfg = Config::default();
        assert!(Reference::from_samples(partial, Some(3000.0), &cfg, "p", None).is_err());
    }

    #[test]
    fn replay_stops_on_shutdown() {
        let lap = synthetic_lap(3000.0, &[(0.3, 0.9, 0.02)], 1.0);
        let (mut e, _state) = engine_with(&lap, false);
        let stop: Shutdown = Arc::new(AtomicBool::new(true));
        // loop_forever + realtime would never return without the flag.
        run_replay(&mut e, &lap, true, 1.0, true, &stop).unwrap();
        assert_eq!(e.cues_fired, 0);
    }
}
