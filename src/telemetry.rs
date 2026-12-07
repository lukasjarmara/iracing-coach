//! Garage 61 CSV parsing, braking-zone detection, O(1) distance-indexed reference
//! lookup and corner-by-corner lap comparison.

use anyhow::{anyhow, Context, Result};
use serde::Serialize;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

/// Garage 61 / iRacing telemetry sample rate.
pub const DEFAULT_HZ: f64 = 60.0;
/// Number of LapDistPct buckets in the reference lookup table.
pub const LOOKUP_BUCKETS: usize = 1000;
/// Brake pressure below which a braking event is considered released.
const RELEASE_BRAKE_PCT: f32 = 4.0;
/// Peak brake below this is a "light brush" zone.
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
    pub abs_active: bool,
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

fn parse_bool(s: &str) -> bool {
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
            dist,
            speed_ms: speed as f32,
            brake: brake as f32,
            throttle: throttle as f32,
            steer_rad: opt(i_steer).unwrap_or(0.0) as f32,
            gear: opt(i_gear).unwrap_or(0.0).round() as i32,
            lat_accel: opt(i_lat).unwrap_or(0.0) as f32,
            abs_active: i_abs
                .and_then(|i| rec.get(i))
                .map(parse_bool)
                .unwrap_or(false),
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

    let (start, end) = lap_bounds(&out);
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

/// Trim samples from the previous lap (leading `dist > 0.5` before S/F) and the next
/// lap (after the distance wraps back to ~0). Returns a `start..end` range.
fn lap_bounds(s: &[Sample]) -> (usize, usize) {
    let mut start = 0;
    if s.first().map(|x| x.dist > 0.5).unwrap_or(false) {
        while start < s.len() && s[start].dist > 0.5 {
            start += 1;
        }
        if start >= s.len() {
            start = 0; // whole file is a partial lap; keep it
        }
    }
    let mut end = s.len();
    for i in (start + 1)..s.len() {
        if s[i].dist < s[i - 1].dist - 0.5 {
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

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct BrakeZone {
    /// 1-based zone number in lap order.
    pub index: usize,
    /// LapDistPct where the reference driver starts braking.
    pub start_pct: f64,
    /// LapDistPct where the brake is released.
    pub end_pct: f64,
    /// 0..100
    pub peak_brake_pct: f32,
    /// Lowest gear reached in the corner.
    pub target_gear: i32,
    /// Apex (minimum) speed.
    pub min_speed_kmh: f32,
    /// Peak < 30% brake: a light "brush" rather than a full stop.
    pub is_light: bool,
}

/// Auto-detect braking zones: rising edge at `min_brake_pct`, release below 4%,
/// events separated by less than `min_gap_pct` lap distance (trail-brake taps) merge.
///
/// The lap is treated as circular: braking that is still on at the end of the lap and
/// already on at its start (a zone spanning Start/Finish, `1.0 -> 0.0`) is merged into
/// ONE zone starting before the line (`end_pct < start_pct` marks such a wrapped zone).
pub fn extract_brake_zones(
    samples: &[Sample],
    min_brake_pct: f32,
    min_gap_pct: f64,
) -> Vec<BrakeZone> {
    let n = samples.len();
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
            if i - start >= 3 {
                raw.push((start, i));
            }
        }
    }
    if in_zone && n - start >= 3 {
        raw.push((start, n - 1));
    }

    // (start, end) index pairs; `end < start` = wraps across S/F.
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (a, b) in raw {
        match merged.last_mut() {
            Some(last) if samples[a].dist - samples[last.1].dist < min_gap_pct => last.1 = b,
            _ => merged.push((a, b)),
        }
    }
    // Circular merge of the tail event with the head event across 1.0 -> 0.0.
    if merged.len() >= 2 {
        let (ta, tb) = merged[merged.len() - 1];
        let (ha, hb) = merged[0];
        let gap = (1.0 - samples[tb].dist).max(0.0) + samples[ha].dist.max(0.0);
        if gap < min_gap_pct {
            merged.pop();
            merged[0] = (ta, hb);
            merged.rotate_left(1);
        }
    }

    merged
        .into_iter()
        .enumerate()
        .map(|(k, (a, b))| {
            let wraps = b < a;
            // Look slightly past release (+5.5% lap) to capture apex gear & min speed,
            // continuing across S/F when the window runs past the line.
            let end_unwrapped = samples[b].dist + if wraps { 1.0 } else { 0.0 };
            let window = circular_window(samples, a, end_unwrapped + 0.055);
            let braking: Vec<&Sample> = if wraps {
                samples[a..].iter().chain(&samples[..=b]).collect()
            } else {
                samples[a..=b].iter().collect()
            };
            let peak = braking
                .iter()
                .map(|s| s.brake * 100.0)
                .fold(0.0f32, f32::max);
            let target_gear = window
                .iter()
                .filter(|s| s.gear > 0)
                .map(|s| s.gear)
                .min()
                .unwrap_or(2);
            let min_kmh = window.iter().map(|s| s.kmh()).fold(f32::INFINITY, f32::min);
            BrakeZone {
                index: k + 1,
                start_pct: samples[a].dist,
                end_pct: samples[b].dist,
                peak_brake_pct: round1(peak),
                target_gear,
                min_speed_kmh: round1(if min_kmh.is_finite() { min_kmh } else { 0.0 }),
                is_light: peak < LIGHT_ZONE_PEAK_PCT,
            }
        })
        .collect()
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
    pub elapsed_s: f64,
}

/// Distance-indexed lookup table: `LOOKUP_BUCKETS + 1` evenly spaced entries over
/// `0.0..=1.0` LapDistPct. Queries are O(1) (index + linear interpolation).
#[derive(Debug, Clone)]
pub struct RefLookup {
    brake: Vec<f32>,
    throttle: Vec<f32>,
    speed_kmh: Vec<f32>,
    elapsed_s: Vec<f64>,
    buckets: usize,
    pub lap_time_s: f64,
    pub max_speed_kmh: f32,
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
            elapsed_s: Vec::with_capacity(buckets + 1),
            buckets,
            lap_time_s: 0.0,
            max_speed_kmh: 0.0,
        };
        let mut j = 0usize;
        for b in 0..=buckets {
            let x = b as f64 / buckets as f64;
            while j + 1 < n && d[j + 1] <= x {
                j += 1;
            }
            let (br, th, sp, el) = if x <= d[0] {
                let s = &samples[0];
                let back = (d[0] - x) * len / (s.speed_ms.max(1.0) as f64);
                (s.brake, s.throttle, s.kmh(), (s.elapsed_s - back).max(0.0))
            } else if j + 1 >= n {
                let s = &samples[n - 1];
                let fwd = (x - d[n - 1]) * len / (s.speed_ms.max(1.0) as f64);
                (s.brake, s.throttle, s.kmh(), s.elapsed_s + fwd)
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
                    a.elapsed_s + (c.elapsed_s - a.elapsed_s) * f,
                )
            };
            t.brake.push(br);
            t.throttle.push(th);
            t.speed_kmh.push(sp);
            t.elapsed_s.push(el);
            t.max_speed_kmh = t.max_speed_kmh.max(sp);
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
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WindowSummary {
    /// LapDistPct * 100 where brake first exceeds 10%, or -1.
    pub first_brake_pct: f64,
    pub peak_brake_pct: f64,
    pub min_kmh: f64,
    pub exit_kmh: f64,
    pub coast_s: f64,
    pub abs_s: f64,
    pub min_gear: i32,
    pub time_s: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ZoneDelta {
    pub zone: usize,
    pub dist_pct: f64,
    pub target_gear: i32,
    /// Positive = driver slower than reference through this zone.
    pub time_loss_s: f64,
    /// Negative = driver braked earlier than reference, positive = later.
    pub brake_diff_m: Option<f64>,
    pub driver: WindowSummary,
    #[serde(rename = "ref")]
    pub reference: WindowSummary,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LapComparison {
    pub driver_lap_s: f64,
    pub ref_lap_s: f64,
    pub total_delta_s: f64,
    /// Up to 3 zones, worst first.
    pub worst_zones: Vec<ZoneDelta>,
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
    let dt = 1.0 / hz;
    let first_brake = seg.iter().find(|s| s.brake >= 0.10).map(|s| s.dist);
    let peak = seg.iter().map(|s| s.brake).fold(0.0f32, f32::max) as f64 * 100.0;
    let min_kmh = seg.iter().map(|s| s.kmh()).fold(f32::INFINITY, f32::min) as f64;
    let exit_kmh = seg[seg.len() - 1].kmh() as f64;
    let coast = seg
        .iter()
        .filter(|s| s.brake < 0.02 && s.throttle < 0.05)
        .count() as f64
        * dt;
    let abs = seg.iter().filter(|s| s.abs_active).count() as f64 * dt;
    let min_gear = seg
        .iter()
        .filter(|s| s.gear > 0)
        .map(|s| s.gear)
        .min()
        .unwrap_or(0);
    Some(WindowSummary {
        first_brake_pct: first_brake.map(|d| round_to(d * 100.0, 2)).unwrap_or(-1.0),
        peak_brake_pct: round_to(peak, 1),
        min_kmh: round_to(min_kmh, 1),
        exit_kmh: round_to(exit_kmh, 1),
        coast_s: round_to(coast, 2),
        abs_s: round_to(abs, 2),
        min_gear,
        time_s: round_to(circular_time(lookup, d0, d1), 3),
    })
}

/// Signed lap-fraction difference `a - b` taking the shorter way around S/F.
fn circular_diff(a: f64, b: f64) -> f64 {
    (a - b + 0.5).rem_euclid(1.0) - 0.5
}

/// Compare a driver lap with the reference lap zone by zone.
pub fn compare_laps(
    driver: &[Sample],
    reference: &[Sample],
    zones: &[BrakeZone],
    track_length_m: f64,
    hz: f64,
) -> Option<LapComparison> {
    let drv_lu = RefLookup::build(driver, track_length_m)?;
    let ref_lu = RefLookup::build(reference, track_length_m)?;
    let mut diffs: Vec<ZoneDelta> = zones
        .iter()
        .filter_map(|z| {
            // Windows are evaluated circularly, so a zone near S/F keeps its full window.
            let d0 = z.start_pct - 0.025;
            let d1 = z.start_pct + 0.10;
            let drv = summarize_window(driver, &drv_lu, d0, d1, hz)?;
            let rf = summarize_window(reference, &ref_lu, d0, d1, hz)?;
            let brake_diff_m =
                (drv.first_brake_pct >= 0.0 && rf.first_brake_pct >= 0.0).then(|| {
                    round_to(
                        circular_diff(drv.first_brake_pct / 100.0, rf.first_brake_pct / 100.0)
                            * track_length_m,
                        1,
                    )
                });
            Some(ZoneDelta {
                zone: z.index,
                dist_pct: round_to(z.start_pct * 100.0, 1),
                target_gear: z.target_gear,
                time_loss_s: round_to(drv.time_s - rf.time_s, 3),
                brake_diff_m,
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
        worst_zones: diffs,
    })
}

/// Synthetic lap generator shared by unit tests across modules.
#[cfg(test)]
pub(crate) mod testutil {
    use super::Sample;

    /// A `length_m` lap at 60 Hz: 50 m/s straights, with each `(start_pct, peak, len_pct)`
    /// zone braking at `peak` (0..1) while decelerating to 20 m/s in gear 2.
    pub fn synthetic_lap(
        length_m: f64,
        zones: &[(f64, f32, f64)],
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
            }
            let speed = (speed as f64 / slow_factor) as f32;
            out.push(Sample {
                dist,
                speed_ms: speed,
                brake,
                throttle,
                steer_rad: 0.0,
                gear,
                lat_accel: 0.0,
                abs_active: brake > 0.9,
                elapsed_s: t,
            });
            dist += speed as f64 * dt / length_m;
            t += dt;
        }
        out
    }

    pub fn to_csv(samples: &[Sample]) -> String {
        let mut s = String::from(
            "Speed,LapDistPct,Brake,Throttle,SteeringWheelAngle,Gear,LatAccel,ABSActive\n",
        );
        for x in samples {
            s.push_str(&format!(
                "{},{},{},{},{},{},{},{}\n",
                x.speed_ms,
                x.dist,
                x.brake,
                x.throttle,
                x.steer_rad,
                x.gear,
                x.lat_accel,
                x.abs_active
            ));
        }
        s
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
        assert!(s[1].abs_active);
        assert!(!s[0].abs_active);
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
        let parsed = parse_g61_csv(to_csv(&lap).as_bytes(), 60.0).unwrap();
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
        assert!(!zones[0].is_light);
        assert!((zones[0].peak_brake_pct - 95.0).abs() < 0.1);
        assert_eq!(zones[0].target_gear, 2);
        assert!(zones[0].min_speed_kmh < 80.0);
        assert!((zones[1].start_pct - 0.5).abs() < 0.002);
        assert!(zones[1].end_pct > 0.51, "trail-brake taps merged");
        assert!(zones[2].is_light);
        assert_eq!(
            zones.iter().map(|z| z.index).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );

        // Raising the threshold above the brush drops it.
        assert_eq!(extract_brake_zones(&lap, 25.0, 0.035).len(), 2);
    }

    #[test]
    fn lookup_interpolates_and_wraps() {
        let samples = vec![
            Sample {
                dist: 0.0,
                speed_ms: 10.0,
                brake: 0.0,
                throttle: 1.0,
                elapsed_s: 0.0,
                ..Default::default()
            },
            Sample {
                dist: 0.5,
                speed_ms: 20.0,
                brake: 1.0,
                throttle: 0.0,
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

    #[test]
    fn compare_laps_finds_the_slow_zone() {
        let ref_lap = synthetic_lap(3000.0, &[(0.2, 0.9, 0.02), (0.6, 0.9, 0.02)], 1.0);
        // Driver: identical except brakes earlier and is slower through zone 2.
        let drv = synthetic_lap(3000.0, &[(0.2, 0.9, 0.02), (0.59, 0.9, 0.03)], 1.0);
        let zones = extract_brake_zones(&ref_lap, 12.0, 0.035);
        let cmp = compare_laps(&drv, &ref_lap, &zones, 3000.0, 60.0).unwrap();
        assert!(cmp.total_delta_s > 0.1, "{cmp:?}");
        let worst = &cmp.worst_zones[0];
        assert_eq!(worst.zone, 2);
        assert!(worst.time_loss_s > 0.1);
        let bd = worst.brake_diff_m.unwrap();
        assert!(bd < -20.0 && bd > -40.0, "braked ~30 m early: {bd}");
        let json = cmp.to_compact_json();
        assert!(json.contains("\"ref\":"));
        assert!(json.contains("\"worst_zones\""));
        // Identical laps -> ~zero delta.
        let same = compare_laps(&ref_lap, &ref_lap, &zones, 3000.0, 60.0).unwrap();
        assert!(same.total_delta_s.abs() < 1e-6);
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
        assert!(!z.is_light);
        assert_eq!(z.target_gear, 2, "apex search continues past the line");
        assert!(z.min_speed_kmh < 80.0, "{z:?}");
        assert_eq!(zones[0].index, 1);
        assert_eq!(z.index, 2);
    }

    #[test]
    fn comparison_window_wraps_across_start_finish() {
        let ref_lap = synthetic_lap(3000.0, &[(0.4, 0.9, 0.02), (0.98, 0.9, 0.04)], 1.0);
        let drv = synthetic_lap(3000.0, &[(0.4, 0.9, 0.02), (0.975, 0.9, 0.05)], 1.0);
        let zones = extract_brake_zones(&ref_lap, 12.0, 0.035);
        let cmp = compare_laps(&drv, &ref_lap, &zones, 3000.0, 60.0).unwrap();
        let w = &cmp.worst_zones[0];
        assert_eq!(w.zone, 2, "{cmp:?}");
        assert!(w.time_loss_s > 0.05, "{w:?}");
        let bd = w.brake_diff_m.unwrap();
        assert!(
            bd < -10.0 && bd > -20.0,
            "braked ~15 m early, not a lap: {bd}"
        );
        let same = compare_laps(&ref_lap, &ref_lap, &zones, 3000.0, 60.0).unwrap();
        assert!(same.worst_zones.iter().all(|z| z.time_loss_s.abs() < 1e-6));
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
}
