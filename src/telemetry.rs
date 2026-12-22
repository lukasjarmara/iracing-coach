//! Garage 61 CSV parsing, corner (Turn N) detection, brake / lift cue detection, O(1)
//! distance-indexed reference lookup and turn-by-turn feet-and-hands lap comparison.

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

/// Garage 61 / iRacing telemetry sample rate.
pub const DEFAULT_HZ: f64 = 60.0;
/// Number of LapDistPct buckets in the reference lookup table.
pub const LOOKUP_BUCKETS: usize = 1000;
/// Brake pressure below which a braking event is considered released.
const RELEASE_BRAKE_PCT: f32 = 4.0;
/// Peak brake below this is a light "brush" rather than real braking.
const LIGHT_ZONE_PEAK_PCT: f32 = 30.0;

/// One telemetry sample (reference CSV or a recorded live lap).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Sample {
    /// LapDistPct 0..1
    pub dist: f64,
    pub speed_ms: f32,
    /// 0..1
    pub brake: f32,
    /// 0..1
    pub throttle: f32,
    pub steer_rad: f32,
    pub gear: i32,
    /// m/s^2
    pub lat_accel: f32,
    /// `None` when the recording has no ABS channel.
    pub abs_active: Option<bool>,
    /// Seconds since the start of the lap.
    pub elapsed_s: f64,
}

impl Sample {
    pub fn kmh(&self) -> f32 {
        self.speed_ms * 3.6
    }
}

pub fn load_g61_csv(path: &Path, hz: f64) -> Result<Vec<Sample>> {
    let f = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    parse_g61_csv(BufReader::new(f), hz).with_context(|| format!("parsing {}", path.display()))
}

/// Around the line iRacing's `LapDistPct` can be a hair under 0 or over 1. Both are the line;
/// -1 still means the car is not on track.
pub(crate) fn at_line(pct: f64) -> f64 {
    if (-0.01..1.01).contains(&pct) {
        pct.clamp(0.0, 1.0)
    } else {
        pct
    }
}

/// Time left to cover `gap` of a lap when the last telemetry step covered `step` in `dt`.
/// `None` when the line is further away: the lap was not driven up to it. Garage 61 leaves out the
/// first sample after the line, so a whole lap can start up to two steps into it.
pub(crate) fn time_to_line(gap: f32, step: f32, dt: f64) -> Option<f64> {
    if gap == 0.0 && step >= 0.0 {
        return Some(0.0);
    }
    (gap > 0.0 && step > 0.0 && gap <= step * 2.5).then(|| f64::from(gap / step) * dt)
}

/// Lap points before the first sample and after the last one: from 0 at the line, and up to
/// `lap_time`. `first` and `last` are (distance, elapsed time).
pub(crate) fn fit_to_line(elapsed: &mut [f32], first: (f32, f64), last: (f32, f64), lap_time: f64) {
    let n = elapsed.len().saturating_sub(1).max(1) as f32;
    for (b, t) in elapsed.iter_mut().enumerate() {
        let x = b as f32 / n;
        if x < first.0 {
            *t = (first.1 * f64::from(x / first.0)) as f32;
        } else if x > last.0 {
            let f = f64::from((x - last.0) / (1.0 - last.0));
            *t = (last.1 + (lap_time - last.1) * f) as f32;
        }
    }
    if let Some(t) = elapsed.last_mut() {
        *t = lap_time as f32;
    }
}

pub(crate) fn parse_bool(s: &str) -> bool {
    let s = s.trim();
    s.eq_ignore_ascii_case("true") || s.parse::<f64>().map(|v| v != 0.0).unwrap_or(false)
}

/// Parse a Garage 61 telemetry CSV (`Speed`, `LapDistPct`, `Brake`, `Throttle`,
/// `SteeringWheelAngle`, `Gear`, `LatAccel`, `ABSActive`, ...). Column order does not
/// matter, names are case-insensitive, malformed rows are skipped.
pub fn parse_g61_csv<R: Read>(reader: R, hz: f64) -> Result<Vec<Sample>> {
    let mut rdr = csv::ReaderBuilder::new()
        .flexible(true)
        .trim(csv::Trim::All)
        .from_reader(reader);
    let headers = rdr.headers()?.clone();
    let col = |names: &[&str]| -> Option<usize> {
        names
            .iter()
            .find_map(|n| headers.iter().position(|h| h.eq_ignore_ascii_case(n)))
    };
    let req = |names: &[&str]| -> Result<usize> {
        col(names).ok_or_else(|| anyhow!("CSV is missing required column '{}'", names[0]))
    };
    let i_dist = req(&["LapDistPct"])?;
    let i_speed = req(&["Speed"])?;
    let i_brake = req(&["Brake"])?;
    let i_throttle = req(&["Throttle"])?;
    let i_steer = col(&["SteeringWheelAngle"]);
    let i_gear = col(&["Gear"]);
    let i_lat = col(&["LatAccel"]);
    let i_abs = col(&["ABSActive", "BrakeABSactive"]);
    let i_time = col(&["LapCurrentLapTime"]);

    let mut out = Vec::new();
    let mut times: Vec<Option<f64>> = Vec::new();
    for rec in rdr.records() {
        let Ok(rec) = rec else { continue };
        let num =
            |i: usize| -> Option<f64> { rec.get(i)?.parse::<f64>().ok().filter(|v| v.is_finite()) };
        let opt = |i: Option<usize>| i.and_then(num);
        let (Some(dist), Some(speed), Some(brake), Some(throttle)) =
            (num(i_dist), num(i_speed), num(i_brake), num(i_throttle))
        else {
            continue;
        };
        out.push(Sample {
            dist: at_line(dist),
            speed_ms: speed as f32,
            brake: brake as f32,
            throttle: throttle as f32,
            steer_rad: opt(i_steer).unwrap_or(0.0) as f32,
            gear: opt(i_gear).unwrap_or(0.0).round() as i32,
            lat_accel: opt(i_lat).unwrap_or(0.0) as f32,
            abs_active: i_abs.and_then(|i| rec.get(i)).map(parse_bool),
            elapsed_s: 0.0,
        });
        times.push(opt(i_time));
    }
    if out.len() < 2 {
        return Err(anyhow!("CSV contains fewer than 2 valid samples"));
    }

    // Some exports store pedals as 0..100 instead of 0..1.
    let max_brake = out.iter().map(|s| s.brake).fold(0.0f32, f32::max);
    let max_thr = out.iter().map(|s| s.throttle).fold(0.0f32, f32::max);
    for s in &mut out {
        if max_brake > 1.5 {
            s.brake /= 100.0;
        }
        if max_thr > 1.5 {
            s.throttle /= 100.0;
        }
        s.brake = s.brake.clamp(0.0, 1.0);
        s.throttle = s.throttle.clamp(0.0, 1.0);
    }

    let dist: Vec<f64> = out.iter().map(|s| s.dist).collect();
    let (start, end) = lap_bounds(&dist);
    let use_time = times[start..end].iter().all(Option::is_some);
    let mut lap: Vec<Sample> = out[start..end].to_vec();
    for (k, s) in lap.iter_mut().enumerate() {
        s.elapsed_s = if use_time {
            times[start + k].unwrap_or(0.0)
        } else {
            k as f64 / hz
        };
    }
    if lap.len() < 2 {
        return Err(anyhow!("CSV does not contain a usable lap"));
    }
    Ok(lap)
}

/// A lap in the format `parse_g61_csv` reads.
pub fn lap_csv(samples: &[Sample]) -> String {
    let mut s = String::from(
        "Speed,LapDistPct,Brake,Throttle,SteeringWheelAngle,Gear,LatAccel,LapCurrentLapTime",
    );
    // Without the channel the column stays out: the coach must not read it as "no ABS used".
    let abs = samples.iter().all(|x| x.abs_active.is_some());
    s.push_str(if abs { ",ABSActive\n" } else { "\n" });
    for x in samples {
        s.push_str(&format!(
            "{},{},{},{},{},{},{},{}",
            x.speed_ms, x.dist, x.brake, x.throttle, x.steer_rad, x.gear, x.lat_accel, x.elapsed_s
        ));
        if abs {
            s.push_str(if x.abs_active == Some(true) {
                ",1"
            } else {
                ",0"
            });
        }
        s.push('\n');
    }
    s
}

/// Trim samples from the previous lap (leading `dist > 0.5` before S/F) and the next
/// lap (after the distance wraps back to ~0). Returns a `start..end` range.
pub(crate) fn lap_bounds(dist: &[f64]) -> (usize, usize) {
    let mut start = 0;
    if dist.first().is_some_and(|&d| d > 0.5) {
        while start < dist.len() && dist[start] > 0.5 {
            start += 1;
        }
        if start >= dist.len() {
            start = 0; // whole file is a partial lap; keep it
        }
    }
    let mut end = dist.len();
    for i in (start + 1)..dist.len() {
        if dist[i] < dist[i - 1] - 0.5 {
            end = i;
            break;
        }
    }
    (start, end)
}

/// Integrate speed over the lap to estimate track length in meters.
pub fn estimate_track_length_m(samples: &[Sample]) -> f64 {
    if samples.len() < 10 {
        return 3000.0;
    }
    let mut total = 0.0;
    for w in samples.windows(2) {
        let dt = (w[1].elapsed_s - w[0].elapsed_s).clamp(0.0, 0.5);
        total += 0.5 * (w[0].speed_ms + w[1].speed_ms) as f64 * dt;
    }
    let covered = (samples[samples.len() - 1].dist - samples[0].dist).clamp(0.05, 1.0);
    (total / covered).max(500.0)
}

