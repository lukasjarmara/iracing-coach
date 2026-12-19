//! Big lockups that came with lost time, from the per-wheel speeds in an `.ibt` file.
//!
//! In ~230 laps of real recordings most big lockups cost nothing (an unloaded inside wheel
//! locks on fast laps too), so a lockup is only reported when its lap was also clearly
//! slower through that stretch than the driver's other laps.

use std::collections::BTreeMap;

use super::analyzer::{median, robust_spread};
use super::types::{RawTelemetryChannels, ResampledLap};

const MIN_SPEED_MS: f32 = 8.0;
const MIN_BRAKE: f32 = 0.05;
/// A wheel this much slower than the car is locking; hard braking peaks at 9-34 %.
const LOCK_SLIP: f32 = 0.40;
const MIN_LOCK_SEC: f64 = 0.1;
/// Bouts closer together than this are one lockup.
const MERGE_SEC: f64 = 0.5;
/// The stretch that is timed: this much of the lap before the lockup and after its end.
const LEAD_PCT: f32 = 0.01;
const TAIL_PCT: f32 = 0.04;
const MIN_OTHER_LAPS: usize = 4;
const MIN_LOSS_SEC: f64 = 0.15;
const LOSS_SPREADS: f64 = 2.0;
/// Already sliding this much when the wheel locked: the spin came first.
const MAX_SLIDE_DEG: f32 = 20.0;

const WHEELS: [&str; 4] = ["FL", "FR", "RL", "RR"];

#[derive(Debug, Clone, PartialEq)]
pub struct Lockup {
    pub lap_number: i32,
    /// Where the wheel locked, and the stretch its loss was timed over (fractions of a lap).
    pub pct: f32,
    pub window: (f32, f32),
    /// "FL", or "FL+FR" when several wheels locked.
    pub wheels: String,
    pub lock_sec: f64,
    /// Time lost over the stretch against the median of the other laps.
    pub loss_sec: f64,
}

fn elapsed_at(lap: &ResampledLap, pct: f32) -> f64 {
    let x = pct.clamp(0.0, 1.0) * (lap.bins - 1) as f32;
    let i = (x as usize).min(lap.bins - 2);
    let (a, b) = (lap.elapsed_time[i] as f64, lap.elapsed_time[i + 1] as f64);
    a + (b - a) * (x - i as f32) as f64
}

/// Runs of samples in `range` where some wheel is locking, with short gaps bridged.
fn bouts(
    ch: &RawTelemetryChannels,
    wheels: &[[f32; 4]],
    range: std::ops::RangeInclusive<usize>,
) -> Vec<(usize, usize, [f64; 4])> {
    let mut out: Vec<(usize, usize, [f64; 4])> = Vec::new();
    for i in range {
        let v = ch.speed[i];
        if v < MIN_SPEED_MS || ch.brake[i] <= MIN_BRAKE {
            continue;
        }
        let locked = wheels[i].map(|w| w < v * (1.0 - LOCK_SLIP));
        if !locked.contains(&true) {
            continue;
        }
        let dt = match i {
            0 => 0.0,
            _ => (ch.session_time[i] - ch.session_time[i - 1]).clamp(0.0, MIN_LOCK_SEC),
        };
        match out.last_mut() {
            Some(b) if ch.session_time[i] - ch.session_time[b.1] <= MERGE_SEC => b.1 = i,
            _ => out.push((i, i, [0.0; 4])),
        }
        let secs = &mut out.last_mut().unwrap().2;
        for (s, l) in secs.iter_mut().zip(locked) {
            *s += if l { dt } else { 0.0 };
        }
    }
    out
}

