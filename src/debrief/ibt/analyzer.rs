use crate::telemetry::{
    detect_corners, fit_to_line, time_to_line, Corner, Sample, DEFAULT_CORNER_MIN_LAT_G, G,
};
use std::collections::BTreeMap;

use crate::debrief::ibt::types::{
    CornerSegment, DebriefAnalysis, FfbStats, FuelStats, LapExcludeReason, LapSummary, ParsedIbt,
    RawTelemetryChannels, ResampledLap, StintEnvelope, TrackPoint2D, G61_LAP,
};

pub const RESAMPLE_BINS: usize = 1000;
const LOSS_RECURRENCE_THRESHOLD_SEC: f64 = 0.04;

/// Physics-based self-aligning steering torque estimator (in N·m) used when a Garage 61 CSV
/// or minimal `.ibt` does not contain `SteeringWheelTorque`.
/// Combines front-axle load transfer (braking loads front, throttle unloads front, aero scales v²)
/// with steering slip & lateral acceleration, including Pacejka-style peak-grip saturation
/// so over-driving past the front tire limit plateaus/drops off just like real FFB.
pub fn estimate_steer_force_nm(
    speed_ms: f32,
    brake_01: f32,
    throttle_01: f32,
    steer_rad: f32,
    lat_accel: Option<f32>,
) -> f32 {
    let v = speed_ms.max(0.0);
    // Front normal load factor: trail braking builds front grip, throttle shifts weight rear
    let front_load = (1.0 + 0.45 * brake_01.clamp(0.0, 1.0) - 0.22 * throttle_01.clamp(0.0, 1.0)
        + 0.00014 * v * v)
        .clamp(0.45, 2.35);

    // Slip proxy from steering input & speed (or blended with measured LatAccel when present)
    let speed_factor = (v / 42.0).clamp(0.15, 1.65);
    let steer_slip = steer_rad * speed_factor * 2.2;
    let combined_slip = match lat_accel {
        Some(la) if la.abs() > 0.05 => 0.55 * steer_slip + 0.45 * (la / 14.0),
        _ => steer_slip,
    };

    // Brush/Pacejka-like self-aligning torque curve: rises linearly, peaks around |slip| ~ 1.0,
    // then saturates/rolls off when over-steering the front axle.
    let sat = combined_slip / (1.0 + 0.48 * combined_slip * combined_slip);
    (sat * front_load * 16.5).clamp(-26.0, 26.0)
}

fn mean(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.iter().sum::<f64>() / values.len() as f64
}

pub(crate) fn median(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 0 {
        (sorted[mid - 1] + sorted[mid]) * 0.5
    } else {
        sorted[mid]
    }
}

/// Outlier-robust spread (1.4826·MAD ≈ σ for normal data): one battle lap
/// with an early lift doesn't blow up the consistency number.
pub(super) fn robust_spread(values: &[f64]) -> f64 {
    if values.len() < 2 {
        return 0.0;
    }
    let m = median(values);
    let dev: Vec<f64> = values.iter().map(|v| (v - m).abs()).collect();
    1.4826 * median(&dev)
}

fn std_dev(values: &[f64]) -> f64 {
    if values.len() < 2 {
        return 0.0;
    }
    let m = mean(values);
    let var = values.iter().map(|v| (v - m).powi(2)).sum::<f64>() / values.len() as f64;
    var.sqrt()
}

fn linear_slope(xs: &[f64], ys: &[f64]) -> Option<f64> {
    if xs.len() < 3 || xs.len() != ys.len() {
        return None;
    }
    let mx = mean(xs);
    let my = mean(ys);
    let mut num = 0.0;
    let mut den = 0.0;
    for (&x, &y) in xs.iter().zip(ys.iter()) {
        let dx = x - mx;
        num += dx * (y - my);
        den += dx * dx;
    }
    if den > 1e-9 {
        Some(num / den)
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy)]
struct RawLapSlice {
    lap_number: i32,
    start_idx: usize,
    end_idx: usize,
    /// Session time at the line. `None` when the recording does not have the car crossing it.
    start_line: Option<f64>,
    end_line: Option<f64>,
}

impl RawLapSlice {
    fn new(ch: &RawTelemetryChannels, lap_number: i32, start_idx: usize, end_idx: usize) -> Self {
        let (t, pct) = (&ch.session_time, &ch.lap_dist_pct);
        // Between two laps, unless telemetry is missing there (or the laps are separate files).
        let crossing = |i: usize| {
            let (to, past) = (1.0 - pct[i - 1], pct[i]);
            let dt = t[i] - t[i - 1];
            let wraps = (0.0..0.1).contains(&to) && (0.0..0.1).contains(&past);
            (wraps && (0.0..0.5).contains(&dt)).then(|| {
                let f = if to + past > 0.0 {
                    to / (to + past)
                } else {
                    1.0
                };
                t[i - 1] + dt * f64::from(f)
            })
        };
        let step = |i: usize| (pct[i] - pct[i - 1], t[i] - t[i - 1]);
        let start_line = (start_idx > 0)
            .then(|| crossing(start_idx))
            .flatten()
            .or_else(|| {
                let (d, dt) = step(start_idx + 1);
                Some(t[start_idx] - time_to_line(pct[start_idx], d, dt)?)
            });
        let end_line = (end_idx + 1 < ch.sample_count)
            .then(|| crossing(end_idx + 1))
            .flatten()
            .or_else(|| {
                let (d, dt) = step(end_idx);
                Some(t[end_idx] + time_to_line(1.0 - pct[end_idx], d, dt)?)
            });
        Self {
            lap_number,
            start_idx,
            end_idx,
            start_line,
            end_line,
        }
    }
}

fn segment_laps(parsed: &ParsedIbt) -> Vec<RawLapSlice> {
    let ch = &parsed.channels;
    if ch.sample_count < 2 {
        return Vec::new();
    }

    let mut slices = Vec::new();
    let mut start = 0usize;
    let mut current_lap = ch.lap[0];
    // Only fall back to LapDistPct wrap-arounds when the Lap counter never moves; otherwise a
    // tow/reset that jumps the car across the line would invent a lap number that later
    // collides with the real one.
    let lap_counter_static = ch.lap.iter().all(|&l| l == ch.lap[0]);

    for i in 1..ch.sample_count {
        let lap_changed = !lap_counter_static && ch.lap[i] != current_lap;
        let dist_wrapped =
            lap_counter_static && ch.lap_dist_pct[i - 1] > 0.85 && ch.lap_dist_pct[i] < 0.15;

        if lap_changed || dist_wrapped {
            if i - start >= 10 {
                slices.push(RawLapSlice::new(ch, current_lap, start, i - 1));
            }
            start = i;
            current_lap = if lap_changed {
                ch.lap[i]
            } else {
                current_lap + 1
            };
        }
    }

    if ch.sample_count - start >= 10 {
        slices.push(RawLapSlice::new(
            ch,
            current_lap,
            start,
            ch.sample_count - 1,
        ));
    }

    // After a reset the sim can count the same lap again. Laps are looked up by number, so
    // keep the attempt that got furthest.
    let covered = |s: &RawLapSlice| {
        let pct = &ch.lap_dist_pct[s.start_idx..=s.end_idx];
        let (lo, hi) = pct
            .iter()
            .filter(|&&d| d >= 0.0) // -1 while the car is off the track
            .fold((1.0f32, 0.0f32), |(lo, hi), &d| (lo.min(d), hi.max(d)));
        hi - lo
    };
    let mut best: BTreeMap<i32, RawLapSlice> = BTreeMap::new();
    for s in slices {
        if best
            .get(&s.lap_number)
            .is_none_or(|b| covered(&s) > covered(b))
        {
            best.insert(s.lap_number, s);
        }
    }
    best.into_values().collect()
}

/// How much steering a car needs: `per_yaw` degrees for each rad/m of path curvature (its
/// steering ratio and wheelbase) and `per_g` more for each g of cornering (its usual understeer).
#[derive(Debug, Clone, Copy)]
pub struct SteerFit {
    per_yaw: f64,
    per_g: f64,
    /// Only a tenth of the cornering is further than this from what the car needs.
    pub notable_deg: f32,
}

/// Least squares over the cornering parts of `laps`. They need a measured yaw rate and lateral g.
pub fn fit_steering<'a>(laps: impl Iterator<Item = &'a ResampledLap> + Clone) -> Option<SteerFit> {
    let cornering = |l: &ResampledLap, b: usize| l.speed_kph[b] >= 43.0 && l.lat_g[b].abs() >= 0.2;
    let (mut cc, mut cg, mut gg, mut cs, mut gs) = (0.0, 0.0, 0.0, 0.0, 0.0);
    let mut n = 0;
    for l in laps.clone() {
        for b in (0..l.bins).filter(|&b| cornering(l, b)) {
            let (c, g, s) = (
                curvature(l, b),
                f64::from(l.lat_g[b]),
                f64::from(l.steering_deg[b]),
            );
            n += 1;
            cc += c * c;
            cg += c * g;
            gg += g * g;
            cs += c * s;
            gs += g * s;
        }
    }
    let det = cc * gg - cg * cg;
    // At one constant speed the two can't be told apart.
    if det <= 1e-6 * cc * gg {
        return None;
    }
    let mut fit = SteerFit {
        per_yaw: (cs * gg - gs * cg) / det,
        per_g: (gs * cc - cs * cg) / det,
        notable_deg: 0.0,
    };
    if n < 100 || !fit.per_yaw.is_finite() || !fit.per_g.is_finite() || fit.per_yaw <= 0.0 {
        return None;
    }
    let mut off: Vec<f32> = laps
        .flat_map(|l| {
            let deg = balance(l, fit);
            (0..l.bins)
                .filter(|&b| cornering(l, b))
                .map(|b| deg[b].abs())
                .collect::<Vec<_>>()
        })
        .collect();
    off.sort_by(f32::total_cmp);
    fit.notable_deg = off[off.len() * 9 / 10];
    Some(fit)
}