/// What the driver should do at a cue point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CueKind {
    /// Real braking (peak >= 30%).
    Brake,
    /// Light brake brush (peak < 30%).
    Brush,
    /// Throttle lift without braking (`>= 90%` -> `< 80%`).
    Lift,
}

impl CueKind {
    pub fn label(self) -> &'static str {
        match self {
            CueKind::Brake => "BRAKE",
            CueKind::Brush => "BRUSH",
            CueKind::Lift => "LIFT",
        }
    }
}

/// A brake or lift cue in the reference lap, tied to the corner (Turn N) it serves.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct CornerCue {
    /// Turn number (1-based, lap order of corner apexes from Start/Finish).
    pub turn: usize,
    pub kind: CueKind,
    /// LapDistPct where the reference driver starts braking / lifting.
    pub start_pct: f64,
    /// LapDistPct where the brake is released / throttle is back.
    pub end_pct: f64,
    /// 0..100
    pub peak_brake_pct: f32,
    /// Lowest gear reached in the corner.
    pub target_gear: i32,
    /// Apex (minimum) speed. Internal only: never serialized, never spoken.
    #[serde(skip)]
    pub min_speed_kmh: f32,
}

impl CornerCue {
    pub fn is_light(&self) -> bool {
        self.kind == CueKind::Brush
    }

    pub fn is_lift(&self) -> bool {
        self.kind == CueKind::Lift
    }

    /// "Turn 5"
    pub fn turn_label(&self) -> String {
        format!("Turn {}", self.turn)
    }
}

/// Shorter touches of the brake pedal are not braking (just under three 60 Hz samples).
const MIN_BRAKE_S: f64 = 0.049;
/// Flat out this long between two touches of the brake: they are for different corners.
const FLAT_BETWEEN_CORNERS_S: f64 = 0.3;

/// Auto-detect braking events: rising edge at `min_brake_pct`, release below 4%,
/// events separated by less than `min_gap_pct` lap distance (trail-brake taps) merge,
/// unless the driver was flat out in between.
/// `turn` is provisionally the event's sequence number; `build_cues` assigns real turns.
///
/// The lap is treated as circular: braking that is still on at the end of the lap and
/// already on at its start (spanning Start/Finish, `1.0 -> 0.0`) is merged into ONE
/// event starting before the line (`end_pct < start_pct` marks such a wrapped event).
pub fn extract_brake_zones(
    samples: &[Sample],
    min_brake_pct: f32,
    min_gap_pct: f64,
) -> Vec<CornerCue> {
    let n = samples.len();
    // By time: a debrief lap has one point every few meters, not 60 per second.
    let long_enough =
        |a: usize, b: usize| samples[b].elapsed_s - samples[a].elapsed_s >= MIN_BRAKE_S;
    let mut raw: Vec<(usize, usize)> = Vec::new();
    let mut in_zone = false;
    let mut start = 0;
    for (i, s) in samples.iter().enumerate() {
        let pct = s.brake * 100.0;
        if !in_zone && pct >= min_brake_pct {
            in_zone = true;
            start = i;
        } else if in_zone && pct < RELEASE_BRAKE_PCT {
            in_zone = false;
            if long_enough(start, i) {
                raw.push((start, i));
            }
        }
    }
    if in_zone && long_enough(start, n - 1) {
        raw.push((start, n - 1));
    }

    let flat_s = |a: usize, b: usize| -> f64 {
        samples[a..=b]
            .windows(2)
            .filter(|w| w[0].throttle >= 0.90)
            .map(|w| w[1].elapsed_s - w[0].elapsed_s)
            .sum()
    };
    // (start, end) index pairs; `end < start` = wraps across S/F.
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (a, b) in raw {
        match merged.last_mut() {
            Some(last)
                if samples[a].dist - samples[last.1].dist < min_gap_pct
                    && flat_s(last.1, a) < FLAT_BETWEEN_CORNERS_S =>
            {
                last.1 = b
            }
            _ => merged.push((a, b)),
        }
    }
    // Circular merge of the tail event with the head event across 1.0 -> 0.0.
    if merged.len() >= 2 {
        let (ta, tb) = merged[merged.len() - 1];
        let (ha, hb) = merged[0];
        let gap = (1.0 - samples[tb].dist).max(0.0) + samples[ha].dist.max(0.0);
        if gap < min_gap_pct && flat_s(tb, n - 1) + flat_s(0, ha) < FLAT_BETWEEN_CORNERS_S {
            merged.pop();
            merged[0] = (ta, hb);
            merged.rotate_left(1);
        }
    }

    let starts: Vec<f64> = merged.iter().map(|&(a, _)| samples[a].dist).collect();
    merged
        .into_iter()
        .enumerate()
        .map(|(k, (a, b))| {
            let wraps = b < a;
            // Look slightly past release (+5.5% lap) to capture apex gear & min speed,
            // continuing across S/F when the window runs past the line. The next braking is
            // for another corner.
            let end_unwrapped = samples[b].dist + if wraps { 1.0 } else { 0.0 };
            let to_next = (starts[(k + 1) % starts.len()] - samples[b].dist).rem_euclid(1.0);
            let window = circular_window(samples, a, end_unwrapped + to_next.min(0.055));
            let braking: Vec<&Sample> = if wraps {
                samples[a..].iter().chain(&samples[..=b]).collect()
            } else {
                samples[a..=b].iter().collect()
            };
            let peak = braking
                .iter()
                .map(|s| s.brake * 100.0)
                .fold(0.0f32, f32::max);
            let (target_gear, min_kmh) = gear_and_min_speed(&window);
            CornerCue {
                turn: k + 1,
                kind: if peak < LIGHT_ZONE_PEAK_PCT {
                    CueKind::Brush
                } else {
                    CueKind::Brake
                },
                start_pct: samples[a].dist,
                end_pct: samples[b].dist,
                peak_brake_pct: round1(peak),
                target_gear,
                min_speed_kmh: min_kmh,
            }
        })
        .collect()
}

fn gear_and_min_speed(window: &[&Sample]) -> (i32, f32) {
    let gear = window
        .iter()
        .filter(|s| s.gear > 0)
        .map(|s| s.gear)
        .min()
        .unwrap_or(2);
    let min_kmh = window.iter().map(|s| s.kmh()).fold(f32::INFINITY, f32::min);
    (
        gear,
        round1(if min_kmh.is_finite() { min_kmh } else { 0.0 }),
    )
}

/// Samples from index `a` forward up to unwrapped lap position `end` (may exceed 1.0,
/// in which case the window continues from the start of the lap).
fn circular_window(samples: &[Sample], a: usize, end: f64) -> Vec<&Sample> {
    let mut w: Vec<&Sample> = samples[a..].iter().take_while(|s| s.dist <= end).collect();
    if end > 1.0 {
        w.extend(samples.iter().take_while(|s| s.dist <= end - 1.0));
    }
    w
}

// ---------------------------------------------------------------------------------------
// Corner (Turn N) detection
// ---------------------------------------------------------------------------------------

/// Standard gravity (m/s^2).
pub const G: f32 = 9.81;
/// Default sustained |lateral G| that makes a corner.
pub const DEFAULT_CORNER_MIN_LAT_G: f32 = 0.55;
/// Centered moving-average window applied to LatAccel before thresholding.
const CORNER_SMOOTH_S: f64 = 0.25;
/// A corner must stay above the threshold at least this long (filters kerb spikes).
const CORNER_MIN_DUR_S: f64 = 0.30;
/// Ignore shallow kinks and setup movements even if they briefly pull high lateral G.
const FAST_KINK_MIN_HEADING_RAD: f64 = 0.175;
const FAST_KINK_MIN_SPEED_MS: f32 = 50.0;
/// Same-direction runs closer than this are one corner (double apex).
const CORNER_MERGE_GAP_S: f64 = 0.60;
/// A cue belongs to the first corner whose apex lies at most this far ahead of it.
const CUE_TO_APEX_MAX_PCT: f64 = 0.15;
/// A lift must have a corner apex at most this far ahead (otherwise it is a gear shift).
const LIFT_TO_APEX_MAX_PCT: f64 = 0.08;

/// One corner of the reference lap, numbered in lap order.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Corner {
    pub turn: usize,
    pub start_pct: f64,
    pub apex_pct: f64,
    pub end_pct: f64,
    /// Sign of LatAccel through the corner (+1 / -1).
    pub direction: i8,
    pub peak_lat_g: f32,
    pub peak_steer_deg: f32,
}

/// Elapsed time from sample `a` forward to sample `b` (wrapping across S/F).
fn span_s(samples: &[Sample], a: usize, b: usize) -> f64 {
    let n = samples.len();
    if b >= a {
        samples[b].elapsed_s - samples[a].elapsed_s
    } else {
        let lap = samples[n - 1].elapsed_s - samples[0].elapsed_s + mean_dt(samples);
        (lap - (samples[a].elapsed_s - samples[0].elapsed_s))
            + (samples[b].elapsed_s - samples[0].elapsed_s)
    }
}

fn mean_dt(samples: &[Sample]) -> f64 {
    let n = samples.len();
    if n < 2 {
        return 1.0 / DEFAULT_HZ;
    }
    ((samples[n - 1].elapsed_s - samples[0].elapsed_s) / (n - 1) as f64).max(1e-4)
}