/// Lockups on `laps` (number and raw sample range; only laps at racing pace), biggest loss
/// first, or why they could not be checked.
pub fn find_lockups(
    ch: &RawTelemetryChannels,
    laps: &[(i32, usize, usize)],
    resampled: &BTreeMap<i32, ResampledLap>,
) -> Result<Vec<Lockup>, &'static str> {
    let wheels = ch
        .wheel_speeds
        .as_ref()
        .filter(|w| w.iter().flatten().any(|v| *v > 1.0))
        .ok_or("no wheel speeds in this recording")?;
    let slide_deg = ch
        .slide_deg
        .as_ref()
        .ok_or("no car velocity in this recording")?;
    let laps: Vec<_> = laps
        .iter()
        .filter_map(|&(n, start, end)| Some((n, start, end, resampled.get(&n)?)))
        .collect();
    if laps.len() <= MIN_OTHER_LAPS {
        return Err("too few full laps to compare");
    }

    let mut found: Vec<Lockup> = Vec::new();
    for &(lap_number, start, end, lap) in &laps {
        for (first, last, secs) in bouts(ch, wheels, start..=end) {
            let lock_sec = secs.iter().copied().fold(0.0, f64::max);
            let sliding = slide_deg[first].abs() > MAX_SLIDE_DEG;
            if lock_sec < MIN_LOCK_SEC || sliding {
                continue;
            }
            let pct = ch.lap_dist_pct[first];
            let window = (
                (pct - LEAD_PCT).max(0.0),
                (ch.lap_dist_pct[last] + TAIL_PCT).min(1.0),
            );
            let versus_others = |from: f32, to: f32| {
                let time = |l: &ResampledLap| elapsed_at(l, to) - elapsed_at(l, from);
                let others: Vec<f64> = laps
                    .iter()
                    .filter(|l| l.0 != lap_number)
                    .map(|l| time(l.3))
                    .collect();
                (time(lap) - median(&others), robust_spread(&others))
            };
            let (over_window, spread) = versus_others(window.0, window.1);
            // Time already gone before the lockup (traffic, contact) is not about it.
            let (lost_before, _) = versus_others(window.0, pct);
            let (lost_after, _) = versus_others(pct, window.1);
            let loss_sec = over_window.min(lost_after);
            if loss_sec < MIN_LOSS_SEC.max(LOSS_SPREADS * spread) || lost_before > MIN_LOSS_SEC {
                continue;
            }
            let names: Vec<&str> = WHEELS
                .iter()
                .zip(secs)
                .filter(|(_, s)| *s >= lock_sec * 0.5)
                .map(|(n, _)| *n)
                .collect();
            found.push(Lockup {
                lap_number,
                pct,
                window,
                wheels: names.join("+"),
                lock_sec,
                loss_sec,
            });
        }
    }
    found.sort_by(|a, b| b.loss_sec.total_cmp(&a.loss_sec));
    // Two lockups in one stretch would both claim the same lost time.
    let mut out: Vec<Lockup> = Vec::new();
    for l in found {
        let counted = out.iter().any(|o| {
            o.lap_number == l.lap_number && o.window.0 < l.window.1 && l.window.0 < o.window.1
        });
        if !counted {
            out.push(l);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use crate::debrief::ibt::{
        analyzer::analyze_ibt, parser::parse_ibt_bytes, sample::generate_sample_ibt_bytes,
        types::ParsedIbt,
    };

    /// The sample stint with lap 5's front-left locked for half a second under braking, and
    /// `lost` seconds going by right after it.
    fn stint(lost: f64) -> (ParsedIbt, usize) {
        let mut p = parse_ibt_bytes(&generate_sample_ibt_bytes(60)).unwrap();
        let ch = &mut p.channels;
        let mut wheels: Vec<[f32; 4]> = ch.speed.iter().map(|v| [*v; 4]).collect();
        let at = (0..ch.sample_count)
            .find(|&i| ch.lap[i] == 5 && ch.lap_dist_pct[i] > 0.1 && ch.brake[i] > 0.5)
            .unwrap();
        for w in &mut wheels[at..at + 30] {
            w[0] *= 0.1;
        }
        for t in &mut ch.session_time[at + 30..] {
            *t += lost;
        }
        ch.wheel_speeds = Some(wheels);
        ch.slide_deg = Some(vec![0.0; ch.sample_count]);
        (p, at)
    }

    #[test]
    fn reports_a_lockup_only_when_it_came_with_lost_time() {
        let (mut p, at) = stint(0.8);
        let found = analyze_ibt(&p).lockups.unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!((found[0].lap_number, found[0].wheels.as_str()), (5, "FL"));
        assert!((found[0].lock_sec - 0.5).abs() < 0.02, "{found:?}");
        assert!((found[0].loss_sec - 0.8).abs() < 0.3, "{found:?}");

        p.channels.slide_deg.as_mut().unwrap()[at] = -60.0;
        assert_eq!(
            analyze_ibt(&p).lockups.unwrap(),
            [],
            "spinning before it locked"
        );

        assert_eq!(
            analyze_ibt(&stint(0.0).0).lockups.unwrap(),
            [],
            "cost nothing"
        );

        p.channels.wheel_speeds = None;
        assert!(analyze_ibt(&p).lockups.is_err());
    }
}