fn curvature(l: &ResampledLap, b: usize) -> f64 {
    f64::from(l.yaw_rate_deg_s[b].to_radians()) / f64::from(l.speed_kph[b] / 3.6).max(6.0)
}

/// Degrees of steering short of what the car needs for the corner it is driving: above 0 the
/// rear is sliding (oversteer), below 0 the front (understeer).
pub fn balance(l: &ResampledLap, fit: SteerFit) -> Vec<f32> {
    (0..l.bins)
        .map(|b| {
            let g = f64::from(l.lat_g[b]);
            let needed = fit.per_yaw * curvature(l, b) + fit.per_g * g;
            (g.signum() * (needed - f64::from(l.steering_deg[b]))) as f32
        })
        .collect()
}

/// Computes derived vehicle dynamics channels (`yaw_rate_deg_s`, `lat_g`, `rotation_deg_s2`)
/// cleanly for both `.ibt` and Garage 61 CSV laps, using measured channels when available and
/// physics estimation when absent.
pub fn compute_dynamics_channels(
    elapsed_time: &[f32],
    speed_kph: &[f32],
    steering_deg: &[f32],
    brake_pct: &[f32],
    throttle_pct: &[f32],
    raw_lat_accel_ms2: Option<&[f32]>,
    raw_yaw_rate_rad_s: Option<&[f32]>,
) -> (Vec<f32>, Vec<f32>, Vec<f32>) {
    let n = elapsed_time.len();
    let mut yaw_deg_s = vec![0.0f32; n];
    let mut lat_g = vec![0.0f32; n];
    let mut rotation = vec![0.0f32; n];

    const WHEELBASE_M: f32 = 2.65;
    const STEER_RATIO: f32 = 13.5;

    for i in 0..n {
        let v = (speed_kph[i] / 3.6).max(0.5);
        let steer_rad = steering_deg[i].to_radians();
        let wheel_angle = steer_rad / STEER_RATIO;
        let expected_yaw_rad = (v * wheel_angle.tan() / WHEELBASE_M).clamp(-1.8, 1.8);

        let actual_yaw_rad = if let Some(yr) = raw_yaw_rate_rad_s {
            yr[i]
        } else if let Some(la) = raw_lat_accel_ms2 {
            (la[i] / v.max(6.0)).clamp(-1.8, 1.8)
        } else {
            // Estimate slight understeer when braking/over-steering, rotation on trail-brake release
            let over_steer_pen = 1.0 - (steer_rad.abs() * 0.22).min(0.28);
            let trail_rot = 1.0 + 0.08 * (brake_pct[i] / 100.0) - 0.05 * (throttle_pct[i] / 100.0);
            expected_yaw_rad * over_steer_pen * trail_rot
        };

        let actual_lat_g = if let Some(la) = raw_lat_accel_ms2 {
            la[i] / 9.81
        } else {
            (v * actual_yaw_rad / 9.81).clamp(-3.5, 3.5)
        };

        yaw_deg_s[i] = actual_yaw_rad.to_degrees();
        lat_g[i] = actual_lat_g;
    }

    // Rotation = smoothed d(yaw_rate)/dt in deg/s²
    for i in 1..n.saturating_sub(1) {
        let dt = (elapsed_time[i + 1] - elapsed_time[i - 1]).max(0.02);
        rotation[i] = ((yaw_deg_s[i + 1] - yaw_deg_s[i - 1]) / dt).clamp(-180.0, 180.0);
    }

    (yaw_deg_s, lat_g, rotation)
}

pub fn sector_times_4(lap: &ResampledLap) -> [f64; 4] {
    let b = lap.bins.saturating_sub(1);
    let q1 = b / 4;
    let q2 = b / 2;
    let q3 = (b * 3) / 4;
    let t0 = lap.elapsed_time[0] as f64;
    let t1 = lap.elapsed_time[q1] as f64;
    let t2 = lap.elapsed_time[q2] as f64;
    let t3 = lap.elapsed_time[q3] as f64;
    let t4 = lap.elapsed_time[b] as f64;
    [
        (t1 - t0).max(0.0),
        (t2 - t1).max(0.0),
        (t3 - t2).max(0.0),
        (t4 - t3).max(0.0),
    ]
}