/// Auto-detect every corner from the reference lap's `LatAccel`: `|lat G| >= min_lat_g`
/// sustained >= 0.3 s (after a 0.25 s moving average), same-direction runs closer than
/// 0.6 s merged (double apexes), handled circularly across Start/Finish. Corners are
/// numbered Turn 1, 2, 3... by apex position from the line.
///
/// Returns an empty list when the lap has no usable LatAccel channel.
pub fn detect_corners(samples: &[Sample], min_lat_g: f32) -> Vec<Corner> {
    let n = samples.len();
    if n < 10 {
        return Vec::new();
    }
    let lat: Vec<f32> = samples
        .iter()
        .map(|s| {
            if s.lat_accel.is_finite() {
                s.lat_accel / G
            } else {
                0.0
            }
        })
        .collect();
    let half = ((CORNER_SMOOTH_S / mean_dt(samples) / 2.0).round() as usize).clamp(0, n / 4);
    let w = 2 * half + 1;
    // Circular centered moving average via a running sum.
    let mut smooth = vec![0f32; n];
    let mut acc: f32 = (0..w).map(|k| lat[(k + n - half) % n]).sum();
    for (i, out) in smooth.iter_mut().enumerate() {
        *out = acc / w as f32;
        acc += lat[(i + half + 1) % n] - lat[(i + n - half) % n];
    }
    let sign = |v: f32| -> i8 {
        if v >= min_lat_g {
            1
        } else if v <= -min_lat_g {
            -1
        } else {
            0
        }
    };
    // Start scanning at a straight so no run straddles the scan origin.
    let Some(origin) = (0..n).find(|&i| sign(smooth[i]) == 0) else {
        return Vec::new(); // never below threshold (oval / bad data)
    };
    // Runs as (start, end, direction) sample indices in scan order.
    let mut runs: Vec<(usize, usize, i8)> = Vec::new();
    let mut cur: Option<(usize, usize, i8)> = None;
    for k in 0..n {
        let i = (origin + k) % n;
        let d = sign(smooth[i]);
        cur = match (cur, d) {
            (Some((a, _, cd)), d) if d == cd => Some((a, i, cd)),
            (Some(run), d) => {
                runs.push(run);
                (d != 0).then_some((i, i, d))
            }
            (None, 0) => None,
            (None, d) => Some((i, i, d)),
        };
    }
    if let Some(run) = cur {
        runs.push(run);
    }
    // Merge same-direction runs separated by a short dip (double apex), circularly.
    let mut merged: Vec<(usize, usize, i8)> = Vec::new();
    for r in runs {
        match merged.last_mut() {
            Some(last) if last.2 == r.2 && span_s(samples, last.1, r.0) < CORNER_MERGE_GAP_S => {
                last.1 = r.1
            }
            _ => merged.push(r),
        }
    }
    if merged.len() >= 2 {
        let (ta, tb, td) = merged[merged.len() - 1];
        let (_, hb, hd) = merged[0];
        if td == hd && span_s(samples, tb, merged[0].0) < CORNER_MERGE_GAP_S {
            merged.pop();
            merged[0] = (ta, hb, td);
        }
    }
    let mut corners: Vec<Corner> = merged
        .into_iter()
        .filter(|&(a, b, _)| span_s(samples, a, b) >= CORNER_MIN_DUR_S)
        .filter_map(|(a, b, d)| {
            let idx: Vec<usize> = if b >= a {
                (a..=b).collect()
            } else {
                (a..n).chain(0..=b).collect()
            };
            // Lateral acceleration / speed estimates yaw rate. Integrate over the run
            // so a brief high-speed kink cannot outrank the first sustained corner.
            let heading = idx
                .windows(2)
                .map(|w| {
                    let yaw_rate =
                        |i: usize| f64::from(smooth[i] * G / samples[i].speed_ms.max(1.0));
                    0.5 * (yaw_rate(w[0]) + yaw_rate(w[1])) * span_s(samples, w[0], w[1])
                })
                .sum::<f64>();
            if heading.abs() < FAST_KINK_MIN_HEADING_RAD
                && idx
                    .iter()
                    .all(|&i| samples[i].speed_ms > FAST_KINK_MIN_SPEED_MS)
            {
                return None;
            }
            let apex = idx
                .iter()
                .copied()
                .max_by(|&x, &y| smooth[x].abs().total_cmp(&smooth[y].abs()))
                .unwrap_or(a);
            let peak_steer = idx
                .iter()
                .map(|&i| samples[i].steer_rad.to_degrees().abs())
                .fold(0.0f32, f32::max);
            Some(Corner {
                turn: 0,
                start_pct: samples[a].dist,
                apex_pct: samples[apex].dist,
                end_pct: samples[b].dist,
                direction: d,
                peak_lat_g: round1(smooth[apex].abs() * 10.0) / 10.0,
                peak_steer_deg: round1(peak_steer),
            })
        })
        .collect();
    corners.sort_by(|a, b| a.apex_pct.total_cmp(&b.apex_pct));
    for (k, c) in corners.iter_mut().enumerate() {
        c.turn = k + 1;
    }
    corners
}

/// The corner served by a cue starting at `pct`: the first apex ahead within
/// `max_ahead` lap, else (when `fallback`) the circularly nearest corner.
fn corner_for(corners: &[Corner], pct: f64, max_ahead: f64, fallback: bool) -> Option<&Corner> {
    let ahead = corners
        .iter()
        .map(|c| (c, (c.apex_pct - pct).rem_euclid(1.0)))
        .filter(|(_, d)| *d <= max_ahead)
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(c, _)| c);
    if ahead.is_some() || !fallback {
        return ahead;
    }
    corners.iter().min_by(|a, b| {
        circular_diff(a.apex_pct, pct)
            .abs()
            .total_cmp(&circular_diff(b.apex_pct, pct).abs())
    })
}

/// Detect throttle lifts in the reference lap: throttle `>= 90%` dropping below 80% for
/// at least 0.2 s (at most 4 s) with no brake `>= min_brake_pct` while lifted, and a
/// corner apex just ahead (when corners are known; otherwise the lift must last 0.3 s).
pub fn extract_lift_cues(
    samples: &[Sample],
    corners: &[Corner],
    min_brake_pct: f32,
) -> Vec<CornerCue> {
    // Start at full throttle, so a lift over the start/finish line stays in one piece.
    let Some(first) = samples.iter().position(|s| s.throttle >= 0.90) else {
        return Vec::new();
    };
    let n = samples.len();
    let lap_s = samples[n - 1].elapsed_s;
    let at = |k: usize| &samples[(first + k) % n];
    let time = |k: usize| at(k).elapsed_s + if first + k >= n { lap_s } else { 0.0 };
    let mut out = Vec::new();
    let mut armed = false;
    let mut i = 0;
    while i < n {
        let s = at(i);
        if s.throttle >= 0.90 {
            armed = true;
            i += 1;
            continue;
        }
        if !(armed && s.throttle < 0.80) {
            i += 1;
            continue;
        }
        // Lift starts at i; ends when throttle is back to >= 90%.
        let mut j = i;
        while j < n && at(j).throttle < 0.90 {
            j += 1;
        }
        armed = false;
        let dur = time(j) - time(i);
        let peak = (i..=j).map(|k| at(k).brake * 100.0).fold(0.0f32, f32::max);
        let min_dur = if corners.is_empty() { 0.30 } else { 0.20 };
        let near_corner = corners.is_empty()
            || corner_for(corners, s.dist, LIFT_TO_APEX_MAX_PCT, false).is_some();
        if peak < min_brake_pct && (min_dur..=4.0).contains(&dur) && near_corner {
            let end_pct = at(j).dist;
            let wrapped = if end_pct < s.dist { 1.0 } else { 0.0 };
            let window = circular_window(samples, (first + i) % n, end_pct + wrapped + 0.02);
            let (target_gear, min_kmh) = gear_and_min_speed(&window);
            out.push(CornerCue {
                turn: 0,
                kind: CueKind::Lift,
                start_pct: s.dist,
                end_pct,
                peak_brake_pct: round1(peak),
                target_gear,
                min_speed_kmh: min_kmh,
            });
        }
        i = j + 1;
    }
    out
}

/// Every cue of the reference lap (brakes, brushes and, if `include_lifts`, lifts),
/// in lap order, each labelled with the Turn it serves. Without corners (no LatAccel
/// channel) the cues themselves are numbered Turn 1..N.
pub fn build_cues(
    samples: &[Sample],
    corners: &[Corner],
    min_brake_pct: f32,
    min_gap_pct: f64,
    include_lifts: bool,
) -> Vec<CornerCue> {
    let mut cues = extract_brake_zones(samples, min_brake_pct, min_gap_pct);
    if include_lifts {
        cues.extend(extract_lift_cues(samples, corners, min_brake_pct));
    }
    cues.sort_by(|a, b| a.start_pct.total_cmp(&b.start_pct));
    if corners.is_empty() {
        for (k, c) in cues.iter_mut().enumerate() {
            c.turn = k + 1;
        }
        return cues;
    }
    for c in &mut cues {
        if let Some(corner) = corner_for(corners, c.start_pct, CUE_TO_APEX_MAX_PCT, true) {
            c.turn = corner.turn;
        }
    }
    // A lift for a turn that already has a braking cue is redundant.
    let braked_turns: Vec<usize> = cues
        .iter()
        .filter(|c| !c.is_lift())
        .map(|c| c.turn)
        .collect();
    cues.retain(|c| !c.is_lift() || !braked_turns.contains(&c.turn));
    cues
}

/// Minimum sane reference lap length in samples (~3.3 s at 60 Hz).
const MIN_REF_SAMPLES: usize = 200;
/// Largest allowed LapDistPct hole between consecutive reference samples.
const MAX_REF_GAP_PCT: f64 = 0.03;
/// Backwards LapDistPct jitter tolerated between consecutive samples.
const MAX_REF_BACKSTEP_PCT: f64 = 0.002;

