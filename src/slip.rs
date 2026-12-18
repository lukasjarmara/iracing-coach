//! Live wheel lock / wheelspin detection. iRacing has no lock or slip channel, so this
//! compares wheel speed with car speed when the per-wheel speeds are available, and
//! otherwise engine RPM with car speed in the current gear (driven wheels only).

/// Below this car speed (m/s) nothing is flagged.
const MIN_SPEED: f32 = 8.0;
// Thresholds from ~230 laps of real .ibt recordings with wheel speeds (11 cars): hard
// braking typically peaks at 9-13% slip with ABS and up to 34% on the MX-5, while full
// lockups go past 40%; GT cars mostly stay under 12% on power. Against the wheel speeds,
// the RPM fallback finds 27 of 68 spins (27 of its 39 calls match) and 7 of 118 locks
// (6 of 6 calls match): it cannot see undriven wheels.
/// A wheel this much slower than the car while braking is locking.
const LOCK_SLIP: f32 = 0.35;
/// A wheel this much faster than the car on throttle is spinning.
const SPIN_SLIP: f32 = 0.15;
/// RPM per m/s this much above the gear's learned ratio on throttle is wheelspin.
const RPM_SPIN: f32 = 0.15;
/// RPM per m/s this much below the learned ratio on the brakes is a driven-wheel lock.
const RPM_LOCK: f32 = 0.35;
/// Seconds after a gear change before the RPM ratio is trusted again.
const SHIFT_HOLD_S: f64 = 0.5;
/// Step (fraction of the ratio) of the running median per sample.
const MEDIAN_STEP: f32 = 0.002;
/// Ratio samples needed before a gear's ratio is used.
const MIN_LEARNED: u32 = 30;
/// Consecutive frames a condition must hold (50 ms at 60 Hz).
const DEBOUNCE: u8 = 3;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SlipInput {
    pub t: f64,
    /// m/s
    pub speed: f32,
    pub brake: f32,
    pub throttle: f32,
    pub gear: i32,
    pub rpm: Option<f32>,
    /// 1 = clutch fully engaged. `None` = channel missing.
    pub clutch: Option<f32>,
    /// LF, RF, LR, RR wheel speeds (m/s).
    pub wheels: Option<[f32; 4]>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Slip {
    pub lock: bool,
    pub spin: bool,
}

#[derive(Debug, Clone, Copy, Default)]
struct GearRatio {
    rpm_per_ms: f32,
    samples: u32,
}

#[derive(Debug, Default)]
pub struct SlipDetector {
    ratios: [GearRatio; 10],
    /// The wheel speed channels have carried data (they all read 0 in a four-wheel lock).
    wheels_live: bool,
    gear: i32,
    gear_since: f64,
    lock_frames: u8,
    spin_frames: u8,
}

impl SlipDetector {
    pub fn wheels_live(&self) -> bool {
        self.wheels_live
    }

    pub fn update(&mut self, s: &SlipInput) -> Slip {
        if s.gear != self.gear {
            self.gear = s.gear;
            self.gear_since = s.t;
        }
        self.wheels_live |= s.wheels.is_some_and(|w| w.iter().any(|v| *v > 1.0));
        let (lock, spin) = if !s.speed.is_finite() || s.speed < MIN_SPEED {
            (false, false)
        } else if let Some(w) = s.wheels.filter(|_| self.wheels_live) {
            let slowest = w.iter().copied().fold(f32::INFINITY, f32::min);
            let fastest = w.iter().copied().fold(0.0, f32::max);
            (
                s.brake > 0.05 && slowest < s.speed * (1.0 - LOCK_SLIP),
                s.throttle > 0.1 && fastest > s.speed * (1.0 + SPIN_SLIP),
            )
        } else {
            self.by_rpm(s)
        };
        self.lock_frames = if lock {
            self.lock_frames.saturating_add(1)
        } else {
            0
        };
        self.spin_frames = if spin {
            self.spin_frames.saturating_add(1)
        } else {
            0
        };
        Slip {
            lock: self.lock_frames >= DEBOUNCE,
            spin: self.spin_frames >= DEBOUNCE,
        }
    }

    fn by_rpm(&mut self, s: &SlipInput) -> (bool, bool) {
        let Some(rpm) = s.rpm.filter(|r| r.is_finite() && *r > 500.0) else {
            return (false, false);
        };
        // A slipping clutch moves RPM without the wheels.
        let settled = s.t - self.gear_since >= SHIFT_HOLD_S && s.clutch.is_none_or(|c| c > 0.99);
        let Some(g) = usize::try_from(s.gear).ok().filter(|g| (1..10).contains(g)) else {
            return (false, false);
        };
        if !settled {
            return (false, false);
        }
        let ratio = rpm / s.speed;
        let learned = self.ratios[g];
        let spin = learned.samples >= MIN_LEARNED
            && s.throttle > 0.2
            && s.brake < 0.02
            && ratio > learned.rpm_per_ms * (1.0 + RPM_SPIN);
        let lock = learned.samples >= MIN_LEARNED
            && s.brake > 0.1
            && ratio < learned.rpm_per_ms * (1.0 - RPM_LOCK);
        // Learn the gear's typical ratio on power: a running median (fixed steps toward
        // each sample), so neither spins nor normal drivetrain wobble drag it away.
        if s.throttle > 0.2 && s.brake < 0.02 {
            let r = &mut self.ratios[g];
            if r.samples == 0 {
                r.rpm_per_ms = ratio;
            } else {
                r.rpm_per_ms += r.rpm_per_ms * MEDIAN_STEP * (ratio - r.rpm_per_ms).signum();
            }
            r.samples = r.samples.saturating_add(1);
        }
        (lock, spin)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(t: f64, speed: f32, brake: f32, throttle: f32, rpm: f32) -> SlipInput {
        SlipInput {
            t,
            speed,
            brake,
            throttle,
            gear: 3,
            rpm: Some(rpm),
            clutch: Some(1.0),
            wheels: None,
        }
    }

    /// Two seconds of clean acceleration in 3rd at 150 rpm per m/s.
    fn learned() -> (SlipDetector, f64) {
        let mut d = SlipDetector::default();
        let mut t = 0.0;
        for i in 0..120 {
            let v = 30.0 + i as f32 * 0.1;
            assert_eq!(d.update(&input(t, v, 0.0, 0.8, v * 150.0)), Slip::default());
            t += 1.0 / 60.0;
        }
        (d, t)
    }

    #[test]
    fn wheel_speeds_show_a_lock_and_a_spin_after_the_debounce() {
        let mut d = SlipDetector::default();
        let mut s = SlipInput {
            speed: 40.0,
            brake: 0.9,
            wheels: Some([20.0, 40.0, 40.0, 40.0]),
            ..Default::default()
        };
        assert!(!d.update(&s).lock);
        assert!(!d.update(&s).lock);
        assert!(d.update(&s).lock);
        s.wheels = Some([0.0; 4]);
        assert!(d.update(&s).lock, "all four wheels stopped");
        s.wheels = Some([30.0, 40.5, 40.0, 41.0]);
        assert!(!d.update(&s).lock, "25% slip is hard braking, not a lock");
        s.brake = 0.0;
        s.throttle = 1.0;
        s.wheels = Some([40.0, 40.0, 47.0, 46.0]);
        for _ in 0..3 {
            d.update(&s);
        }
        assert!(d.update(&s).spin);
    }

    #[test]
    fn rpm_flare_in_gear_is_wheelspin() {
        let (mut d, t) = learned();
        let mut out = Slip::default();
        for i in 0..4 {
            out = d.update(&input(t + i as f64 / 60.0, 42.0, 0.0, 1.0, 42.0 * 180.0));
        }
        assert!(out.spin && !out.lock);
    }

    #[test]
    fn rpm_drop_on_the_brakes_is_a_lock_but_a_downshift_is_not() {
        let (mut d, t) = learned();
        let mut out = Slip::default();
        for i in 0..4 {
            out = d.update(&input(t + i as f64 / 60.0, 42.0, 0.9, 0.0, 42.0 * 90.0));
        }
        assert!(out.lock && !out.spin);
        // The same drop right after shifting back into 3rd is ignored.
        let mut shift = input(t + 0.2, 42.0, 0.9, 0.0, 42.0 * 90.0);
        shift.gear = 4;
        d.update(&shift);
        shift.gear = 3;
        for i in 0..5 {
            shift.t = t + 0.25 + i as f64 / 60.0;
            assert_eq!(d.update(&shift), Slip::default());
        }
    }

    #[test]
    fn nothing_is_flagged_at_walking_pace() {
        let mut d = SlipDetector::default();
        let mut s = input(0.0, 5.0, 1.0, 0.0, 3000.0);
        s.wheels = Some([0.0, 5.0, 5.0, 5.0]);
        for _ in 0..5 {
            assert_eq!(d.update(&s), Slip::default());
        }
    }
}