fn resample_lap(parsed: &ParsedIbt, slice: RawLapSlice, lap_time_sec: f64) -> ResampledLap {
    let ch = &parsed.channels;
    let mut dists = Vec::with_capacity(slice.end_idx - slice.start_idx + 1);
    let mut idxs = Vec::with_capacity(slice.end_idx - slice.start_idx + 1);
    let mut max_dist = -1.0f32;
    let t0 = slice.start_line.unwrap_or(ch.session_time[slice.start_idx]);

    for i in slice.start_idx..=slice.end_idx {
        let d = ch.lap_dist_pct[i];
        if (0.0..=1.0).contains(&d) && d > max_dist {
            dists.push(d);
            idxs.push(i);
            max_dist = d;
        }
    }

    let bins = RESAMPLE_BINS;
    let mut elapsed_time = vec![0.0f32; bins];
    let mut speed_kph = vec![0.0f32; bins];
    let mut throttle_pct = vec![0.0f32; bins];
    let mut brake_pct = vec![0.0f32; bins];
    let mut steering_deg = vec![0.0f32; bins];
    let mut steer_force_nm = vec![0.0f32; bins];
    let mut steer_force_pct = vec![0.0f32; bins];
    let mut rpm = vec![0.0f32; bins];
    let mut gear = vec![0i8; bins];
    let mut resampled_la = ch.lat_accel.as_ref().map(|_| vec![0.0f32; bins]);
    let mut resampled_yr = ch.yaw_rate.as_ref().map(|_| vec![0.0f32; bins]);
    let mut abs_active = ch.abs_active.as_ref().map(|_| vec![false; bins]);
    let mut wind_along_ms = ch.wind_along_ms.as_ref().map(|_| vec![0.0f32; bins]);

    if dists.len() < 2 {
        return ResampledLap {
            lap_number: slice.lap_number,
            bins,
            elapsed_time,
            speed_kph,
            throttle_pct,
            brake_pct,
            steering_deg,
            steer_force_nm,
            steer_force_pct,
            yaw_rate_deg_s: vec![0.0; bins],
            lat_g: vec![0.0; bins],
            balance_deg: None,
            rotation_deg_s2: vec![0.0; bins],
            rpm,
            gear,
            wind_along_ms: None,
            abs_active: None,
            pos: None,
        };
    }

    let max_ffb = parsed.meta.max_ffb_nm.max(1.0);
    let mut cursor = 0usize;
    for b in 0..bins {
        let target = b as f32 / (bins - 1) as f32;
        while cursor + 2 < dists.len() && dists[cursor + 1] < target {
            cursor += 1;
        }
        let d0 = dists[cursor];
        let d1 = dists[cursor + 1];
        let i0 = idxs[cursor];
        let i1 = idxs[cursor + 1];
        let span = d1 - d0;
        let alpha = if span > 1e-7 {
            ((target - d0) / span).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let a64 = alpha as f64;
        let t = (ch.session_time[i0] - t0) * (1.0 - a64) + (ch.session_time[i1] - t0) * a64;
        elapsed_time[b] = t as f32;
        let spd_ms = ch.speed[i0] * (1.0 - alpha) + ch.speed[i1] * alpha;
        let thr_01 = (ch.throttle[i0] * (1.0 - alpha) + ch.throttle[i1] * alpha).clamp(0.0, 1.0);
        let brk_01 = (ch.brake[i0] * (1.0 - alpha) + ch.brake[i1] * alpha).clamp(0.0, 1.0);
        let str_rad = ch.steering[i0] * (1.0 - alpha) + ch.steering[i1] * alpha;

        speed_kph[b] = spd_ms * 3.6;
        throttle_pct[b] = thr_01 * 100.0;
        brake_pct[b] = brk_01 * 100.0;
        steering_deg[b] = str_rad.to_degrees();

        let torque = if let Some(ref st) = ch.steer_torque_nm {
            st[i0] * (1.0 - alpha) + st[i1] * alpha
        } else {
            let la = ch
                .lat_accel
                .as_ref()
                .map(|v| v[i0] * (1.0 - alpha) + v[i1] * alpha);
            estimate_steer_force_nm(spd_ms, brk_01, thr_01, str_rad, la)
        };
        steer_force_nm[b] = torque;
        steer_force_pct[b] = (torque.abs() / max_ffb * 100.0).min(125.0);
        rpm[b] = ch.rpm[i0] * (1.0 - alpha) + ch.rpm[i1] * alpha;
        gear[b] = (if alpha < 0.5 {
            ch.gear[i0]
        } else {
            ch.gear[i1]
        })
        .clamp(-1, 8) as i8;
        if let (Some(out), Some(src)) = (resampled_la.as_mut(), ch.lat_accel.as_ref()) {
            out[b] = src[i0] * (1.0 - alpha) + src[i1] * alpha;
        }
        if let (Some(out), Some(src)) = (resampled_yr.as_mut(), ch.yaw_rate.as_ref()) {
            out[b] = src[i0] * (1.0 - alpha) + src[i1] * alpha;
        }
        if let (Some(out), Some(src)) = (abs_active.as_mut(), ch.abs_active.as_ref()) {
            out[b] = src[if alpha < 0.5 { i0 } else { i1 }];
        }
        if let (Some(out), Some(src)) = (wind_along_ms.as_mut(), ch.wind_along_ms.as_ref()) {
            out[b] = src[i0] * (1.0 - alpha) + src[i1] * alpha;
        }
    }

    let at = |k: usize| (dists[k], ch.session_time[idxs[k]] - t0);
    fit_to_line(&mut elapsed_time, at(0), at(dists.len() - 1), lap_time_sec);

    let (yaw_rate_deg_s, lat_g, rotation_deg_s2) = compute_dynamics_channels(
        &elapsed_time,
        &speed_kph,
        &steering_deg,
        &brake_pct,
        &throttle_pct,
        resampled_la.as_deref(),
        resampled_yr.as_deref(),
    );

    ResampledLap {
        lap_number: slice.lap_number,
        bins,
        elapsed_time,
        speed_kph,
        throttle_pct,
        brake_pct,
        steering_deg,
        steer_force_nm,
        steer_force_pct,
        yaw_rate_deg_s,
        lat_g,
        balance_deg: None,
        rotation_deg_s2,
        rpm,
        gear,
        wind_along_ms,
        abs_active,
        pos: resample_positions(ch.lat.as_deref(), ch.lon.as_deref(), &dists, &idxs),
    }
}

/// Where the car was at each of the evenly spaced points. `dists` rises; `idxs` are its samples.
pub fn resample_positions(
    lat: Option<&[f64]>,
    lon: Option<&[f64]>,
    dists: &[f32],
    idxs: &[usize],
) -> Option<Vec<[f64; 2]>> {
    let (lat, lon) = (lat?, lon?);
    // A gap in the position reads as 0, 0.
    if idxs.iter().any(|&i| lat[i] == 0.0 && lon[i] == 0.0) {
        return None;
    }
    let mut k = 0;
    let at = |b: usize| {
        let target = b as f32 / (RESAMPLE_BINS - 1) as f32;
        while k + 2 < dists.len() && dists[k + 1] < target {
            k += 1;
        }
        let f = ((target - dists[k]) / (dists[k + 1] - dists[k])).clamp(0.0, 1.0);
        let mix = |v: &[f64]| v[idxs[k]] + (v[idxs[k + 1]] - v[idxs[k]]) * f64::from(f);
        [mix(lat), mix(lon)]
    };
    Some((0..RESAMPLE_BINS).map(at).collect())
}

/// Meters between the two laps' lines at each point: above 0 `b` is to the left of `a`.
pub fn line_offset(a: &ResampledLap, b: &ResampledLap) -> Option<Vec<f64>> {
    let (pa, pb) = (a.pos.as_ref()?, b.pos.as_ref()?);
    let east = 111_320.0 * pa[0][0].to_radians().cos();
    let meters = |p: [f64; 2], q: [f64; 2]| ((q[1] - p[1]) * east, (q[0] - p[0]) * 110_574.0);
    let last = pa.len().min(pb.len()) - 1;
    let left = |i: usize| {
        let (dx, dy) = meters(pa[i.saturating_sub(2)], pa[(i + 2).min(last)]);
        let (x, y) = meters(pa[i], pb[i]);
        (dx * y - dy * x) / dx.hypot(dy).max(0.01)
    };
    Some((0..=last).map(left).collect())
}

fn build_track_outline(parsed: &ParsedIbt, slice: RawLapSlice) -> Option<Vec<TrackPoint2D>> {
    let lat = parsed.channels.lat.as_ref()?;
    let lon = parsed.channels.lon.as_ref()?;
    let dist = &parsed.channels.lap_dist_pct;

    let step = ((slice.end_idx - slice.start_idx) / 260).max(1);
    let mut sum_lat = 0.0;
    let mut valid_count = 0usize;

    let mut i = slice.start_idx;
    while i <= slice.end_idx {
        if lat[i].abs() > 1e-5 || lon[i].abs() > 1e-5 {
            sum_lat += lat[i];
            valid_count += 1;
        }
        i += step;
    }
    if valid_count < 20 {
        return None;
    }

    let cos_lat = (sum_lat / valid_count as f64).to_radians().cos();
    let mut raw = Vec::with_capacity(valid_count);
    let mut min_x = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;

    let mut idx = slice.start_idx;
    while idx <= slice.end_idx {
        if lat[idx].abs() > 1e-5 || lon[idx].abs() > 1e-5 {
            let x = lon[idx] * cos_lat;
            let y = -lat[idx];
            min_x = min_x.min(x);
            max_x = max_x.max(x);
            min_y = min_y.min(y);
            max_y = max_y.max(y);
            raw.push((dist[idx] as f64, x, y));
        }
        idx += step;
    }

    let span = (max_x - min_x).max(max_y - min_y);
    if span < 1e-7 {
        return None;
    }
    let pad_x = (span - (max_x - min_x)) * 0.5;
    let pad_y = (span - (max_y - min_y)) * 0.5;

    Some(
        raw.into_iter()
            .map(|(pct, x, y)| TrackPoint2D {
                pct,
                x: ((x - min_x + pad_x) / span) as f32,
                y: ((y - min_y + pad_y) / span) as f32,
            })
            .collect(),
    )
}

#[derive(Debug, Clone, Copy)]
struct DetectedWindow {
    start_bin: usize,
    apex_bin: usize,
    end_bin: usize,
}

fn detect_corner_windows(ref_lap: &ResampledLap, corners: &[Corner]) -> Vec<DetectedWindow> {
    let bins = ref_lap.bins;
    let mut smooth = vec![0.0f32; bins];
    let half = 6usize;

    for i in 0..bins {
        let lo = i.saturating_sub(half);
        let hi = (i + half).min(bins - 1);
        let sum: f32 = ref_lap.speed_kph[lo..=hi].iter().sum();
        smooth[i] = sum / (hi - lo + 1) as f32;
    }

    let mut raw_minima: Vec<(usize, f32)> = Vec::new();
    let radius = 18usize;
    for i in 15..(bins - 15) {
        let lo = i.saturating_sub(radius);
        let hi = (i + radius).min(bins - 1);
        if smooth[lo..=hi].iter().all(|&v| v >= smooth[i]) {
            let entry_lo = i.saturating_sub(90);
            let entry_peak = smooth[entry_lo..i]
                .iter()
                .copied()
                .fold(smooth[i], f32::max);
            let drop = entry_peak - smooth[i];
            if drop >= 16.0 {
                raw_minima.push((i, drop));
            }
        }
    }

    let mut merged: Vec<(usize, f32)> = Vec::new();
    for (bin, drop) in raw_minima {
        if let Some(prev) = merged.last_mut() {
            if bin - prev.0 < 42 {
                if drop > prev.1 {
                    *prev = (bin, drop);
                }
                continue;
            }
        }
        merged.push((bin, drop));
    }

    if merged.is_empty() && !corners.is_empty() {
        // Flat out everywhere (ovals): take the corners themselves.
        let bin = |pct: f64| (pct * (bins - 1) as f64).round() as usize;
        return corners
            .iter()
            .map(|c| {
                let apex_bin = bin(c.apex_pct);
                // One that crosses the line only counts on its apex's side.
                DetectedWindow {
                    start_bin: if c.start_pct <= c.apex_pct {
                        bin(c.start_pct)
                    } else {
                        0
                    },
                    apex_bin,
                    end_bin: if c.end_pct >= c.apex_pct {
                        bin(c.end_pct)
                    } else {
                        bins - 1
                    },
                }
            })
            .collect();
    }
    if merged.is_empty() {
        let count = 6usize;
        let step = bins / count;
        return (0..count)
            .map(|idx| {
                let start_bin = idx * step;
                let end_bin = if idx == count - 1 {
                    bins - 1
                } else {
                    (idx + 1) * step - 1
                };
                DetectedWindow {
                    start_bin,
                    apex_bin: (start_bin + end_bin) / 2,
                    end_bin,
                }
            })
            .collect();
    }

    let mut windows: Vec<DetectedWindow> = merged
        .into_iter()
        .map(|(apex, drop)| {
            let mut start_bin = apex.saturating_sub(36);
            for j in (apex.saturating_sub(75)..=apex).rev() {
                if ref_lap.brake_pct[j] >= 8.0 {
                    start_bin = j.saturating_sub(10);
                } else if smooth[j] >= smooth[apex] + drop * 0.9 {
                    start_bin = j.saturating_sub(6);
                    break;
                }
            }

            let mut end_bin = (apex + 34).min(bins - 1);
            for j in (apex + 8)..=(apex + 70).min(bins - 1) {
                if ref_lap.throttle_pct[j] >= 90.0 && smooth[j] >= smooth[apex] + 22.0 {
                    end_bin = (j + 12).min(bins - 1);
                    break;
                }
            }

            DetectedWindow {
                start_bin,
                apex_bin: apex,
                end_bin,
            }
        })
        .collect();

    for i in 1..windows.len() {
        if windows[i].start_bin <= windows[i - 1].end_bin {
            let mid = (windows[i - 1].apex_bin + windows[i].apex_bin) / 2;
            windows[i - 1].end_bin = (windows[i - 1].apex_bin + 4).max(mid);
            windows[i].start_bin = (windows[i].apex_bin.saturating_sub(4)).min(mid + 1);
        }
    }

    windows
}

/// Your laps whose times can be compared: the clean ones, or without any, every complete lap.
pub fn comparable_laps(laps: &[LapSummary], resampled: &BTreeMap<i32, ResampledLap>) -> Vec<i32> {
    let pick = |ok: &dyn Fn(&LapSummary) -> bool| -> Vec<i32> {
        laps.iter()
            .filter(|l| l.lap_number != G61_LAP && ok(l) && resampled.contains_key(&l.lap_number))
            .map(|l| l.lap_number)
            .collect()
    };
    let clean = pick(&|l| l.is_clean);
    if !clean.is_empty() {
        return clean;
    }
    pick(&is_complete)
}

/// Driven from line to line, so it can be a reference.
pub fn is_complete(lap: &LapSummary) -> bool {
    !lap.exclude_reasons
        .iter()
        .any(|r| matches!(r, LapExcludeReason::Partial | LapExcludeReason::Towed))
}

/// Corners numbered the way the beeps and the radio number them.
fn live_corners(lap: &ResampledLap) -> Vec<Corner> {
    let last = lap.bins.saturating_sub(1).max(1) as f64;
    let samples: Vec<Sample> = (0..lap.bins)
        .map(|b| Sample {
            dist: b as f64 / last,
            speed_ms: lap.speed_kph[b] / 3.6,
            brake: lap.brake_pct[b] / 100.0,
            throttle: lap.throttle_pct[b] / 100.0,
            steer_rad: lap.steering_deg[b].to_radians(),
            gear: i32::from(lap.gear[b]),
            lat_accel: lap.lat_g[b] * G,
            abs_active: None,
            elapsed_s: f64::from(lap.elapsed_time[b]),
        })
        .collect();
    detect_corners(&samples, DEFAULT_CORNER_MIN_LAT_G)
}

/// "T4", or "T4–5" when one window spans several turns: from the first turn after the brakes
/// go on to the one at minimum speed. `None` without cornering data.
fn turn_label(corners: &[Corner], w: &DetectedWindow, lap: &ResampledLap) -> Option<String> {
    let last_bin = (lap.bins - 1) as f64;
    let apex = w.apex_bin as f64 / last_bin;
    let last = corners.iter().min_by(|a, b| {
        // Around the lap: a corner on the line can have its slowest point before it.
        let d = |c: &Corner| {
            let d = (c.apex_pct - apex).abs();
            d.min(1.0 - d)
        };
        d(a).total_cmp(&d(b))
    })?;
    let brake_bin = (w.start_bin..=w.apex_bin)
        .find(|&b| lap.brake_pct[b] >= 8.0)
        .unwrap_or(w.apex_bin);
    let first = corners
        .iter()
        .find(|c| c.apex_pct >= brake_bin as f64 / last_bin)
        .map_or(last.turn, |c| c.turn.min(last.turn));
    Some(if first < last.turn {
        format!("T{first}\u{2013}{}", last.turn)
    } else {
        format!("T{}", last.turn)
    })
}

/// One label per window. Windows sharing a turn get "T5a", "T5b"; without cornering data they
/// are numbered in lap order.
fn turn_labels(corners: &[Corner], windows: &[DetectedWindow], lap: &ResampledLap) -> Vec<String> {
    let base: Vec<String> = windows
        .iter()
        .enumerate()
        .map(|(i, w)| turn_label(corners, w, lap).unwrap_or_else(|| format!("T{}", i + 1)))
        .collect();
    base.iter()
        .enumerate()
        .map(|(i, label)| {
            if base.iter().filter(|l| *l == label).count() < 2 {
                return label.clone();
            }
            let nth = base[..i].iter().filter(|l| *l == label).count() as u8;
            format!("{label}{}", char::from(b'a' + nth.min(25)))
        })
        .collect()
}

/// Where the pedal first rises through `level`, between bins.
fn rises_through(v: &[f32], from: usize, to: usize, level: f32) -> Option<f64> {
    (from.max(1)..=to)
        .find(|&i| v[i - 1] < level && v[i] >= level)
        .map(|i| (i - 1) as f64 + f64::from((level - v[i - 1]) / (v[i] - v[i - 1])))
}

/// Where the braking for a corner starts. It is often already on when the corner's window opens
/// at `start`, so follow it back, but no further than `from`: a dab before it isn't this corner's.
fn brake_point(brake: &[f32], from: usize, start: usize, to: usize) -> Option<f64> {
    let mut b = start;
    while b > from && brake[b] >= 12.0 {
        b -= 1;
    }
    rises_through(brake, b, to, 12.0)
}

pub fn compute_segments_and_envelope(
    resampled_laps: &BTreeMap<i32, ResampledLap>,
    ref_lap_number: i32,
    clean_lap_numbers: &[i32],
    corners: &[Corner],
    track_length_meters: f64,
) -> (Vec<CornerSegment>, Option<StintEnvelope>, Option<f64>) {
    let Some(ref_lap) = resampled_laps.get(&ref_lap_number) else {
        return (Vec::new(), None, None);
    };

    let valid_clean: Vec<i32> = clean_lap_numbers
        .iter()
        .copied()
        .filter(|&n| n != G61_LAP && resampled_laps.contains_key(&n))
        .collect();
    let windows = detect_corner_windows(ref_lap, corners);
    let labels = turn_labels(corners, &windows, ref_lap);
    let bins_denom = (ref_lap.bins - 1) as f64;

    let segments: Vec<CornerSegment> = windows
        .iter()
        .enumerate()
        .map(|(idx, w)| {
            // A slow exit costs most of its time on the straight, so that counts too, up to the
            // next corner or the finish line.
            let until = windows
                .get(idx + 1)
                .map_or(ref_lap.bins - 1, |n| n.start_bin.max(w.end_bin));
            let time =
                |l: &ResampledLap| f64::from(l.elapsed_time[until] - l.elapsed_time[w.start_bin]);
            let ref_time_sec = time(ref_lap);

            let mut clean_times = Vec::new();
            let mut best_other: Option<(i32, f64)> = None;
            let mut clean_losses = Vec::new();
            let mut brake_pts_m = Vec::new();
            let mut apex_speeds = Vec::new();
            let mut throttle_pts_m = Vec::new();

            for &lap_num in &valid_clean {
                let r = &resampled_laps[&lap_num];
                let seg_time = time(r);
                let loss = seg_time - ref_time_sec;
                clean_times.push(seg_time);
                if lap_num != ref_lap_number {
                    clean_losses.push(loss);
                    if best_other.is_none_or(|(_, t)| seg_time < t) {
                        best_other = Some((lap_num, seg_time));
                    }
                }

                let mut min_spd = f32::INFINITY;
                let mut min_bin = w.apex_bin;
                for b in w.start_bin..=w.end_bin {
                    if r.speed_kph[b] < min_spd {
                        min_spd = r.speed_kph[b];
                        min_bin = b;
                    }
                }
                apex_speeds.push(min_spd as f64);

                // Braking often starts before the window, at the end of the straight.
                let from = idx
                    .checked_sub(1)
                    .map_or(0, |i| windows[i].end_bin.min(w.start_bin));
                if let Some(b) = brake_point(&r.brake_pct, from, w.start_bin, min_bin) {
                    brake_pts_m.push(b / bins_denom * track_length_meters);
                }

                for b in min_bin..=w.end_bin {
                    if r.throttle_pct[b] >= 55.0 {
                        throttle_pts_m.push((b as f64 / bins_denom) * track_length_meters);
                        break;
                    }
                }
            }

            let best_time_sec = clean_times.iter().copied().fold(ref_time_sec, f64::min);
            let median_loss_sec = median(&clean_losses);
            let max_loss_sec = clean_losses.iter().copied().fold(0.0f64, f64::max);
            let recurrence_count = clean_losses
                .iter()
                .filter(|&&l| l > LOSS_RECURRENCE_THRESHOLD_SEC)
                .count();
            let recurrence_rate = if clean_losses.is_empty() {
                0.0
            } else {
                recurrence_count as f64 / clean_losses.len() as f64
            };

            let brake_point_spread_meters = if brake_pts_m.len() >= 2 {
                Some(robust_spread(&brake_pts_m))
            } else {
                None
            };
            let apex_speed_spread_kph = if apex_speeds.len() >= 2 {
                robust_spread(&apex_speeds)
            } else {
                0.0
            };
            let throttle_pickup_spread_meters = if throttle_pts_m.len() >= 2 {
                Some(robust_spread(&throttle_pts_m))
            } else {
                None
            };

            let start_pct = w.start_bin as f64 / bins_denom;
            let end_pct = w.end_bin as f64 / bins_denom;
            let apex_pct = w.apex_bin as f64 / bins_denom;

            CornerSegment {
                id: format!("seg-{}", idx + 1),
                index: idx + 1,
                label: labels[idx].clone(),
                start_pct,
                end_pct,
                apex_pct,
                start_meters: (start_pct * track_length_meters).round(),
                end_meters: (end_pct * track_length_meters).round(),
                best_time_sec,
                faster_lap: best_other
                    .filter(|&(_, t)| t < ref_time_sec)
                    .map(|(n, _)| n),
                ref_time_sec,
                median_loss_sec,
                max_loss_sec,
                recurrence_rate,
                recurrence_count,
                clean_lap_count: clean_losses.len(),
                brake_point_spread_meters,
                apex_speed_spread_kph,
                throttle_pickup_spread_meters,
            }
        })
        .collect();

    // The driver's own best: their fastest lap with their fastest run through every corner,
    // whichever lap is the reference.
    let own_best = valid_clean
        .iter()
        .map(|n| &resampled_laps[n])
        .min_by(|a, b| a.elapsed_time[a.bins - 1].total_cmp(&b.elapsed_time[b.bins - 1]))
        .unwrap_or(ref_lap);
    let recoverable: f64 = windows
        .iter()
        .map(|w| {
            let time = |l: &ResampledLap| {
                f64::from(l.elapsed_time[w.end_bin] - l.elapsed_time[w.start_bin])
            };
            let best = valid_clean.iter().map(|n| time(&resampled_laps[n]));
            time(own_best) - best.fold(time(own_best), f64::min)
        })
        .sum();
    let theoretical_best_sec =
        (f64::from(own_best.elapsed_time[own_best.bins - 1]) - recoverable).max(0.0);

    let envelope = if valid_clean.len() >= 2 {
        let bins = ref_lap.bins;
        let mut speed_min = vec![f32::INFINITY; bins];
        let mut speed_max = vec![f32::NEG_INFINITY; bins];
        for &lap_num in &valid_clean {
            let r = &resampled_laps[&lap_num];
            for b in 0..bins {
                speed_min[b] = speed_min[b].min(r.speed_kph[b]);
                speed_max[b] = speed_max[b].max(r.speed_kph[b]);
            }
        }
        Some(StintEnvelope {
            bins,
            speed_min,
            speed_max,
        })
    } else {
        None
    };

    (segments, envelope, Some(theoretical_best_sec))
}

/// Where the braking that starts at `brake_point` is let go. Trail braking can run past the
/// slowest point, up to `end`. `None` when the brake is pressed again after.
fn brake_release(
    brake: &[f32],
    from: usize,
    start: usize,
    slowest: usize,
    end: usize,
) -> Option<f64> {
    const OFF_PCT: f32 = 8.0;
    let on = brake_point(brake, from, start, slowest)?.ceil() as usize;
    let off = (on + 1..=end).find(|&i| brake[i] < OFF_PCT)?;
    if brake[off..=end].iter().any(|b| *b >= 12.0) {
        return None;
    }
    let part = (brake[off - 1] - OFF_PCT) / (brake[off - 1] - brake[off]);
    Some((off - 1) as f64 + f64::from(part))
}

/// Lap B against lap A through one corner. Times are B − A in seconds, so positive is lost.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CornerCompare {
    /// From the window's start to A's minimum-speed point.
    pub entry_sec: f64,
    /// From there to the window's end.
    pub exit_sec: f64,
    /// From there to the next corner's window (or the finish line).
    pub straight_sec: f64,
    /// Positive = B later. `None` when either lap doesn't do it here.
    pub brake_m: Option<f64>,
    /// Where the brake is let go.
    pub release_m: Option<f64>,
    pub throttle_m: Option<f64>,
    pub min_speed_kph: f64,
    /// Where the window ends.
    pub exit_speed_kph: f64,
    /// Gear at the slowest point, A then B.
    pub gear: (i8, i8),
    /// Meters B is wider (nearer the outside) than A on entry, at the apex and on exit.
    pub wider_m: Option<[f64; 3]>,
    /// Seconds with ABS working, A then B, when both laps have the channel.
    pub abs_sec: Option<(f64, f64)>,
}