/// Reject reference laps that cannot drive live coaching: partial laps (must cover
/// `<= 0.05` .. `>= 0.95`), non-finite / out-of-range or non-monotonic samples, and
/// big holes in distance.
pub fn validate_reference_coverage(samples: &[Sample]) -> Result<()> {
    if samples.len() < MIN_REF_SAMPLES {
        return Err(anyhow!(
            "reference lap has only {} samples (need {MIN_REF_SAMPLES})",
            samples.len()
        ));
    }
    let (first, last) = (&samples[0], &samples[samples.len() - 1]);
    if first.dist > 0.05 || last.dist < 0.95 {
        return Err(anyhow!(
            "reference lap only covers {:.1}%..{:.1}% of the lap (need <= 5% .. >= 95%)",
            first.dist * 100.0,
            last.dist * 100.0
        ));
    }
    for (i, w) in samples.windows(2).enumerate() {
        let (p, c) = (&w[0], &w[1]);
        let finite = c.dist.is_finite() && c.elapsed_s.is_finite() && c.speed_ms.is_finite();
        if !finite || !(0.0..=1.0001).contains(&c.dist) || c.speed_ms < 0.0 {
            return Err(anyhow!("reference sample {} is invalid", i + 1));
        }
        if c.elapsed_s < p.elapsed_s {
            return Err(anyhow!(
                "reference lap time runs backwards at sample {}",
                i + 1
            ));
        }
        if c.dist < p.dist - MAX_REF_BACKSTEP_PCT {
            return Err(anyhow!(
                "reference distance runs backwards at sample {}",
                i + 1
            ));
        }
        if c.dist - p.dist > MAX_REF_GAP_PCT {
            return Err(anyhow!(
                "reference lap has a {:.1}% gap at {:.1}%",
                (c.dist - p.dist) * 100.0,
                p.dist * 100.0
            ));
        }
    }
    // All elapsed values were checked finite above, so `<=` is a total comparison here.
    if last.elapsed_s <= first.elapsed_s {
        return Err(anyhow!("reference lap has no elapsed time"));
    }
    Ok(())
}

fn round1(v: f32) -> f32 {
    (v * 10.0).round() / 10.0
}

fn round_to(v: f64, digits: i32) -> f64 {
    let m = 10f64.powi(digits);
    (v * m).round() / m
}

/// Interpolated reference channels at one LapDistPct.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RefPoint {
    pub brake: f32,
    pub throttle: f32,
    pub speed_kmh: f32,
    /// Steering wheel angle in degrees (sign as reported by iRacing).
    pub steer_deg: f32,
    pub elapsed_s: f64,
}

/// Distance-indexed lookup table: `LOOKUP_BUCKETS + 1` evenly spaced entries over
/// `0.0..=1.0` LapDistPct. Queries are O(1) (index + linear interpolation).
#[derive(Debug, Clone)]
pub struct RefLookup {
    brake: Vec<f32>,
    throttle: Vec<f32>,
    speed_kmh: Vec<f32>,
    steer_deg: Vec<f32>,
    elapsed_s: Vec<f64>,
    buckets: usize,
    pub lap_time_s: f64,
    pub max_speed_kmh: f32,
    pub max_abs_steer_deg: f32,
}

impl RefLookup {
    pub fn build(samples: &[Sample], track_length_m: f64) -> Option<Self> {
        Self::build_with(samples, track_length_m, LOOKUP_BUCKETS)
    }