impl CornerCompare {
    /// Everything lost from this corner to the next one.
    pub fn total_sec(&self) -> f64 {
        self.entry_sec + self.exit_sec + self.straight_sec
    }
}

pub fn compare_corner(
    a: &ResampledLap,
    b: &ResampledLap,
    segments: &[CornerSegment],
    seg: &CornerSegment,
    track_length_meters: f64,
) -> CornerCompare {
    let last = (a.bins - 1) as f64;
    let bin = |pct: f64| (pct * last).round() as usize;
    let (start, apex, end) = (bin(seg.start_pct), bin(seg.apex_pct), bin(seg.end_pct));
    let next = segments
        .iter()
        .find(|s| s.index == seg.index + 1)
        .map_or(a.bins - 1, |s| bin(s.start_pct).max(end));
    let lost = |from: usize, to: usize| {
        let t = |l: &ResampledLap| f64::from(l.elapsed_time[to] - l.elapsed_time[from]);
        t(b) - t(a)
    };
    // The slowest point of a lap in this corner.
    let slowest = |l: &ResampledLap| {
        (start..=end)
            .min_by(|&x, &y| l.speed_kph[x].total_cmp(&l.speed_kph[y]))
            .unwrap_or(apex)
    };
    let (slow_a, slow_b) = (slowest(a), slowest(b));
    let meters = |a: Option<f64>, b: Option<f64>| Some((b? - a?) / last * track_length_meters);
    // Braking often starts before the window, at the end of the straight.
    let from = segments
        .iter()
        .find(|s| s.index + 1 == seg.index)
        .map_or(0, |s| bin(s.end_pct).min(start));
    let abs = |l: &ResampledLap| {
        let on = l.abs_active.as_ref()?;
        let bins = (from + 1..=end).filter(|&i| on[i]);
        Some(
            // Not `sum`: of no bins that is -0.0.
            bins.map(|i| f64::from(l.elapsed_time[i] - l.elapsed_time[i - 1]))
                .fold(0.0, |t, dt| t + dt),
        )
    };
    CornerCompare {
        abs_sec: abs(a).zip(abs(b)),
        entry_sec: lost(start, apex),
        exit_sec: lost(apex, end),
        straight_sec: lost(end, next),
        brake_m: meters(
            brake_point(&a.brake_pct, from, start, slow_a),
            brake_point(&b.brake_pct, from, start, slow_b),
        ),
        release_m: meters(
            brake_release(&a.brake_pct, from, start, slow_a, end),
            brake_release(&b.brake_pct, from, start, slow_b, end),
        ),
        throttle_m: meters(
            rises_through(&a.throttle_pct, slow_a, end, 55.0),
            rises_through(&b.throttle_pct, slow_b, end, 55.0),
        ),
        min_speed_kph: f64::from(b.speed_kph[slow_b] - a.speed_kph[slow_a]),
        exit_speed_kph: f64::from(b.speed_kph[end] - a.speed_kph[end]),
        gear: (a.gear[slow_a], b.gear[slow_b]),
        wider_m: line_offset(a, b).zip(a.pos.as_ref()).map(|(left, p)| {
            let chord = |i: usize, j: usize| {
                let east = p[i][0].to_radians().cos();
                ((p[j][1] - p[i][1]) * east, p[j][0] - p[i][0])
            };
            let (x0, y0) = chord(apex.saturating_sub(10), apex);
            let (x1, y1) = chord(apex, (apex + 10).min(a.bins - 1));
            // The outside of a left-hander is on the right.
            let turn = (x0 * y1 - y0 * x1).signum();
            [start, apex, end].map(|i| -left[i] * turn)
        }),
    }
}

fn fuel_stats(laps: &[LapSummary]) -> Option<FuelStats> {
    let (burn, times): (Vec<f64>, Vec<f64>) = laps
        .iter()
        .filter(|l| l.is_clean && l.lap_time_sec.is_finite() && l.lap_time_sec > 0.0)
        .filter_map(|l| Some((f64::from(l.fuel_used_liters?), l.lap_time_sec)))
        .filter(|(fuel, _)| fuel.is_finite() && *fuel > 0.0)
        .unzip();
    (!burn.is_empty()).then(|| FuelStats {
        median_l_per_lap: median(&burn),
        max_l_per_lap: burn.iter().copied().fold(0.0, f64::max),
        median_lap_sec: median(&times),
        lap_count: burn.len(),
    })
}

const MIN_FFB_SAMPLES: usize = 100;

fn ffb_stats(parsed: &ParsedIbt) -> Option<FfbStats> {
    let ch = &parsed.channels;
    if parsed.meta.steer_force_estimated {
        return None;
    }
    let (torque, max_ffb, lat_accel) = (
        ch.steer_torque_nm.as_ref()?,
        ch.max_ffb_nm.as_ref()?,
        ch.lat_accel.as_ref()?,
    );
    let has_surface = parsed
        .meta
        .available_channels
        .iter()
        .any(|c| c == "PlayerTrackSurface");

    let mut cornering: Vec<f64> = Vec::new();
    let mut max_forces: Vec<f64> = Vec::new();
    let mut clipped = 0usize;
    for i in 0..ch.sample_count {
        let on_track = ch.on_pit_road[i] == 0
            && (!has_surface || ch.track_surface[i] == 3)
            && ch.lap_dist_pct[i] >= 0.0;
        let turning = ch.speed[i] * 3.6 > 36.0 && lat_accel[i].abs() / G > 0.35;
        let mf = f64::from(max_ffb[i]);
        if !on_track || !turning || !torque[i].is_finite() || !(mf > 1.0 && mf < 100.0) {
            continue;
        }
        let nm = f64::from(torque[i]).abs();
        cornering.push(nm);
        max_forces.push(mf);
        // With non-linear force feedback the output clips well below Max Force.
        let at_limit = match &ch.steer_pct_torque_sign {
            Some(pct) => pct[i].abs() >= 0.99,
            None => nm >= 0.98 * mf,
        };
        clipped += usize::from(at_limit);
    }
    if cornering.len() < MIN_FFB_SAMPLES {
        return None;
    }
    cornering.sort_by(f64::total_cmp);
    let p99_torque_nm = cornering[(cornering.len() * 99).div_ceil(100) - 1];
    let max_ffb_nm = median(&max_forces);
    let clip_pct = 100.0 * clipped as f64 / cornering.len() as f64;
    Some(FfbStats {
        clip_pct,
        p99_torque_nm,
        max_ffb_nm,
        suggested_max_force_nm: (clip_pct >= 1.0 && p99_torque_nm > max_ffb_nm)
            .then(|| p99_torque_nm.ceil()),
    })
}