    pub fn build_with(samples: &[Sample], track_length_m: f64, buckets: usize) -> Option<Self> {
        if samples.len() < 2 || buckets < 2 {
            return None;
        }
        // Enforce monotonic distance (tiny backwards jitter happens in real data).
        let mut d: Vec<f64> = Vec::with_capacity(samples.len());
        let mut m = f64::NEG_INFINITY;
        for s in samples {
            m = m.max(s.dist);
            d.push(m);
        }
        let n = samples.len();
        let len = track_length_m.max(1.0);
        let mut t = RefLookup {
            brake: Vec::with_capacity(buckets + 1),
            throttle: Vec::with_capacity(buckets + 1),
            speed_kmh: Vec::with_capacity(buckets + 1),
            steer_deg: Vec::with_capacity(buckets + 1),
            elapsed_s: Vec::with_capacity(buckets + 1),
            buckets,
            lap_time_s: 0.0,
            max_speed_kmh: 0.0,
            max_abs_steer_deg: 0.0,
        };
        let deg = |s: &Sample| s.steer_rad.to_degrees();
        let mut j = 0usize;
        for b in 0..=buckets {
            let x = b as f64 / buckets as f64;
            while j + 1 < n && d[j + 1] <= x {
                j += 1;
            }
            let (br, th, sp, st, el) = if x <= d[0] {
                let s = &samples[0];
                let back = (d[0] - x) * len / (s.speed_ms.max(1.0) as f64);
                (
                    s.brake,
                    s.throttle,
                    s.kmh(),
                    deg(s),
                    (s.elapsed_s - back).max(0.0),
                )
            } else if j + 1 >= n {
                let s = &samples[n - 1];
                let fwd = (x - d[n - 1]) * len / (s.speed_ms.max(1.0) as f64);
                (s.brake, s.throttle, s.kmh(), deg(s), s.elapsed_s + fwd)
            } else {
                let (a, c) = (&samples[j], &samples[j + 1]);
                let span = d[j + 1] - d[j];
                let f = if span > 1e-12 {
                    ((x - d[j]) / span).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let ff = f as f32;
                (
                    a.brake + (c.brake - a.brake) * ff,
                    a.throttle + (c.throttle - a.throttle) * ff,
                    a.kmh() + (c.kmh() - a.kmh()) * ff,
                    deg(a) + (deg(c) - deg(a)) * ff,
                    a.elapsed_s + (c.elapsed_s - a.elapsed_s) * f,
                )
            };
            t.brake.push(br);
            t.throttle.push(th);
            t.speed_kmh.push(sp);
            t.steer_deg.push(if st.is_finite() { st } else { 0.0 });
            t.elapsed_s.push(el);
            t.max_speed_kmh = t.max_speed_kmh.max(sp);
            if st.is_finite() {
                t.max_abs_steer_deg = t.max_abs_steer_deg.max(st.abs());
            }
        }
        t.lap_time_s = t.elapsed_s[buckets];
        Some(t)
    }

    fn interp(&self, x: f64) -> RefPoint {
        let pos = x * self.buckets as f64;
        let i = (pos.floor() as usize).min(self.buckets - 1);
        let f = (pos - i as f64).clamp(0.0, 1.0);
        let ff = f as f32;
        let lerp = |v: &[f32]| v[i] + (v[i + 1] - v[i]) * ff;
        RefPoint {
            brake: lerp(&self.brake),
            throttle: lerp(&self.throttle),
            speed_kmh: lerp(&self.speed_kmh),
            steer_deg: lerp(&self.steer_deg),
            elapsed_s: self.elapsed_s[i] + (self.elapsed_s[i + 1] - self.elapsed_s[i]) * f,
        }
    }

    /// Reference channels at a live LapDistPct (wraps across 1.0 -> 0.0).
    pub fn at(&self, dist: f64) -> RefPoint {
        let x = if dist.is_finite() {
            dist.rem_euclid(1.0)
        } else {
            0.0
        };
        self.interp(x)
    }

    /// Reference elapsed time at `dist` clamped to `0..=1` (1.0 -> full lap time).
    /// Use this (not `at`, which wraps 1.0 -> 0.0) for the live delta so the
    /// finish-line sample never compares against the start of the lap.
    pub fn elapsed_at(&self, dist: f64) -> f64 {
        let x = if dist.is_finite() {
            dist.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.interp(x).elapsed_s
    }

    /// Reference time to drive forward from `from_pct` to `to_pct`, wrapping across
    /// Start/Finish (`ref_elapsed(to) - ref_elapsed(from)`, plus a lap when `to < from`).
    /// This is what times the countdown beeps: it is independent of the live speed, so
    /// the 0.5 s beats stay evenly spaced even while accelerating down a straight.
    pub fn forward_time(&self, from_pct: f64, to_pct: f64) -> f64 {
        let wrap = |v: f64| {
            if v.is_finite() {
                v.rem_euclid(1.0)
            } else {
                0.0
            }
        };
        let (a, b) = (wrap(from_pct), wrap(to_pct));
        let t = if b >= a {
            self.elapsed_at(b) - self.elapsed_at(a)
        } else {
            (self.lap_time_s - self.elapsed_at(a)) + self.elapsed_at(b)
        };
        t.max(0.0)
    }

    /// LapDistPct the reference reaches `secs` before it reaches `to_pct` (wrapping back
    /// across Start/Finish): the inverse of `forward_time`.
    pub fn pct_before(&self, to_pct: f64, secs: f64) -> f64 {
        let to = if to_pct.is_finite() {
            to_pct.rem_euclid(1.0)
        } else {
            0.0
        };
        let lap = self.lap_time_s.max(1e-9);
        let target = (self.elapsed_at(to) - secs.max(0.0)).rem_euclid(lap);
        let e = &self.elapsed_s;
        // First bucket edge at or past `target` (elapsed is non-decreasing).
        let i = e.partition_point(|&v| v < target).clamp(1, self.buckets);
        let (a, b) = (e[i - 1], e[i]);
        let f = if b > a {
            ((target - a) / (b - a)).clamp(0.0, 1.0)
        } else {
            0.0
        };
        ((i - 1) as f64 + f) / self.buckets as f64
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WindowSummary {
    /// LapDistPct * 100 where brake first rises above 10%, or -1.
    pub first_brake_pct: f64,
    pub peak_brake_pct: f64,
    /// Internal only (never sent to the LLM: no speedo numbers on the radio).
    #[serde(skip)]
    pub min_kmh: f64,
    #[serde(skip)]
    pub exit_kmh: f64,
    pub coast_s: f64,
    pub abs_s: f64,
    pub min_gear: i32,
    /// Peak |steering wheel angle| in the window (degrees).
    pub peak_steer_deg: f64,
    /// Throttle lifts after the initial pickup on corner exit.
    pub throttle_pumps: u32,
    pub time_s: f64,
}

/// Actionable feet-and-hands differences for one Turn (driver minus reference).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TurnDelta {
    pub turn: usize,
    pub kind: CueKind,
    pub dist_pct: f64,
    pub target_gear: i32,
    /// Positive = driver slower than reference through this turn.
    pub time_loss_s: f64,
    /// Negative = driver braked earlier than reference, positive = later.
    pub brake_diff_m: Option<f64>,
    /// Peak brake % difference (positive = too hard, negative = too soft).
    pub peak_brake_diff: f64,
    /// Extra seconds with ABS active.
    pub abs_diff_s: f64,
    /// Driver braked where the reference only lifted or stayed flat.
    pub unnecessary_brake: bool,
    /// Extra coasting (no brake, no throttle): trail brake dropped too early.
    pub coast_diff_s: f64,
    /// Throttle lifts after the initial pickup beyond what the reference did.
    pub throttle_double_pumps: u32,
    /// Peak |steer| minus reference peak |steer| (positive = over-turning).
    pub excess_steer_deg: f64,
    pub driver: WindowSummary,
    #[serde(rename = "ref")]
    pub reference: WindowSummary,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LapComparison {
    pub driver_lap_s: f64,
    pub ref_lap_s: f64,
    pub total_delta_s: f64,
    /// Up to 3 turns, worst first.
    pub worst_turns: Vec<TurnDelta>,
}

impl LapComparison {
    /// Compact (~300-token) JSON for the LLM prompt.
    pub fn to_compact_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".to_string())
    }
}

/// Reference/driver time between unwrapped lap positions `d0 < d1` (either may lie
/// outside `0..=1`; the part past the line is taken from the other end of the lap).
fn circular_time(lookup: &RefLookup, d0: f64, d1: f64) -> f64 {
    if d0 < 0.0 {
        (lookup.lap_time_s - lookup.elapsed_at(d0 + 1.0)) + lookup.elapsed_at(d1)
    } else if d1 > 1.0 {
        (lookup.lap_time_s - lookup.elapsed_at(d0)) + lookup.elapsed_at(d1 - 1.0)
    } else {
        lookup.elapsed_at(d1) - lookup.elapsed_at(d0)
    }
}

/// Samples in lap order between unwrapped positions `d0 < d1`, continuing across S/F.
fn circular_segment(samples: &[Sample], d0: f64, d1: f64) -> Vec<&Sample> {
    if d0 < 0.0 {
        let tail = samples.iter().filter(|s| s.dist >= d0 + 1.0);
        tail.chain(samples.iter().filter(|s| s.dist <= d1))
            .collect()
    } else if d1 > 1.0 {
        let tail = samples.iter().filter(|s| s.dist >= d0);
        tail.chain(samples.iter().filter(|s| s.dist <= d1 - 1.0))
            .collect()
    } else {
        samples
            .iter()
            .filter(|s| s.dist >= d0 && s.dist <= d1)
            .collect()
    }
}

/// Count throttle lifts (>= 20 points below the running peak) after the initial pickup
/// (first >= 25% throttle after the last brake application in the window).
pub fn count_throttle_pumps(seg: &[&Sample]) -> u32 {
    let start = seg
        .iter()
        .rposition(|s| s.brake >= 0.05)
        .map(|i| i + 1)
        .unwrap_or(0);
    let (mut picked, mut lifted) = (false, false);
    let (mut peak, mut trough) = (0f32, 0f32);
    let mut pumps = 0;
    for s in &seg[start.min(seg.len())..] {
        let t = s.throttle;
        if !picked {
            if t >= 0.25 {
                picked = true;
                peak = t;
            }
            continue;
        }
        if lifted {
            trough = trough.min(t);
            if t >= trough + 0.15 {
                lifted = false;
                peak = t;
            }
        } else {
            peak = peak.max(t);
            if peak >= 0.35 && t <= peak - 0.20 {
                pumps += 1;
                lifted = true;
                trough = t;
            }
        }
    }
    pumps
}

fn summarize_window(
    samples: &[Sample],
    lookup: &RefLookup,
    d0: f64,
    d1: f64,
    hz: f64,
) -> Option<WindowSummary> {
    let seg = circular_segment(samples, d0, d1);
    if seg.is_empty() {
        return None;
    }
    // Real time per sample: a picked debrief lap has ~11 samples/s, a live one 60.
    let time_in = |active: &dyn Fn(&Sample) -> bool| -> f64 {
        (0..seg.len())
            .filter(|&i| active(seg[i]))
            .map(|i| {
                seg.get(i + 1)
                    .map(|next| next.elapsed_s - seg[i].elapsed_s)
                    .filter(|dt| (0.0..0.5).contains(dt))
                    .unwrap_or(1.0 / hz)
            })
            .sum()
    };
    // Where the brake goes on, not where the window cuts into the previous corner's braking.
    let first_brake = seg
        .windows(2)
        .find(|w| w[0].brake < 0.10 && w[1].brake >= 0.10)
        .map(|w| w[1].dist);
    let peak = seg.iter().map(|s| s.brake).fold(0.0f32, f32::max) as f64 * 100.0;
    let min_kmh = seg.iter().map(|s| s.kmh()).fold(f32::INFINITY, f32::min) as f64;
    let exit_kmh = seg[seg.len() - 1].kmh() as f64;
    let coast = time_in(&|s| s.brake < 0.02 && s.throttle < 0.05);
    let abs = time_in(&|s| s.abs_active == Some(true));
    let min_gear = seg
        .iter()
        .filter(|s| s.gear > 0)
        .map(|s| s.gear)
        .min()
        .unwrap_or(0);
    let peak_steer = seg
        .iter()
        .map(|s| s.steer_rad.to_degrees().abs())
        .filter(|v| v.is_finite())
        .fold(0.0f32, f32::max) as f64;
    Some(WindowSummary {
        first_brake_pct: first_brake.map(|d| round_to(d * 100.0, 2)).unwrap_or(-1.0),
        peak_brake_pct: round_to(peak, 1),
        min_kmh: round_to(min_kmh, 1),
        exit_kmh: round_to(exit_kmh, 1),
        coast_s: round_to(coast, 2),
        abs_s: round_to(abs, 2),
        min_gear,
        peak_steer_deg: round_to(peak_steer, 1),
        throttle_pumps: count_throttle_pumps(&seg),
        time_s: round_to(circular_time(lookup, d0, d1), 3),
    })
}

/// Signed lap-fraction difference `a - b` taking the shorter way around S/F.
fn circular_diff(a: f64, b: f64) -> f64 {
    (a - b + 0.5).rem_euclid(1.0) - 0.5
}

/// Stretch of the lap that belongs to each cue, as unwrapped positions (one end may lie outside
/// `0..=1`). Each ends where the next one starts at the latest, so no time or braking counts
/// for two corners.
pub fn cue_windows(cues: &[CornerCue]) -> Vec<(f64, f64)> {
    let n = cues.len();
    // Lap fraction from cue `i` to the one after it.
    let to_next = |i: usize| {
        if n > 1 {
            (cues[(i + 1) % n].start_pct - cues[i].start_pct).rem_euclid(1.0)
        } else {
            1.0
        }
    };
    // How far before cue `i` its window starts.
    let lead = |i: usize| (to_next((i + n - 1) % n) / 2.0).min(0.025);
    (0..n)
        .map(|i| {
            let start = cues[i].start_pct;
            let end = start + (to_next(i) - lead((i + 1) % n)).min(0.10);
            (start - lead(i), end)
        })
        .collect()
}

/// Compare a driver lap with the reference lap turn by turn (one window per cue).
pub fn compare_laps(
    driver: &[Sample],
    reference: &[Sample],
    cues: &[CornerCue],
    track_length_m: f64,
    hz: f64,
) -> Option<LapComparison> {
    let drv_lu = RefLookup::build(driver, track_length_m)?;
    let ref_lu = RefLookup::build(reference, track_length_m)?;
    let ref_has_abs = reference.iter().any(|s| s.abs_active.is_some());
    let mut diffs: Vec<TurnDelta> = cues
        .iter()
        .zip(cue_windows(cues))
        .filter_map(|(z, (d0, d1))| {
            // Windows are evaluated circularly, so a cue near S/F keeps its full window.
            let drv = summarize_window(driver, &drv_lu, d0, d1, hz)?;
            let rf = summarize_window(reference, &ref_lu, d0, d1, hz)?;
            let brake_diff_m = (z.kind != CueKind::Lift
                && drv.first_brake_pct >= 0.0
                && rf.first_brake_pct >= 0.0)
                .then(|| {
                    round_to(
                        circular_diff(drv.first_brake_pct / 100.0, rf.first_brake_pct / 100.0)
                            * track_length_m,
                        1,
                    )
                });
            Some(TurnDelta {
                turn: z.turn,
                kind: z.kind,
                dist_pct: round_to(z.start_pct * 100.0, 1),
                target_gear: z.target_gear,
                time_loss_s: round_to(drv.time_s - rf.time_s, 3),
                brake_diff_m,
                peak_brake_diff: round_to(drv.peak_brake_pct - rf.peak_brake_pct, 1),
                abs_diff_s: if ref_has_abs {
                    round_to(drv.abs_s - rf.abs_s, 2)
                } else {
                    0.0
                },
                unnecessary_brake: rf.peak_brake_pct < 5.0 && drv.peak_brake_pct >= 10.0,
                coast_diff_s: round_to(drv.coast_s - rf.coast_s, 2),
                throttle_double_pumps: drv.throttle_pumps.saturating_sub(rf.throttle_pumps),
                excess_steer_deg: round_to(drv.peak_steer_deg - rf.peak_steer_deg, 1),
                driver: drv,
                reference: rf,
            })
        })
        .collect();
    diffs.sort_by(|a, b| b.time_loss_s.total_cmp(&a.time_loss_s));
    diffs.truncate(3);
    Some(LapComparison {
        driver_lap_s: round_to(drv_lu.lap_time_s, 3),
        ref_lap_s: round_to(ref_lu.lap_time_s, 3),
        total_delta_s: round_to(drv_lu.lap_time_s - ref_lu.lap_time_s, 3),
        worst_turns: diffs,
    })
}

/// Synthetic lap generator shared by unit tests across modules.
#[cfg(test)]
pub(crate) mod testutil {
    use super::{Sample, G};

    /// A `length_m` lap at 60 Hz: 50 m/s straights, with each `(start_pct, peak, len_pct)`
    /// zone braking at `peak` (0..1) while decelerating to 20 m/s in gear 2, followed by
    /// a 1.3 G corner (steering 1.2 rad) through the second half of the braking and
    /// the first half of the exit.
    pub fn synthetic_lap(
        length_m: f64,
        zones: &[(f64, f32, f64)],
        slow_factor: f64,
    ) -> Vec<Sample> {
        synthetic_lap_with_lifts(length_m, zones, &[], slow_factor)
    }

    /// Like `synthetic_lap`, plus `(start_pct, len_pct)` throttle lifts (100% -> 50%,
    /// no brake) into a 1.0 G corner.
    pub fn synthetic_lap_with_lifts(
        length_m: f64,
        zones: &[(f64, f32, f64)],
        lifts: &[(f64, f64)],
        slow_factor: f64,
    ) -> Vec<Sample> {
        let mut out = Vec::new();
        let mut dist = 0.0f64;
        let mut t = 0.0f64;
        let dt = 1.0 / 60.0;
        while dist < 1.0 {
            let mut speed = 50.0f32;
            let mut brake = 0.0f32;
            let mut throttle = 1.0f32;
            let mut gear = 5;
            let mut lat = 0.0f32;
            let mut steer = 0.0f32;
            for &(start, len) in lifts {
                let rel = (dist - start).rem_euclid(1.0);
                if rel < len {
                    speed = 50.0 - 6.0 * (rel / len) as f32;
                    throttle = 0.5;
                } else if rel < len + 0.01 {
                    speed = 44.0 + 6.0 * ((rel - len) / 0.01) as f32;
                }
                if rel >= len * 0.3 && rel < len + 0.006 {
                    lat = 1.0 * G;
                    steer = 0.9;
                }
            }
            for &(start, peak, len) in zones {
                // Circular, so a zone may span S/F (e.g. start 0.98, len 0.04).
                let rel = (dist - start).rem_euclid(1.0);
                if rel < len {
                    let f = (rel / len) as f32;
                    speed = 50.0 - 30.0 * f;
                    brake = peak;
                    throttle = 0.0;
                    gear = 2;
                } else if rel < len + 0.02 {
                    speed = 20.0 + 30.0 * ((rel - len) / 0.02) as f32;
                    throttle = 0.6;
                    gear = 3;
                }
                if rel >= len * 0.5 && rel < len + 0.01 {
                    lat = 1.3 * G;
                    steer = 1.2;
                }
            }
            let speed = (speed as f64 / slow_factor) as f32;
            out.push(Sample {
                dist,
                speed_ms: speed,
                brake,
                throttle,
                steer_rad: steer,
                gear,
                lat_accel: lat,
                abs_active: Some(brake > 0.9),
                elapsed_s: t,
            });
            dist += speed as f64 * dt / length_m;
            t += dt;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::testutil::*;
    use super::*;

    #[test]
    fn parses_g61_csv_with_any_column_order_and_scales() {
        let csv = "Gear,LapDistPct,Speed,Throttle,Brake,ABSActive,LatAccel,SteeringWheelAngle\n\
                   3,0.999,40,100,0,False,0,0\n\
                   3,0.001,40,100,0,False,1.5,0.1\n\
                   2,0.002,30,0,85,True,-2.0,0.2\n\
                   bad,row,x,y,z,,,\n\
                   2,0.998,25,50,0,0,0,0\n\
                   2,0.0001,25,50,0,0,0,0\n";
        let s = parse_g61_csv(csv.as_bytes(), 60.0).unwrap();
        // Leading pre-S/F sample, malformed row and next-lap sample are dropped.
        assert_eq!(s.len(), 3);
        assert!((s[0].dist - 0.001).abs() < 1e-12);
        assert!(
            (s[1].brake - 0.85).abs() < 1e-6,
            "percent pedals scaled to 0..1"
        );
        assert!((s[0].throttle - 1.0).abs() < 1e-6);
        assert_eq!(s[1].abs_active, Some(true));
        assert_eq!(s[0].abs_active, Some(false));
        assert_eq!(s[1].gear, 2);
        assert!((s[1].lat_accel + 2.0).abs() < 1e-6);
        assert!((s[2].elapsed_s - 2.0 / 60.0).abs() < 1e-9);
    }

    #[test]
    fn missing_required_column_is_an_error() {
        let err = parse_g61_csv("Speed,Brake,Throttle\n1,0,1\n".as_bytes(), 60.0).unwrap_err();
        assert!(err.to_string().contains("LapDistPct"));
    }

    #[test]
    fn csv_roundtrip_and_track_length_estimate() {
        let lap = synthetic_lap(3000.0, &[(0.3, 0.9, 0.02)], 1.0);
        let parsed = parse_g61_csv(lap_csv(&lap).as_bytes(), 60.0).unwrap();
        assert_eq!(parsed.len(), lap.len());
        let est = estimate_track_length_m(&parsed);
        assert!((est - 3000.0).abs() < 30.0, "estimated {est}");
    }

    #[test]
    fn extracts_heavy_and_light_zones_and_merges_trail_taps() {
        // Zone at 0.2 heavy; two taps at 0.5/0.51 (gap < 0.035) merge; 0.8 is a light brush.
        let lap = synthetic_lap(
            3000.0,
            &[
                (0.2, 0.95, 0.03),
                (0.5, 0.7, 0.005),
                (0.51, 0.6, 0.005),
                (0.8, 0.2, 0.01),
            ],
            1.0,
        );
        let zones = extract_brake_zones(&lap, 12.0, 0.035);
        assert_eq!(zones.len(), 3, "{zones:?}");
        assert!((zones[0].start_pct - 0.2).abs() < 0.002);
        assert_eq!(zones[0].kind, CueKind::Brake);
        assert!((zones[0].peak_brake_pct - 95.0).abs() < 0.1);
        assert_eq!(zones[0].target_gear, 2);
        assert!(zones[0].min_speed_kmh < 80.0);
        assert!((zones[1].start_pct - 0.5).abs() < 0.002);
        assert!(zones[1].end_pct > 0.51, "trail-brake taps merged");
        assert!(zones[2].is_light());
        assert_eq!(zones[2].kind, CueKind::Brush);

        // Raising the threshold above the brush drops it.
        assert_eq!(extract_brake_zones(&lap, 25.0, 0.035).len(), 2);

        // Corners: one per braking event (the trail taps share one double-apex corner).
        let corners = detect_corners(&lap, DEFAULT_CORNER_MIN_LAT_G);
        assert_eq!(corners.len(), 3, "{corners:?}");
        let cues = build_cues(&lap, &corners, 12.0, 0.035, true);
        assert_eq!(
            cues.iter().map(|c| c.turn).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
    }

    #[test]
    fn corners_are_numbered_turn_1_2_3_in_lap_order() {
        // 4 corners: braking at 0.15 / 0.45 / 0.90 plus a flat-out lift corner at 0.70.
        let lap = synthetic_lap_with_lifts(
            3000.0,
            &[(0.15, 0.9, 0.02), (0.45, 0.9, 0.02), (0.90, 0.25, 0.01)],
            &[(0.70, 0.01)],
            1.0,
        );
        let corners = detect_corners(&lap, DEFAULT_CORNER_MIN_LAT_G);
        assert_eq!(
            corners.iter().map(|c| c.turn).collect::<Vec<_>>(),
            vec![1, 2, 3, 4],
            "{corners:?}"
        );
        assert!(corners.windows(2).all(|w| w[0].apex_pct < w[1].apex_pct));
        assert!(corners[0].apex_pct > 0.15 && corners[0].apex_pct < 0.2);
        assert!(corners[2].apex_pct > 0.70 && corners[2].apex_pct < 0.72);
        assert!(corners
            .iter()
            .all(|c| c.direction == 1 && c.peak_lat_g >= 0.9));
        assert!((corners[0].peak_steer_deg - 1.2f32.to_degrees()).abs() < 0.2);

        let cues = build_cues(&lap, &corners, 12.0, 0.035, true);
        let got: Vec<(usize, CueKind)> = cues.iter().map(|c| (c.turn, c.kind)).collect();
        assert_eq!(
            got,
            vec![
                (1, CueKind::Brake),
                (2, CueKind::Brake),
                (3, CueKind::Lift),
                (4, CueKind::Brush)
            ]
        );
        assert_eq!(cues[0].turn_label(), "Turn 1");
        // Lifts can be switched off; the remaining cues keep their real turn numbers.
        let no_lift = build_cues(&lap, &corners, 12.0, 0.035, false);
        assert_eq!(
            no_lift.iter().map(|c| c.turn).collect::<Vec<_>>(),
            vec![1, 2, 4]
        );
    }

    #[test]
    fn short_spikes_and_fast_kinks_are_not_corners_and_double_apexes_merge() {
        let mut lap = synthetic_lap(3000.0, &[], 1.0);
        let n = lap.len();
        // 0.1 s kerb spike at 1 G: ignored.
        for s in &mut lap[600..606] {
            s.lat_accel = G;
        }
        // A brief high-G kink at the end of a fast straight turns the car by under 10°.
        for s in &mut lap[900..945] {
            s.speed_ms = 55.0;
            s.lat_accel = G;
        }
        // Double apex: 1.0 s left, 0.3 s at 0.3 G, 1.0 s left again -> one corner.
        for s in &mut lap[2000..2060] {
            s.lat_accel = 1.1 * G;
        }
        for s in &mut lap[2060..2078] {
            s.lat_accel = 0.3 * G;
        }
        for s in &mut lap[2078..2138] {
            s.lat_accel = 1.1 * G;
        }
        // Esses: right then immediately left -> two corners.
        for s in &mut lap[3000..3060] {
            s.lat_accel = -G;
        }
        for s in &mut lap[3060..3120] {
            s.lat_accel = 1.0 * G;
        }
        // A corner spanning Start/Finish is ONE corner, numbered last (apex before the line).
        for s in &mut lap[n - 60..] {
            s.lat_accel = -1.2 * G;
        }
        for s in &mut lap[..20] {
            s.lat_accel = -0.7 * G;
        }
        let corners = detect_corners(&lap, DEFAULT_CORNER_MIN_LAT_G);
        assert_eq!(corners.len(), 4, "{corners:?}");
        assert_eq!(corners[0].direction, 1);
        assert!((corners[0].start_pct - lap[2000].dist).abs() < 0.003);
        assert!((corners[0].end_pct - lap[2137].dist).abs() < 0.003);
        assert_eq!((corners[1].direction, corners[2].direction), (-1, 1));
        let last = corners[3];
        assert_eq!(last.turn, 4);
        assert!(last.start_pct > 0.95 && last.end_pct < 0.05, "{last:?}");
        // No LatAccel channel at all -> no corners (cues fall back to sequential turns).
        let flat = synthetic_lap(3000.0, &[], 1.0)
            .into_iter()
            .map(|s| Sample {
                lat_accel: 0.0,
                ..s
            })
            .collect::<Vec<_>>();
        assert!(detect_corners(&flat, DEFAULT_CORNER_MIN_LAT_G).is_empty());
    }

    #[test]
    fn lift_cues_detected_without_braking() {
        let lap = synthetic_lap_with_lifts(3000.0, &[(0.3, 0.9, 0.02)], &[(0.6, 0.01)], 1.0);
        let corners = detect_corners(&lap, DEFAULT_CORNER_MIN_LAT_G);
        let lifts = extract_lift_cues(&lap, &corners, 12.0);
        assert_eq!(lifts.len(), 1, "{lifts:?}");
        let l = lifts[0];
        assert_eq!(l.kind, CueKind::Lift);
        assert!((l.start_pct - 0.6).abs() < 0.002, "{l:?}");
        assert!(l.end_pct > 0.6 && l.peak_brake_pct < 1.0);
        // The braking zone's throttle release is NOT a lift (it brakes).
        assert!(lifts.iter().all(|c| (c.start_pct - 0.3).abs() > 0.01));

        // A 0.1 s throttle blip on a straight (gear shift) is not a lift.
        let mut shift = synthetic_lap(3000.0, &[], 1.0);
        for s in &mut shift[1000..1006] {
            s.throttle = 0.3;
        }
        assert!(extract_lift_cues(&shift, &[], 12.0).is_empty());
        // A long lift on a straight without any corner ahead is ignored when corners are known.
        let mut straight = lap.clone();
        for s in &mut straight[200..260] {
            s.throttle = 0.5;
        }
        let lifts = extract_lift_cues(&straight, &corners, 12.0);
        assert_eq!(lifts.len(), 1);

        // Over the start/finish line: one lift, or none when it ends in braking.
        let mut line = synthetic_lap(3000.0, &[], 1.0);
        let n = line.len();
        for k in (0..10).chain(n - 10..n) {
            line[k].throttle = 0.3;
        }
        let lifts = extract_lift_cues(&line, &[], 12.0);
        assert_eq!(lifts.len(), 1);
        assert!(lifts[0].start_pct > 0.99 && lifts[0].end_pct < 0.01);
        line[5].brake = 0.9;
        assert!(extract_lift_cues(&line, &[], 12.0).is_empty());
    }

    #[test]
    fn lookup_interpolates_and_wraps() {
        let samples = vec![
            Sample {
                dist: 0.0,
                speed_ms: 10.0,
                brake: 0.0,
                throttle: 1.0,
                steer_rad: 0.0,
                elapsed_s: 0.0,
                ..Default::default()
            },
            Sample {
                dist: 0.5,
                speed_ms: 20.0,
                brake: 1.0,
                throttle: 0.0,
                steer_rad: -1.0,
                elapsed_s: 50.0,
                ..Default::default()
            },
            Sample {
                dist: 1.0,
                speed_ms: 10.0,
                brake: 0.0,
                throttle: 1.0,
                elapsed_s: 100.0,
                ..Default::default()
            },
        ];
        let lu = RefLookup::build(&samples, 1000.0).unwrap();
        let p = lu.at(0.25);
        assert!((p.brake - 0.5).abs() < 1e-4);
        assert!((p.throttle - 0.5).abs() < 1e-4);
        assert!((p.speed_kmh - 54.0).abs() < 0.01);
        assert!((p.steer_deg + 0.5f32.to_degrees()).abs() < 1e-3);
        assert!((lu.max_abs_steer_deg - 1.0f32.to_degrees()).abs() < 1e-3);
        assert!((p.elapsed_s - 25.0).abs() < 1e-6);
        assert!((lu.at(1.25).elapsed_s - 25.0).abs() < 1e-6, "wraps");
        assert!(
            (lu.at(-0.75).elapsed_s - 25.0).abs() < 1e-6,
            "wraps negative"
        );
        assert!((lu.elapsed_at(1.0) - 100.0).abs() < 1e-6);
        assert!((lu.lap_time_s - 100.0).abs() < 1e-6);
        assert!((lu.max_speed_kmh - 72.0).abs() < 0.01);
        // Fine-grained: between bucket boundaries.
        assert!((lu.at(0.1234).elapsed_s - 12.34).abs() < 1e-6);
        // Forward reference time, wrapping across S/F.
        assert!((lu.forward_time(0.25, 0.5) - 25.0).abs() < 1e-6);
        assert!((lu.forward_time(0.9, 0.1) - 20.0).abs() < 1e-6);
        assert!((lu.forward_time(0.4, 0.4)).abs() < 1e-9);
        assert!((lu.pct_before(0.5, 25.0) - 0.25).abs() < 1e-9);
        assert!((lu.pct_before(0.1, 20.0) - 0.9).abs() < 1e-9, "wraps back");
    }

    #[test]
    fn lookup_extrapolates_partial_laps() {
        let samples = vec![
            Sample {
                dist: 0.1,
                speed_ms: 10.0,
                elapsed_s: 0.0,
                ..Default::default()
            },
            Sample {
                dist: 0.9,
                speed_ms: 10.0,
                elapsed_s: 80.0,
                ..Default::default()
            },
        ];
        let lu = RefLookup::build(&samples, 1000.0).unwrap();
        assert_eq!(lu.at(0.0).elapsed_s, 0.0);
        assert!((lu.elapsed_at(1.0) - 90.0).abs() < 1e-6);
        assert!(RefLookup::build(&samples[..1], 1000.0).is_none());
    }

    fn ref_cues(lap: &[Sample]) -> Vec<CornerCue> {
        let corners = detect_corners(lap, DEFAULT_CORNER_MIN_LAT_G);
        build_cues(lap, &corners, 12.0, 0.035, true)
    }

    #[test]
    fn compare_laps_finds_the_slow_turn() {
        let ref_lap = synthetic_lap(3000.0, &[(0.2, 0.9, 0.02), (0.6, 0.9, 0.02)], 1.0);
        // Driver: identical except brakes earlier and is slower through turn 2.
        let drv = synthetic_lap(3000.0, &[(0.2, 0.9, 0.02), (0.59, 0.9, 0.03)], 1.0);
        let cues = ref_cues(&ref_lap);
        let cmp = compare_laps(&drv, &ref_lap, &cues, 3000.0, 60.0).unwrap();
        assert!(cmp.total_delta_s > 0.1, "{cmp:?}");
        let worst = &cmp.worst_turns[0];
        assert_eq!(worst.turn, 2);
        assert!(worst.time_loss_s > 0.1);
        let bd = worst.brake_diff_m.unwrap();
        assert!(bd < -20.0 && bd > -40.0, "braked ~30 m early: {bd}");
        assert!(!worst.unnecessary_brake);
        let json = cmp.to_compact_json();
        assert!(json.contains("\"ref\":"));
        assert!(json.contains("\"worst_turns\""));
        assert!(json.contains("\"excess_steer_deg\""));
        // No speedo numbers reach the LLM.
        assert!(!json.contains("kmh") && !json.contains("speed"), "{json}");
        assert!(!json.to_lowercase().contains("zone"), "{json}");
        // Identical laps -> ~zero delta.
        let same = compare_laps(&ref_lap, &ref_lap, &cues, 3000.0, 60.0).unwrap();
        assert!(same.total_delta_s.abs() < 1e-6);
    }

    #[test]
    fn compare_laps_reports_feet_and_hands_diffs() {
        let ref_lap = synthetic_lap_with_lifts(3000.0, &[(0.3, 0.9, 0.02)], &[(0.6, 0.01)], 1.0);
        let cues = ref_cues(&ref_lap);
        assert_eq!(cues.len(), 2);
        let mut drv = ref_lap.clone();
        for s in &mut drv {
            // Turn 2 (lift corner): driver brakes 40% instead of just lifting.
            if (0.6..0.605).contains(&s.dist) {
                s.brake = 0.4;
                s.throttle = 0.0;
            }
            // Turn 1: over-turns by ~0.5 rad and double-pumps the throttle on exit.
            if (0.31..0.325).contains(&s.dist) {
                s.steer_rad = 1.7;
            }
            if (0.33..0.335).contains(&s.dist) {
                s.throttle = 0.1;
            }
            // Turn 1: drops the trail brake early and coasts.
            if (0.315..0.32).contains(&s.dist) {
                s.brake = 0.0;
                s.throttle = 0.0;
            }
        }
        let cmp = compare_laps(&drv, &ref_lap, &cues, 3000.0, 60.0).unwrap();
        let t1 = cmp.worst_turns.iter().find(|t| t.turn == 1).unwrap();
        assert!(t1.excess_steer_deg > 25.0, "{t1:?}");
        assert_eq!(t1.throttle_double_pumps, 1, "{t1:?}");
        assert!(t1.coast_diff_s > 0.2, "{t1:?}");
        assert!(!t1.unnecessary_brake);
        let t2 = cmp.worst_turns.iter().find(|t| t.turn == 2).unwrap();
        assert_eq!(t2.kind, CueKind::Lift);
        assert!(t2.unnecessary_brake, "{t2:?}");
        assert!(t2.brake_diff_m.is_none());
        assert_eq!(t2.throttle_double_pumps, 0);
    }

    #[test]
    fn throttle_pump_counter() {
        let mk = |thr: &[f32]| -> Vec<Sample> {
            thr.iter()
                .map(|&t| Sample {
                    throttle: t,
                    ..Default::default()
                })
                .collect()
        };
        let count = |v: &[Sample]| count_throttle_pumps(&v.iter().collect::<Vec<_>>());
        assert_eq!(count(&mk(&[0.0, 0.3, 0.6, 0.9, 1.0])), 0, "smooth squeeze");
        assert_eq!(count(&mk(&[0.0, 0.5, 0.8, 0.4, 0.7, 1.0])), 1);
        assert_eq!(count(&mk(&[0.0, 0.6, 0.2, 0.7, 0.3, 1.0])), 2);
        let mut braking = mk(&[0.8, 0.2, 0.0, 0.0, 0.5, 1.0]);
        braking[2].brake = 0.8;
        assert_eq!(count(&braking), 0, "lift before braking is not a pump");
    }

    #[test]
    fn corners_close_together_each_keep_their_braking_point() {
        let mut lap = synthetic_lap(5000.0, &[(0.5, 0.7, 0.005), (0.53, 0.6, 0.005)], 1.0);
        for s in &mut lap {
            s.throttle = if s.brake > 0.0 { 0.0 } else { 1.0 };
        }
        assert_eq!(extract_brake_zones(&lap, 12.0, 0.035).len(), 2);
        // Off the throttle in between, it is one corner.
        for s in lap.iter_mut().filter(|s| (0.5..0.54).contains(&s.dist)) {
            s.throttle = 0.0;
        }
        assert_eq!(extract_brake_zones(&lap, 12.0, 0.035).len(), 1);
    }

    #[test]
    fn braking_across_start_finish_is_one_zone() {
        // Continuous braking 0.98 -> 0.02, plus a normal zone mid-lap.
        let lap = synthetic_lap(3000.0, &[(0.4, 0.9, 0.02), (0.98, 0.9, 0.04)], 1.0);
        assert!(lap[0].brake > 0.5 && lap[lap.len() - 1].brake > 0.5);
        let zones = extract_brake_zones(&lap, 12.0, 0.035);
        assert_eq!(zones.len(), 2, "{zones:?}");
        let z = &zones[1];
        assert!((z.start_pct - 0.98).abs() < 0.002, "{z:?}");
        assert!(z.end_pct < 0.03 && z.end_pct > 0.015, "wrapped end: {z:?}");
        assert!(!z.is_light());
        assert_eq!(z.target_gear, 2, "apex search continues past the line");
        assert!(z.min_speed_kmh < 80.0, "{z:?}");
        // Its corner's apex lies just after the line, so it is Turn 1 and 0.4 is Turn 2.
        let cues = ref_cues(&lap);
        let s_f = cues.iter().find(|c| c.start_pct > 0.9).unwrap();
        assert_eq!(s_f.turn, 1, "{cues:?}");
        assert_eq!(cues.iter().find(|c| c.start_pct < 0.5).unwrap().turn, 2);
    }

    #[test]
    fn corner_windows_do_not_overlap() {
        let lap = synthetic_lap(3000.0, &[(0.3, 0.9, 0.02), (0.36, 0.9, 0.02)], 1.0);
        let w = cue_windows(&ref_cues(&lap));
        assert_eq!(w.len(), 2, "{w:?}");
        assert!(w[0].1 <= w[1].0 + 1e-9, "{w:?}");
    }

    #[test]
    fn abs_is_not_compared_with_a_reference_that_lacks_the_channel() {
        let mut reference = synthetic_lap(3000.0, &[(0.4, 0.5, 0.02)], 1.0);
        let mut drv = reference.clone();
        for s in &mut drv {
            s.abs_active = Some(s.brake > 0.1);
        }
        let cues = ref_cues(&reference);
        let diff = |r: &[Sample]| {
            compare_laps(&drv, r, &cues, 3000.0, 60.0)
                .unwrap()
                .worst_turns[0]
                .abs_diff_s
        };
        assert!(diff(&reference) > 0.3);
        for s in &mut reference {
            s.abs_active = None;
        }
        assert_eq!(diff(&reference), 0.0);
    }

    #[test]
    fn comparison_window_wraps_across_start_finish() {
        let ref_lap = synthetic_lap(3000.0, &[(0.4, 0.9, 0.02), (0.98, 0.9, 0.04)], 1.0);
        let drv = synthetic_lap(3000.0, &[(0.4, 0.9, 0.02), (0.975, 0.9, 0.05)], 1.0);
        let cues = ref_cues(&ref_lap);
        let cmp = compare_laps(&drv, &ref_lap, &cues, 3000.0, 60.0).unwrap();
        let w = &cmp.worst_turns[0];
        assert_eq!(w.turn, 1, "{cmp:?}");
        assert!(w.time_loss_s > 0.05, "{w:?}");
        let bd = w.brake_diff_m.unwrap();
        assert!(
            bd < -10.0 && bd > -20.0,
            "braked ~15 m early, not a lap: {bd}"
        );
        let same = compare_laps(&ref_lap, &ref_lap, &cues, 3000.0, 60.0).unwrap();
        assert!(same.worst_turns.iter().all(|z| z.time_loss_s.abs() < 1e-6));
    }

    #[test]
    fn live_elapsed_clamps_at_the_line() {
        let lap = synthetic_lap(3000.0, &[(0.3, 0.9, 0.02)], 1.0);
        let lu = RefLookup::build(&lap, 3000.0).unwrap();
        assert!((lu.elapsed_at(1.0) - lu.lap_time_s).abs() < 1e-9);
        assert!(lu.elapsed_at(0.9999) > lu.lap_time_s - 0.1);
        assert_eq!(lu.elapsed_at(1.5), lu.lap_time_s);
    }

    #[test]
    fn reference_coverage_validation() {
        let lap = synthetic_lap(3000.0, &[(0.3, 0.9, 0.02)], 1.0);
        assert!(validate_reference_coverage(&lap).is_ok());
        // Partial laps.
        let late_start: Vec<Sample> = lap.iter().copied().filter(|s| s.dist > 0.1).collect();
        assert!(validate_reference_coverage(&late_start).is_err());
        let early_end: Vec<Sample> = lap.iter().copied().filter(|s| s.dist < 0.9).collect();
        assert!(validate_reference_coverage(&early_end).is_err());
        // Hole in the middle.
        let holed: Vec<Sample> = lap
            .iter()
            .copied()
            .filter(|s| !(0.5..0.6).contains(&s.dist))
            .collect();
        assert!(validate_reference_coverage(&holed).is_err());
        // Time running backwards.
        let mut bad = lap.clone();
        bad[100].elapsed_s = -1.0;
        assert!(validate_reference_coverage(&bad).is_err());
        assert!(validate_reference_coverage(&lap[..50]).is_err());
    }

    #[test]
    fn time_to_line_accepts_clamped_samples_at_the_line() {
        assert_eq!(time_to_line(0.0, 0.0, 1.0 / 60.0), Some(0.0));
        assert_eq!(time_to_line(0.0, -0.01, 1.0 / 60.0), None);
        assert_eq!(time_to_line(0.001, 0.0, 1.0 / 60.0), None);
        // A Cadwell Park lap from Garage 61, and one that starts further into the lap.
        assert!(time_to_line(0.00108, 0.00058, 1.0 / 60.0).is_some());
        assert_eq!(time_to_line(0.00174, 0.00058, 1.0 / 60.0), None);
    }
}