pub fn analyze_ibt(parsed: &ParsedIbt) -> DebriefAnalysis {
    let mut warnings = Vec::new();
    if !parsed.meta.missing_optional_channels.is_empty() {
        warnings.push(format!(
            "Optional channels absent in file: {}.",
            parsed.meta.missing_optional_channels.join(", ")
        ));
    }

    let slices = segment_laps(parsed);
    if slices.is_empty() {
        warnings.push("No laps could be detected from Lap / LapDistPct channels.".to_string());
    }

    let ch = &parsed.channels;
    let has_fuel = !parsed
        .meta
        .missing_optional_channels
        .iter()
        .any(|c| c == "FuelLevel");
    let has_inc = !parsed
        .meta
        .missing_optional_channels
        .iter()
        .any(|c| c == "PlayerCarMyIncidentCount");
    let has_surface = !parsed
        .meta
        .missing_optional_channels
        .iter()
        .any(|c| c == "PlayerTrackSurface");

    let mut laps = Vec::with_capacity(slices.len());
    let mut resampled_laps = BTreeMap::new();
    let mut slice_by_lap = BTreeMap::new();

    for slice in slices {
        let lap_time_sec = slice.end_line.unwrap_or(ch.session_time[slice.end_idx])
            - slice.start_line.unwrap_or(ch.session_time[slice.start_idx]);

        let mut max_dist = 0.0f32;
        let mut min_dist = 1.0f32;
        let mut max_speed = 0.0f32;
        let mut min_speed = f32::INFINITY;
        let mut pit_samples = 0usize;
        let mut off_track_samples = 0usize;
        let mut towed = false;

        let start_inc = ch.incident_count[slice.start_idx];
        let end_inc = ch.incident_count[slice.end_idx];

        for i in slice.start_idx..=slice.end_idx {
            let d = ch.lap_dist_pct[i];
            if d >= 0.0 {
                max_dist = max_dist.max(d);
                min_dist = min_dist.min(d);
            }
            let spd = ch.speed[i] * 3.6;
            max_speed = max_speed.max(spd);
            min_speed = min_speed.min(spd);
            if ch.on_pit_road[i] != 0 {
                pit_samples += 1;
            }
            if has_surface && ch.track_surface[i] == 0 {
                off_track_samples += 1;
            }
            if ch.tow_time[i] > 0.0 || d < 0.0 {
                towed = true;
            }
            if i > slice.start_idx {
                // A car at 100 m/s on a 1 km track moves 0.17 % of a lap per 60 Hz tick; a jump
                // of several percent that isn't the start/finish wrap is a tow or reset to pits.
                let prev = ch.lap_dist_pct[i - 1];
                let wrap = (prev > 0.85 && d < 0.15) || (prev < 0.15 && d > 0.85);
                if !wrap && prev >= 0.0 && d >= 0.0 && (d - prev).abs() > 0.03 {
                    towed = true;
                }
            }
        }

        let coverage = (max_dist - min_dist).max(0.0);
        let mut exclude_reasons = Vec::new();
        let start_on_pit = ch.on_pit_road[slice.start_idx] != 0;
        let end_on_pit = ch.on_pit_road[slice.end_idx] != 0;
        if towed {
            exclude_reasons.push(LapExcludeReason::Towed);
        }
        if start_on_pit {
            exclude_reasons.push(LapExcludeReason::Outlap);
        }
        if end_on_pit {
            exclude_reasons.push(LapExcludeReason::Inlap);
        }
        // Unfinished lap (DNF): recording began or ended mid-lap away from the pits, e.g. the
        // driver quit to the garage in practice/qualifying, or the lap simply doesn't cover the track.
        let started_mid_lap = slice.start_line.is_none();
        let ended_mid_lap = slice.end_line.is_none();
        if (started_mid_lap || ended_mid_lap || coverage < 0.90 || lap_time_sec < 15.0) && !towed {
            exclude_reasons.push(LapExcludeReason::Partial);
        }
        if pit_samples > 5
            && !towed
            && !exclude_reasons.contains(&LapExcludeReason::Outlap)
            && !exclude_reasons.contains(&LapExcludeReason::Inlap)
        {
            exclude_reasons.push(LapExcludeReason::Pit);
        }
        if ch
            .caution
            .as_ref()
            .is_some_and(|c| c[slice.start_idx..=slice.end_idx].contains(&true))
        {
            exclude_reasons.push(LapExcludeReason::Caution);
        }
        let off_track_sec = off_track_samples as f64 / parsed.meta.tick_rate.max(1) as f64;
        if (has_inc && end_inc > start_inc) || off_track_sec > 0.35 {
            exclude_reasons.push(LapExcludeReason::Incident);
        }

        let fuel_used_liters = if has_fuel
            && ch.fuel_level[slice.start_idx] > 0.0
            && ch.fuel_level[slice.end_idx] >= 0.0
        {
            Some((ch.fuel_level[slice.start_idx] - ch.fuel_level[slice.end_idx]).max(0.0))
        } else {
            None
        };

        let is_clean = exclude_reasons.is_empty();
        laps.push(LapSummary {
            lap_number: slice.lap_number,
            lap_time_sec,
            delta_to_best_sec: 0.0,
            is_clean,
            exclude_reasons,
            fuel_used_liters,
            fuel_start_liters: fuel_used_liters.map(|_| ch.fuel_level[slice.start_idx]),
            track_temp_c: ch
                .track_temp_c
                .as_ref()
                .map(|t| t[(slice.start_idx + slice.end_idx) / 2]),
            dials: ch
                .dials
                .each_ref()
                .map(|d| d.as_ref().map(|d| d[(slice.start_idx + slice.end_idx) / 2])),
            max_speed_kph: max_speed,
            min_speed_kph: if min_speed.is_finite() {
                min_speed
            } else {
                0.0
            },
        });
        slice_by_lap.insert(slice.lap_number, slice);

        if coverage >= 0.75 && lap_time_sec >= 10.0 {
            resampled_laps.insert(slice.lap_number, resample_lap(parsed, slice, lap_time_sec));
        }
    }

    // Race lap 1 runs from the grid (standing or rolling start) and in traffic: it's real pace
    // for nobody, so keep it out of the medians and the reference-lap choice.
    if parsed
        .meta
        .session_type
        .to_ascii_lowercase()
        .contains("race")
    {
        // Lap 0 is the pace lap or the way to the grid.
        for l in laps.iter_mut().filter(|l| (0..=1).contains(&l.lap_number)) {
            if !l.exclude_reasons.contains(&LapExcludeReason::Partial) {
                l.exclude_reasons.push(LapExcludeReason::Start);
                l.is_clean = false;
            }
        }
    }

    // Slipstream: clearly more pull than this driver's other laps on the same straight
    // → less drag → a car ahead was giving a tow.
    let candidates: Vec<i32> = laps
        .iter()
        .filter(|l| l.is_clean && resampled_laps.contains_key(&l.lap_number))
        .map(|l| l.lap_number)
        .collect();
    for (lap_num, _) in detect_slipstream(&resampled_laps, &candidates) {
        if let Some(l) = laps.iter_mut().find(|l| l.lap_number == lap_num) {
            l.exclude_reasons.push(LapExcludeReason::Slipstream);
            l.is_clean = false;
        }
    }

    let clean_lap_count = candidates
        .iter()
        .filter(|n| laps.iter().any(|l| l.lap_number == **n && l.is_clean))
        .count();
    let fallback_numbers = comparable_laps(&laps, &resampled_laps);

    let steer_fit = (ch.yaw_rate.is_some() && ch.lat_accel.is_some())
        .then(|| fit_steering(fallback_numbers.iter().map(|n| &resampled_laps[n])))
        .flatten();
    if let Some(fit) = steer_fit {
        for l in resampled_laps.values_mut() {
            l.balance_deg = Some(balance(l, fit));
        }
    }

    let best_lap = fallback_numbers
        .iter()
        .filter_map(|&num| laps.iter().find(|l| l.lap_number == num))
        .min_by(|a, b| a.lap_time_sec.total_cmp(&b.lap_time_sec))
        .cloned();

    if let Some(ref best) = best_lap {
        for l in &mut laps {
            l.delta_to_best_sec = l.lap_time_sec - best.lap_time_sec;
        }
    }

    let default_ref_lap = best_lap.as_ref().map(|b| b.lap_number);
    let mut other_clean: Vec<&LapSummary> = laps
        .iter()
        .filter(|l| {
            l.is_clean
                && Some(l.lap_number) != default_ref_lap
                && resampled_laps.contains_key(&l.lap_number)
        })
        .collect();
    other_clean.sort_by(|a, b| b.lap_time_sec.total_cmp(&a.lap_time_sec));

    let default_comp_lap = if !other_clean.is_empty() {
        Some(other_clean[1.min(other_clean.len() - 1)].lap_number)
    } else {
        fallback_numbers
            .iter()
            .copied()
            .find(|&n| Some(n) != default_ref_lap)
            .or(default_ref_lap)
    };

    let turns = default_ref_lap
        .and_then(|n| resampled_laps.get(&n))
        .map_or_else(Vec::new, live_corners);
    let (segments, envelope, theoretical_best_sec) = match default_ref_lap {
        Some(ref_num) => compute_segments_and_envelope(
            &resampled_laps,
            ref_num,
            &fallback_numbers,
            &turns,
            parsed.meta.track_length_meters,
        ),
        None => (Vec::new(), None, None),
    };

    let best_clean_lap_sec = best_lap.as_ref().map(|b| b.lap_time_sec);
    let potential_gain_sec = match (best_clean_lap_sec, theoretical_best_sec) {
        (Some(best), Some(theo)) => Some((best - theo).max(0.0)),
        _ => None,
    };

    let clean_times: Vec<f64> = laps
        .iter()
        .filter(|l| l.is_clean)
        .map(|l| l.lap_time_sec)
        .collect();
    let clean_xs: Vec<f64> = laps
        .iter()
        .filter(|l| l.is_clean)
        .map(|l| l.lap_number as f64)
        .collect();
    let lap_time_std_dev_sec = if clean_times.len() >= 2 {
        Some(std_dev(&clean_times))
    } else {
        None
    };
    let pace_drift_sec_per_lap = linear_slope(&clean_xs, &clean_times);

    let track_outline = default_ref_lap
        .and_then(|num| slice_by_lap.get(&num).copied())
        .and_then(|slice| build_track_outline(parsed, slice));

    // An off or a tow from a car ahead doesn't rule a lap out: the lockup may be why it went off.
    let paced: Vec<(i32, usize, usize)> = laps
        .iter()
        .filter(|l| {
            l.exclude_reasons
                .iter()
                .all(|r| matches!(r, LapExcludeReason::Incident | LapExcludeReason::Slipstream))
        })
        .filter_map(|l| slice_by_lap.get(&l.lap_number))
        .map(|s| (s.lap_number, s.start_idx, s.end_idx))
        .collect();
    let lockups = super::lockups::find_lockups(ch, &paced, &resampled_laps);

    let fuel = fuel_stats(&laps);

    let excluded_lap_count = laps.len().saturating_sub(clean_lap_count);
    if clean_lap_count == 0 && !laps.is_empty() {
        warnings.push(
            "No clean complete laps detected; falling back to all complete laps.".to_string(),
        );
    }

    DebriefAnalysis {
        meta: parsed.meta.clone(),
        laps,
        resampled_laps,
        default_ref_lap,
        default_comp_lap,
        picked_label: None,
        best_clean_lap_sec,
        theoretical_best_sec,
        potential_gain_sec,
        clean_lap_count,
        excluded_lap_count,
        lap_time_std_dev_sec,
        pace_drift_sec_per_lap,
        turns,
        segments,
        track_outline,
        envelope,
        warnings,
        lockups,
        steer_fit,
        fuel,
        ffb: ffb_stats(parsed),
    }
}

/// Splits a recording into its iRacing sessions (practice / qualify / race, from `SessionNum`)
/// and analyses each one on its own, so lap numbers that restart per session never collide
/// and race laps aren't mixed with qualifying runs. Sessions without any lap are dropped.
pub fn analyze_sessions(parsed: &ParsedIbt) -> Vec<DebriefAnalysis> {
    let ch = &parsed.channels;
    let mut runs: Vec<(i32, std::ops::Range<usize>)> = Vec::new();
    let mut start = 0usize;
    for i in 1..=ch.sample_count {
        if i == ch.sample_count || ch.session_num[i] != ch.session_num[start] {
            runs.push((ch.session_num[start], start..i));
            start = i;
        }
    }
    if runs.len() <= 1 {
        return vec![analyze_ibt(parsed)];
    }

    let analyses: Vec<DebriefAnalysis> = runs
        .into_iter()
        .filter(|(_, r)| r.len() >= 20)
        .filter_map(|(num, r)| {
            let mut sub = parsed.clone();
            sub.channels = ch.slice(r.clone());
            sub.meta.record_count = r.len();
            sub.meta.duration_sec =
                (ch.session_time[r.end - 1] - ch.session_time[r.start]).max(0.0);
            sub.meta.session_type = parsed
                .meta
                .session_types
                .iter()
                .find(|(n, _)| *n == num)
                .map(|(_, t)| t.clone())
                .unwrap_or_else(|| format!("Session {}", num + 1));
            let a = analyze_ibt(&sub);
            (!a.laps.is_empty()).then_some(a)
        })
        .collect();
    if analyses.is_empty() {
        vec![analyze_ibt(parsed)]
    } else {
        analyses
    }
}

/// Drag deceleration of a typical race car is about `K·v²` (GT3: ½·ρ·CdA/m ≈ 3.5e-4 per metre).
const TYPICAL_DRAG_PER_M: f64 = 3.5e-4;
/// A lap counts as towed when, on some straight, it pulls as if at least this share of the
/// drag were gone. A tow behind another car removes far more; wind changes much less.
const SLIPSTREAM_DRAG_SHARE: f64 = 0.08;
/// ...and that must be this many times the other laps' own lap-to-lap spread.
const SLIPSTREAM_NOISE_FACTOR: f64 = 3.0;
const MIN_STRAIGHT_BINS: usize = 25;
/// Below this, drag (and so any tow) is too small to measure.
const MIN_TOW_SPEED_KPH: f32 = 120.0;
/// Laps are only compared with laps this close in speed at the same point (share of speed).
const SIMILAR_SPEED: f64 = 0.05;
/// Acceleration is taken over ±this many resample bins.
const ACCEL_WINDOW_BINS: usize = 4;

/// One flat-out stretch of track, as a range of resample bins.
fn full_throttle_straights(
    laps: &BTreeMap<i32, ResampledLap>,
    nums: &[i32],
) -> Vec<std::ops::Range<usize>> {
    let bins = laps[&nums[0]].bins;
    let flat_out = |b: usize| {
        let n = nums
            .iter()
            .filter(|n| {
                let l = &laps[n];
                l.throttle_pct[b] >= 97.0 && l.brake_pct[b] < 2.0
            })
            .count();
        n * 4 >= nums.len() * 3 // flat out on at least 3 of 4 laps
    };
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    for b in 0..=bins {
        let on = b < bins && flat_out(b);
        match (on, start) {
            (true, None) => start = Some(b),
            (false, Some(s)) => {
                if b - s >= MIN_STRAIGHT_BINS {
                    out.push(s..b);
                }
                start = None;
            }
            _ => {}
        }
    }
    out
}

/// Flat-out acceleration (m/s²) and speed (m/s) of `lap` at bin `b`; `None` off throttle.
fn flat_out_accel(lap: &ResampledLap, b: usize) -> Option<(f64, f64)> {
    let w = ACCEL_WINDOW_BINS;
    if b < w || b + w >= lap.bins {
        return None;
    }
    let flat = (b - w..=b + w).all(|i| lap.throttle_pct[i] >= 95.0 && lap.brake_pct[i] < 2.0);
    let dt = (lap.elapsed_time[b + w] - lap.elapsed_time[b - w]) as f64;
    if !flat || dt <= 0.0 {
        return None;
    }
    let dv = (lap.speed_kph[b + w] - lap.speed_kph[b - w]) as f64 / 3.6;
    Some((dv / dt, lap.speed_kph[b] as f64 / 3.6))
}

/// Returns `(lap, drag share)` for laps that pulled clearly harder than usual on some
/// straight, as if that share of the drag were gone.
///
/// Flat out, `a = P/v − K·(v + headwind)² − hill`. At each point of a straight every lap
/// gives its pulling power `P = v·(a + K·(v + headwind)²)`. An identical car has the same `P`
/// whatever its exit speed, so a better or worse exit is never a tow. A tow (drag `K` down by
/// a share `s`) raises it by `s·K·v·(v + headwind)²`; the score divides by the still-air `K·v³`. Laps are compared at the same point, so the hill
/// cancels, and only with laps within ±5 % of their speed there, which keeps the small `hill·Δv`
/// leftover well under the threshold. Near top speed this still works: the tow pulls on while
/// the other laps stall.
///
/// Wind is iRacing's start/finish wind along the car's heading. `WindDir` is taken as the
/// direction the wind comes from (the usual weather convention), so `WindDir == YawNorth` is
/// a headwind. A steady wind cancels between laps; it matters when it changes in a session.
pub fn detect_slipstream(laps: &BTreeMap<i32, ResampledLap>, nums: &[i32]) -> Vec<(i32, f64)> {
    if nums.len() < 4 {
        return Vec::new();
    }
    let k = TYPICAL_DRAG_PER_M;
    let mut worst: BTreeMap<i32, f64> = BTreeMap::new();
    for range in full_throttle_straights(laps, nums) {
        // Per lap: drag-share excess at each usable point of this straight.
        let mut excess: BTreeMap<i32, Vec<f64>> = BTreeMap::new();
        let mut noise: Vec<f64> = Vec::new();
        for b in range.clone() {
            // (lap, pulling power per kg, speed)
            let here: Vec<(i32, f64, f64)> = nums
                .iter()
                .filter_map(|&n| {
                    let lap = &laps[&n];
                    let (a, v) = flat_out_accel(lap, b)?;
                    let head = lap.wind_along_ms.as_ref().map_or(0.0, |w| w[b] as f64);
                    Some((n, v * (a + k * (v + head).powi(2)), v))
                })
                .collect();
            if here.len() < 4 {
                continue;
            }
            let speeds: Vec<f64> = here.iter().map(|x| x.2).collect();
            let v_typ = median(&speeds);
            if v_typ * 3.6 < MIN_TOW_SPEED_KPH as f64 {
                continue;
            }
            for &(n, p, v) in &here {
                let others: Vec<f64> = here
                    .iter()
                    .filter(|(m, _, vm)| *m != n && (vm - v).abs() <= SIMILAR_SPEED * v)
                    .map(|x| x.1)
                    .collect();
                if others.len() < 3 {
                    continue;
                }
                excess
                    .entry(n)
                    .or_default()
                    .push((p - median(&others)) / (k * v.powi(3)));
            }
            let powers: Vec<f64> = here.iter().map(|x| x.1).collect();
            noise.push(robust_spread(&powers) / (k * v_typ.powi(3)));
        }
        if noise.is_empty() {
            continue;
        }
        let noise = median(&noise);
        for (n, ex) in excess {
            if ex.len() < MIN_STRAIGHT_BINS / 2 {
                continue;
            }
            let share = median(&ex);
            if share >= SLIPSTREAM_DRAG_SHARE && share >= SLIPSTREAM_NOISE_FACTOR * noise {
                let e = worst.entry(n).or_insert(share);
                *e = e.max(share);
            }
        }
    }
    worst.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::{balance, brake_point, compare_corner, fit_steering, line_offset};
    use crate::debrief::ibt::{parser::parse_ibt_bytes, sample::generate_sample_ibt_bytes};

    #[test]
    fn line_offset_is_in_meters_and_knows_the_outside_of_the_corner() {
        let p = parse_ibt_bytes(&generate_sample_ibt_bytes(5)).unwrap();
        let an = super::analyze_ibt(&p);
        let mut a = an.resampled_laps[&2].clone();
        // A left-handed circle of 100 m radius, and the same circle 2 m further out.
        let circle = |r: f64| {
            let at = |b: usize| {
                let w = b as f64 / 999.0 * std::f64::consts::TAU;
                let (n, e) = (r * w.sin() / 110_574.0, r * w.cos() / 111_320.0);
                [50.0 + n, 14.0 + e / 50f64.to_radians().cos()]
            };
            Some((0..a.bins).map(at).collect::<Vec<_>>())
        };
        let (inner, outer) = (circle(100.0), circle(102.0));
        a.pos = inner;
        let mut b = a.clone();
        b.pos = outer;
        let off = line_offset(&a, &b).unwrap();
        assert!(off.iter().all(|m| (m + 2.0).abs() < 0.05), "right of A");
        let wider = compare_corner(&a, &b, &an.segments, &an.segments[0], 628.0).wider_m;
        assert!(wider.unwrap().iter().all(|m| (m - 2.0).abs() < 0.05));
    }

    #[test]
    fn corners_account_for_the_whole_lap_from_the_first_one() {
        let p = parse_ibt_bytes(&generate_sample_ibt_bytes(5)).unwrap();
        let an = super::analyze_ibt(&p);
        let a = &an.resampled_laps[&an.default_ref_lap.unwrap()];
        let laps = super::comparable_laps(&an.laps, &an.resampled_laps);
        let others = laps.iter().filter(|n| **n != a.lap_number);
        let losses = |seg| {
            let lap = |n| &an.resampled_laps[n];
            let lost = |n| compare_corner(a, lap(n), &an.segments, seg, 5000.0).total_sec();
            others.clone().map(lost).collect::<Vec<f64>>()
        };
        let first = (an.segments[0].start_pct * (a.bins - 1) as f64).round() as usize;
        let mut sums = vec![0.0; others.clone().count()];
        for seg in &an.segments {
            let lost = losses(seg);
            assert!((super::median(&lost) - seg.median_loss_sec).abs() < 1e-4);
            sums.iter_mut().zip(&lost).for_each(|(s, l)| *s += l);
        }
        assert!(sums.len() > 1);
        for (n, sum) in others.zip(sums) {
            let b = &an.resampled_laps[n];
            let from = |l: &super::ResampledLap| l.elapsed_time[l.bins - 1] - l.elapsed_time[first];
            assert!((f64::from(from(b) - from(a)) - sum).abs() < 1e-3);
        }
    }

    #[test]
    fn balance_is_measured_against_the_cars_own_steering() {
        let p = parse_ibt_bytes(&generate_sample_ibt_bytes(5)).unwrap();
        let mut l = super::analyze_ibt(&p).resampled_laps[&2].clone();
        // A car with an 8:1 rack that needs 3° more per g, driven cleanly.
        for b in 0..l.bins {
            let g = (b as f32 / 40.0).sin() * 1.5;
            let v = 40.0 + (b as f32 / 90.0).cos() * 15.0;
            let yaw = g * 9.81 / v;
            l.speed_kph[b] = v * 3.6;
            l.lat_g[b] = g;
            l.yaw_rate_deg_s[b] = yaw.to_degrees();
            l.steering_deg[b] = (yaw / v * 2.6 * 8.0).to_degrees() + 3.0 * g;
        }
        let fit = fit_steering(std::iter::once(&l)).unwrap();
        assert!(balance(&l, fit).iter().all(|d| d.abs() < 0.1));
        let turn = (0..l.bins).find(|&b| l.lat_g[b] < -1.0).unwrap();
        l.steering_deg[turn] += 20.0; // catching a slide in a right-hander
        assert!(balance(&l, fit)[turn] > 19.0);
        l.steering_deg[turn] -= 40.0; // winding on lock against a washed-out front
        assert!(balance(&l, fit)[turn] < -19.0);
    }

    #[test]
    fn a_dab_on_the_straight_is_not_the_braking_point() {
        let mut brake = vec![0.0f32; 100];
        brake[20..23].fill(50.0); // dab
        brake[55..80].fill(24.0); // the corner's braking, on before its window opens at 60
        assert_eq!(brake_point(&brake, 10, 60, 90), Some(54.5));
        assert_eq!(brake_point(&brake, 10, 40, 90), Some(54.5));
    }

    #[test]
    fn fuel_burn_comes_from_clean_laps_that_used_fuel() {
        let p = parse_ibt_bytes(&generate_sample_ibt_bytes(5)).unwrap();
        let template = super::analyze_ibt(&p).laps[0].clone();
        let lap = |is_clean, lap_time_sec, fuel_used_liters| super::LapSummary {
            is_clean,
            lap_time_sec,
            fuel_used_liters,
            ..template.clone()
        };
        let unusable = [
            lap(false, 200.0, Some(9.0)),
            lap(true, 200.0, Some(0.0)),
            lap(true, 200.0, Some(f32::NAN)),
            lap(true, 200.0, None),
            lap(true, 0.0, Some(9.0)),
        ];
        assert!(super::fuel_stats(&unusable).is_none());

        let mut laps = unusable.to_vec();
        laps.extend([
            lap(true, 100.0, Some(2.5)),
            lap(true, 101.0, Some(3.0)),
            lap(true, 99.0, Some(2.0)),
        ]);
        let f = super::fuel_stats(&laps).unwrap();
        assert_eq!((f.median_l_per_lap, f.max_l_per_lap), (2.5, 3.0));
        assert_eq!((f.median_lap_sec, f.lap_count), (100.0, 3));
        assert_eq!(f.race_fuel_liters(45, 1), (27, 70.0));
        // Time left on the clock at the line means one more lap.
        assert_eq!(f.race_fuel_liters(46, 0), (28, 70.0));
    }

    /// 200 cornering samples with a Max Force of 10 N·m, the first 20 of them at `peak_nm`.
    fn ffb_stint(peak_nm: f32) -> super::ParsedIbt {
        let mut p = parse_ibt_bytes(&generate_sample_ibt_bytes(5)).unwrap();
        p.channels = p.channels.slice(0..200);
        p.meta.max_ffb_nm = 10.0;
        let ch = &mut p.channels;
        ch.on_pit_road.fill(0);
        ch.track_surface.fill(3);
        ch.lap_dist_pct.fill(0.5);
        ch.speed.fill(40.0);
        ch.lat_accel = Some(vec![-10.0; 200]);
        ch.max_ffb_nm = Some(vec![10.0; 200]);
        let mut torque = vec![-5.0; 200];
        torque[..20].fill(-peak_nm);
        ch.steer_torque_nm = Some(torque);
        p
    }

    #[test]
    fn brake_release_is_the_end_of_the_corners_braking() {
        let release = |brake: &[f32]| super::brake_release(brake, 0, 1, 4, brake.len() - 1);
        // Trail braking past the slowest point.
        assert_eq!(
            release(&[0.0, 90.0, 60.0, 40.0, 24.0, 12.0, 4.0, 0.0]),
            Some(5.5)
        );
        assert_eq!(release(&[0.0, 9.0, 0.0, 0.0, 0.0, 0.0]), None, "no braking");
        for twice in [
            [0.0, 90.0, 0.0, 0.0, 50.0, 0.0],
            [0.0, 50.0, 0.0, 0.0, 90.0, 0.0],
        ] {
            assert_eq!(release(&twice), None, "braked twice");
        }
        assert_eq!(release(&[0.0, 90.0, 60.0, 40.0, 30.0]), None, "still on");
    }

    #[test]
    fn ffb_clipping_is_read_from_the_output_or_else_from_the_torque() {
        let mut p = ffb_stint(12.3);
        let f = super::ffb_stats(&p).unwrap();
        assert_eq!(f.clip_pct, 10.0);
        assert!((f.p99_torque_nm - 12.3).abs() < 1e-3);
        assert_eq!(f.suggested_max_force_nm, Some(13.0));

        // The output channel decides when the recording has it.
        p.channels.steer_pct_torque_sign = Some(vec![0.5; 200]);
        let f = super::ffb_stats(&p).unwrap();
        assert_eq!((f.clip_pct, f.suggested_max_force_nm), (0.0, None));

        // Non-linear force feedback clips below Max Force; raising that is no cure.
        let mut p = ffb_stint(8.1);
        assert_eq!(super::ffb_stats(&p).unwrap().clip_pct, 0.0);
        let mut pct = vec![0.5; 200];
        pct[..20].fill(-1.0);
        p.channels.steer_pct_torque_sign = Some(pct);
        let f = super::ffb_stats(&p).unwrap();
        assert_eq!((f.clip_pct, f.suggested_max_force_nm), (10.0, None));
    }

    #[test]
    fn ffb_clipping_counts_only_cornering_on_track() {
        let mut p = ffb_stint(12.3);
        let ch = &mut p.channels;
        ch.on_pit_road[..4].fill(1);
        ch.track_surface[4..8].fill(0);
        ch.lap_dist_pct[8..12].fill(-1.0);
        ch.speed[12..16].fill(5.0);
        ch.lat_accel.as_mut().unwrap()[16..20].fill(1.0);
        let f = super::ffb_stats(&p).unwrap();
        assert_eq!((f.clip_pct, f.p99_torque_nm), (0.0, 5.0));

        p.channels.on_pit_road[..101].fill(1);
        assert!(super::ffb_stats(&p).is_none(), "99 samples are too few");
    }

    #[test]
    fn ffb_needs_measured_torque_and_max_force() {
        let mut p = ffb_stint(12.3);
        p.meta.steer_force_estimated = true;
        assert!(super::ffb_stats(&p).is_none());
        p.meta.steer_force_estimated = false;
        p.channels.max_ffb_nm = None;
        assert!(super::ffb_stats(&p).is_none());

        // Parser-backed: channel present in header, but all readings are zero (parser falls back).
        let mut bytes = generate_sample_ibt_bytes(3);
        let mut parsed = parse_ibt_bytes(&bytes).unwrap();
        parsed.channels.lat_accel = Some(vec![-10.0; parsed.channels.sample_count]);
        assert!(
            super::ffb_stats(&parsed).is_some(),
            "unchanged fixture with LatAccel must produce FfbStats"
        );
        let mf_vh = parsed
            .var_headers
            .iter()
            .find(|v| v.name == "SteeringWheelMaxForceNm")
            .unwrap();
        let data_off = parsed.header.data_offset as usize;
        let row_len = parsed.header.buf_len as usize;
        for i in 0..parsed.meta.record_count {
            let off = data_off + i * row_len + mf_vh.offset as usize;
            bytes[off..off + 4].copy_from_slice(&0.0f32.to_le_bytes());
        }
        let mut reparsed = parse_ibt_bytes(&bytes).unwrap();
        reparsed.channels.lat_accel = Some(vec![-10.0; reparsed.channels.sample_count]);
        assert!(reparsed
            .meta
            .available_channels
            .iter()
            .any(|c| c == "SteeringWheelMaxForceNm"));
        assert!(reparsed.meta.max_ffb_nm >= 18.0, "fallback populated meta");
        assert!(super::ffb_stats(&reparsed).is_none());
    }

    #[test]
    fn ffb_uses_each_sessions_own_max_force() {
        let mut p = ffb_stint(12.3);
        // Simulate a multi-session file whose recording-wide meta.max_ffb_nm was higher in another session.
        p.meta.max_ffb_nm = 30.0;
        let f = super::ffb_stats(&p).unwrap();
        assert_eq!(f.max_ffb_nm, 10.0);
        assert_eq!(f.clip_pct, 10.0);
        assert_eq!(f.suggested_max_force_nm, Some(13.0));
    }

    #[test]
    fn garage_lap_with_negative_dist_is_not_resampled() {
        let mut p = parse_ibt_bytes(&generate_sample_ibt_bytes(3)).unwrap();
        // Make lap 1 spend >= 10 s in the garage / towed with minimal real distance.
        for i in 0..p.channels.sample_count {
            if p.channels.lap[i] == 1 {
                p.channels.lap_dist_pct[i] = if i % 2 == 0 { -1.0 } else { 0.05 };
            }
        }
        let a = super::analyze_ibt(&p);
        assert!(
            !a.resampled_laps.contains_key(&1),
            "lap with -1.0 dist and 0.0 coverage must not be resampled"
        );
    }
}
