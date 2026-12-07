//! Zero-lag braking countdown: in-RAM WAV synthesis, async `PlaySoundW` playback and a
//! speed-compensated countdown scheduler (`time_to_brake = dist_to_brake_m / speed_ms`).

use crate::telemetry::BrakeZone;
use std::sync::OnceLock;

pub const SAMPLE_RATE: u32 = 22_050;
/// Fire each step this many seconds early to absorb one 60 Hz tick plus audio-device latency,
/// guaranteeing the `0.00s` BRAKE cue is caught before the brake point is passed.
pub const AUDIO_LEAD_S: f64 = 0.03;
/// If a brake point was passed within this many meters without its final cue, fire it late.
const MAX_LATE_M: f64 = 30.0;
/// Below this speed (m/s) no cues are played (pit lane, spins, standing start).
const MIN_CUE_SPEED_MS: f32 = 5.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tone {
    PipLow,
    PipMid,
    BrakeNow,
    BrushNow,
}

impl Tone {
    pub const ALL: [Tone; 4] = [Tone::PipLow, Tone::PipMid, Tone::BrakeNow, Tone::BrushNow];

    pub fn freq_hz(self) -> f32 {
        match self {
            Tone::PipLow => 660.0,
            Tone::PipMid => 880.0,
            Tone::BrakeNow => 1320.0,
            Tone::BrushNow => 1046.5,
        }
    }

    pub fn duration_ms(self) -> u32 {
        match self {
            Tone::PipLow => 55,
            Tone::PipMid => 60,
            Tone::BrakeNow => 150,
            Tone::BrushNow => 100,
        }
    }

    pub fn volume(self) -> f32 {
        match self {
            Tone::PipLow => 0.40,
            Tone::PipMid => 0.48,
            Tone::BrakeNow => 0.65,
            Tone::BrushNow => 0.50,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Tone::PipLow | Tone::PipMid => "pip",
            Tone::BrakeNow => "BRAKE!",
            Tone::BrushNow => "BRUSH",
        }
    }

    fn slot(self) -> usize {
        match self {
            Tone::PipLow => 0,
            Tone::PipMid => 1,
            Tone::BrakeNow => 2,
            Tone::BrushNow => 3,
        }
    }
}

/// Heavy zones: 1.50 -> 1.00 -> 0.50 -> 0.00 (BRAKE!).
pub const HEAVY_STEPS: [(f64, Tone); 4] = [
    (1.50, Tone::PipLow),
    (1.00, Tone::PipMid),
    (0.50, Tone::PipMid),
    (0.00, Tone::BrakeNow),
];
/// Light brush zones: 0.50 -> 0.00 (BRUSH).
pub const LIGHT_STEPS: [(f64, Tone); 2] = [(0.50, Tone::PipLow), (0.00, Tone::BrushNow)];

pub fn steps_for(zone: &BrakeZone) -> &'static [(f64, Tone)] {
    if zone.is_light {
        &LIGHT_STEPS
    } else {
        &HEAVY_STEPS
    }
}

/// Synthesize a 16-bit mono PCM WAV sine tone with 8 ms linear fade-in/out (no clicks).
pub fn synth_wav(freq_hz: f32, duration_ms: u32, volume: f32, sample_rate: u32) -> Vec<u8> {
    let n = (u64::from(sample_rate) * u64::from(duration_ms) / 1000) as usize;
    let fade = ((sample_rate as f32 * 0.008) as usize).max(1);
    let data_len = (n * 2) as u32;
    let mut out = Vec::with_capacity(44 + n * 2);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // fmt chunk size
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes()); // byte rate
    out.extend_from_slice(&2u16.to_le_bytes()); // block align
    out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    let vol = volume.clamp(0.0, 1.0);
    for i in 0..n {
        let env = if i < fade {
            i as f32 / fade as f32
        } else if i + fade >= n {
            (n - 1 - i) as f32 / fade as f32
        } else {
            1.0
        };
        let phase = 2.0 * std::f32::consts::PI * freq_hz * (i as f32 / sample_rate as f32);
        let v = (phase.sin() * vol * env).clamp(-1.0, 1.0);
        out.extend_from_slice(&((v * 32767.0) as i16).to_le_bytes());
    }
    out
}

/// The 4 cue tones, synthesized once per process into a `OnceLock` so asynchronous
/// `PlaySoundW(SND_MEMORY)` can never outlive its buffer (~12 KB total). Constructing
/// more `ToneBank`s (e.g. one per engine) reuses the same buffers instead of leaking.
#[derive(Debug, Clone, Copy)]
pub struct ToneBank {
    wavs: &'static [Vec<u8>; 4],
}

impl Default for ToneBank {
    fn default() -> Self {
        Self::new()
    }
}

impl ToneBank {
    pub fn new() -> Self {
        static WAVS: OnceLock<[Vec<u8>; 4]> = OnceLock::new();
        ToneBank {
            wavs: WAVS.get_or_init(|| {
                Tone::ALL.map(|t| synth_wav(t.freq_hz(), t.duration_ms(), t.volume(), SAMPLE_RATE))
            }),
        }
    }

    pub fn wav(&self, tone: Tone) -> &'static [u8] {
        &self.wavs[tone.slot()]
    }
}

/// RAII 1 ms system timer resolution (`timeBeginPeriod(1)` / `timeEndPeriod(1)`).
pub struct TimerResolutionGuard {
    #[allow(dead_code)]
    active: bool,
}

impl TimerResolutionGuard {
    pub fn new() -> Self {
        #[cfg(windows)]
        {
            // SAFETY: plain Win32 call with a constant argument.
            let ok = unsafe { windows_sys::Win32::Media::timeBeginPeriod(1) } == 0;
            TimerResolutionGuard { active: ok }
        }
        #[cfg(not(windows))]
        {
            TimerResolutionGuard { active: false }
        }
    }
}

impl Default for TimerResolutionGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for TimerResolutionGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        if self.active {
            // SAFETY: balances the successful timeBeginPeriod(1) in `new`.
            unsafe {
                windows_sys::Win32::Media::timeEndPeriod(1);
            }
        }
    }
}

/// Fire-and-forget audio output.
pub struct BeepPlayer {
    bank: ToneBank,
    enabled: bool,
    _timer: TimerResolutionGuard,
}

impl BeepPlayer {
    pub fn new(enabled: bool) -> Self {
        BeepPlayer {
            bank: ToneBank::new(),
            enabled,
            _timer: TimerResolutionGuard::new(),
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Returns immediately; playback is asynchronous. A new cue interrupts the previous one.
    pub fn play(&self, tone: Tone) {
        if !self.enabled {
            return;
        }
        play_wav(self.bank.wav(tone));
    }
}

#[cfg(windows)]
fn play_wav(wav: &'static [u8]) {
    use windows_sys::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
    // SAFETY: with SND_MEMORY the first argument points at an in-memory WAV image.
    // The buffer is 'static, so it outlives the asynchronous playback.
    unsafe {
        PlaySoundW(
            wav.as_ptr() as *const u16,
            std::ptr::null_mut(),
            SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
        );
    }
}

#[cfg(not(windows))]
fn play_wav(_wav: &'static [u8]) {
    use std::io::Write;
    // Terminal bell so dev builds on other OSes still give feedback.
    let mut out = std::io::stdout();
    let _ = out.write_all(b"\x07");
    let _ = out.flush();
}

/// A cue that should be played now.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BeepEvent {
    pub zone: BrakeZone,
    pub tone: Tone,
    /// The countdown step (seconds before the brake point) this cue represents.
    pub step_s: f64,
    pub time_to_brake_s: f64,
    pub dist_to_brake_m: f64,
}

/// HUD info about the next upcoming braking zone.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NextZone {
    pub zone: BrakeZone,
    pub dist_m: f64,
    pub time_s: f64,
}

/// Speed-compensated countdown scheduler. Pure logic, no I/O: call `update` every tick.
#[derive(Debug, Clone)]
pub struct BeepScheduler {
    zones: Vec<BrakeZone>,
    /// Effective cue points (zone start moved `brake_offset_m` earlier), wrapped to 0..1.
    brake_points: Vec<f64>,
    track_length_m: f64,
    brake_offset_m: f64,
    lead_s: f64,
    current: Option<usize>,
    next_step: usize,
    last_dist_m: f64,
}

impl BeepScheduler {
    pub fn new(
        zones: &[BrakeZone],
        track_length_m: f64,
        brake_offset_m: f64,
        include_light: bool,
    ) -> Self {
        let zones: Vec<BrakeZone> = zones
            .iter()
            .copied()
            .filter(|z| include_light || !z.is_light)
            .collect();
        let track_length_m = track_length_m.max(100.0);
        let brake_points = zones
            .iter()
            .map(|z| (z.start_pct - brake_offset_m / track_length_m).rem_euclid(1.0))
            .collect();
        BeepScheduler {
            zones,
            brake_points,
            track_length_m,
            brake_offset_m,
            lead_s: AUDIO_LEAD_S,
            current: None,
            next_step: 0,
            last_dist_m: f64::INFINITY,
        }
    }

    pub fn with_lead(mut self, lead_s: f64) -> Self {
        self.lead_s = lead_s.max(0.0);
        self
    }

    pub fn zones(&self) -> &[BrakeZone] {
        &self.zones
    }

    pub fn track_length_m(&self) -> f64 {
        self.track_length_m
    }

    pub fn brake_offset_m(&self) -> f64 {
        self.brake_offset_m
    }

    /// Forget countdown progress (e.g. after a tow, reset or reconnect).
    pub fn reset(&mut self) {
        self.current = None;
        self.next_step = 0;
        self.last_dist_m = f64::INFINITY;
    }

    /// Forward distance in meters from `pct` to zone `i`'s cue point, wrapping 1.0 -> 0.0.
    fn dist_to_m(&self, i: usize, pct: f64) -> f64 {
        (self.brake_points[i] - pct).rem_euclid(1.0) * self.track_length_m
    }

    fn nearest(&self, pct: f64) -> Option<(usize, f64)> {
        (0..self.zones.len())
            .map(|i| (i, self.dist_to_m(i, pct)))
            .min_by(|a, b| a.1.total_cmp(&b.1))
    }

    pub fn next_zone(&self, lap_dist_pct: f32, speed_ms: f32) -> Option<NextZone> {
        let pct = (lap_dist_pct as f64).rem_euclid(1.0);
        let (i, d) = self.nearest(pct)?;
        Some(NextZone {
            zone: self.zones[i],
            dist_m: d,
            time_s: d / speed_ms.max(1.0) as f64,
        })
    }

    /// Advance with the latest telemetry. Returns the cue to play this tick, if any.
    pub fn update(&mut self, lap_dist_pct: f32, speed_ms: f32) -> Option<BeepEvent> {
        if !lap_dist_pct.is_finite() || !speed_ms.is_finite() {
            return None;
        }
        let pct = (lap_dist_pct as f64).rem_euclid(1.0);
        let (idx, dist_m) = self.nearest(pct)?;
        let speed = speed_ms.max(1.0) as f64;
        let time_to = dist_m / speed;
        let moving = speed_ms >= MIN_CUE_SPEED_MS;

        // Re-acquire when the nearest zone changes, or when the same (single) zone's cue
        // point was just passed and its distance jumped from ~0 to ~one lap.
        let passed_current = dist_m > self.last_dist_m + 0.5 * self.track_length_m;
        if self.current != Some(idx) || passed_current {
            // The previous cue point was just passed: make sure its final cue isn't lost
            // (e.g. a dropped tick or a very fast approach).
            let mut late = None;
            if let Some(prev) = self.current {
                let steps = steps_for(&self.zones[prev]);
                let passed_by = self.track_length_m - self.dist_to_m(prev, pct);
                if moving
                    && self.next_step < steps.len()
                    && self.last_dist_m <= MAX_LATE_M
                    && passed_by <= MAX_LATE_M
                {
                    let (step_s, tone) = steps[steps.len() - 1];
                    late = Some(BeepEvent {
                        zone: self.zones[prev],
                        tone,
                        step_s,
                        time_to_brake_s: -passed_by / speed,
                        dist_to_brake_m: -passed_by,
                    });
                }
            }
            // Newly acquired zone: steps whose time has already gone by are stale -> skip.
            self.current = Some(idx);
            let steps = steps_for(&self.zones[idx]);
            self.next_step = steps
                .iter()
                .filter(|(t, _)| *t > time_to + self.lead_s)
                .count();
            if late.is_some() {
                self.last_dist_m = dist_m;
                return late;
            }
        }

        let steps = steps_for(&self.zones[idx]);
        let mut fire = None;
        for (k, &(t, _)) in steps.iter().enumerate().skip(self.next_step) {
            if time_to <= t + self.lead_s {
                fire = Some(k); // keep the latest step reached (skip intermediate ones)
            } else {
                break;
            }
        }
        self.last_dist_m = dist_m;
        let k = fire?;
        self.next_step = k + 1;
        if !moving {
            return None;
        }
        let (step_s, tone) = steps[k];
        Some(BeepEvent {
            zone: self.zones[idx],
            tone,
            step_s,
            time_to_brake_s: time_to,
            dist_to_brake_m: dist_m,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zone(index: usize, start_pct: f64, is_light: bool) -> BrakeZone {
        BrakeZone {
            index,
            start_pct,
            end_pct: start_pct + 0.02,
            peak_brake_pct: if is_light { 20.0 } else { 90.0 },
            target_gear: 3,
            min_speed_kmh: 108.0,
            is_light,
        }
    }

    /// Drive from `from_pct` for `seconds` at constant `speed` (60 Hz), collecting cues
    /// as (step_s, tone, distance-to-brake at fire time).
    fn drive(
        s: &mut BeepScheduler,
        len: f64,
        from_pct: f64,
        speed: f32,
        seconds: f64,
    ) -> Vec<(f64, Tone, f64)> {
        let mut out = Vec::new();
        let ticks = (seconds * 60.0) as usize;
        for k in 0..ticks {
            let pct = (from_pct + k as f64 * speed as f64 / 60.0 / len).rem_euclid(1.0);
            if let Some(ev) = s.update(pct as f32, speed) {
                out.push((ev.step_s, ev.tone, ev.dist_to_brake_m));
            }
        }
        out
    }

    #[test]
    fn wav_header_and_fade_envelope() {
        let wav = synth_wav(880.0, 60, 0.5, SAMPLE_RATE);
        let n = (SAMPLE_RATE as usize * 60) / 1000;
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..16], b"WAVEfmt ");
        assert_eq!(
            u32::from_le_bytes([wav[4], wav[5], wav[6], wav[7]]) as usize,
            wav.len() - 8
        );
        assert_eq!(u16::from_le_bytes([wav[22], wav[23]]), 1, "mono");
        assert_eq!(u16::from_le_bytes([wav[34], wav[35]]), 16, "16-bit");
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(wav.len(), 44 + n * 2);
        let sample = |i: usize| i16::from_le_bytes([wav[44 + 2 * i], wav[45 + 2 * i]]);
        assert_eq!(sample(0), 0, "fade-in starts silent");
        assert_eq!(sample(n - 1), 0, "fade-out ends silent");
        let peak = (0..n).map(|i| sample(i).unsigned_abs()).max().unwrap();
        assert!(peak > 15_000 && peak <= 16_384, "peak {peak}");
        let bank = ToneBank::new();
        for t in Tone::ALL {
            assert_eq!(&bank.wav(t)[0..4], b"RIFF");
            // Synthesized once: every bank shares the same buffers (no per-instance leak).
            assert!(std::ptr::eq(bank.wav(t), ToneBank::new().wav(t)));
        }
    }

    #[test]
    fn heavy_zone_full_countdown_is_speed_compensated() {
        let len = 3000.0;
        for speed in [30.0f32, 60.0, 80.0] {
            let mut s = BeepScheduler::new(&[zone(1, 0.5, false)], len, 0.0, true);
            // Start 4 s before the zone.
            let start = 0.5 - 4.0 * speed as f64 / len;
            let cues = drive(&mut s, len, start, speed, 4.2);
            let steps: Vec<f64> = cues.iter().map(|c| c.0).collect();
            assert_eq!(steps, vec![1.5, 1.0, 0.5, 0.0], "speed {speed}");
            assert_eq!(cues[3].1, Tone::BrakeNow);
            for (step, _, d) in &cues {
                // Fired within one tick of (step + lead): never late, never > lead early.
                let t = d / speed as f64;
                assert!(
                    t <= step + AUDIO_LEAD_S + 1e-4,
                    "step {step} fired late at {t}"
                );
                assert!(
                    t > step + AUDIO_LEAD_S - 1.0 / 60.0 - 1e-4,
                    "step {step} fired early at {t}"
                );
            }
        }
    }

    #[test]
    fn light_zone_only_two_cues() {
        let len = 3000.0;
        let mut s = BeepScheduler::new(&[zone(1, 0.5, true)], len, 0.0, true);
        let cues = drive(&mut s, len, 0.4, 50.0, 7.0);
        assert_eq!(
            cues.iter().map(|c| (c.0, c.1)).collect::<Vec<_>>(),
            vec![(0.5, Tone::PipLow), (0.0, Tone::BrushNow)]
        );
        // Light zones can be excluded entirely.
        let mut s = BeepScheduler::new(&[zone(1, 0.5, true)], len, 0.0, false);
        assert!(drive(&mut s, len, 0.4, 50.0, 7.0).is_empty());
    }

    #[test]
    fn wraps_across_start_finish() {
        let len = 2000.0;
        // Zone just after the line; we approach from 0.97.
        let mut s = BeepScheduler::new(&[zone(1, 0.01, false)], len, 0.0, true);
        let nz = s.next_zone(0.99, 50.0).unwrap();
        assert!((nz.dist_m - 40.0).abs() < 1e-3, "{}", nz.dist_m);
        // 120 m (2.4 s) to the cue point, crossing 1.0 -> 0.0 on the way.
        let cues = drive(&mut s, len, 0.95, 50.0, 2.6);
        assert_eq!(
            cues.iter().map(|c| c.0).collect::<Vec<_>>(),
            vec![1.5, 1.0, 0.5, 0.0]
        );

        // Offset pushes a zone at 0.001 back across the line to ~0.999.
        let s2 = BeepScheduler::new(&[zone(1, 0.001, false)], len, 4.0, true);
        let nz = s2.next_zone(0.99, 50.0).unwrap();
        assert!(
            (nz.dist_m - (0.011 * len - 4.0)).abs() < 1e-3,
            "{}",
            nz.dist_m
        );
    }

    #[test]
    fn brake_offset_moves_cue_earlier() {
        let len = 3000.0;
        let mut s = BeepScheduler::new(&[zone(1, 0.5, false)], len, 4.0, true);
        let nz = s.next_zone(0.4, 50.0).unwrap();
        assert!((nz.dist_m - (300.0 - 4.0)).abs() < 1e-3);
        let cues = drive(&mut s, len, 0.45, 50.0, 3.5);
        let brake = cues.last().unwrap();
        assert_eq!(brake.1, Tone::BrakeNow);
        // Fired before the cue point, i.e. at least 4 m before the reference brake point.
        assert!(brake.2 >= 0.0 && brake.2 <= 50.0 * (AUDIO_LEAD_S + 1.0 / 60.0) + 1e-6);
    }

    #[test]
    fn stale_steps_are_skipped_on_acquire_and_sequence_repeats_each_lap() {
        let len = 1000.0;
        let mut s = BeepScheduler::new(&[zone(1, 0.5, false)], len, 0.0, true);
        // Appear 0.8 s before the brake point (e.g. after a reset): only 0.5 and 0.0 fire.
        let cues = drive(&mut s, len, 0.5 - 0.8 * 50.0 / len, 50.0, 1.0);
        assert_eq!(cues.iter().map(|c| c.0).collect::<Vec<_>>(), vec![0.5, 0.0]);
        // Drive a full lap: the complete countdown fires once more.
        let cues = drive(&mut s, len, 0.55, 50.0, 20.0);
        assert_eq!(
            cues.iter().map(|c| c.0).collect::<Vec<_>>(),
            vec![1.5, 1.0, 0.5, 0.0]
        );
    }

    #[test]
    fn multiple_zones_and_late_fire() {
        let len = 3000.0;
        let zones = [zone(1, 0.2, false), zone(2, 0.6, true)];
        let mut s = BeepScheduler::new(&zones, len, 0.0, true);
        let cues = drive(&mut s, len, 0.0, 60.0, 3000.0 / 60.0);
        let seq: Vec<_> = cues.iter().map(|c| c.1).collect();
        assert_eq!(
            seq,
            vec![
                Tone::PipLow,
                Tone::PipMid,
                Tone::PipMid,
                Tone::BrakeNow,
                Tone::PipLow,
                Tone::BrushNow
            ]
        );

        // Zero lead + a big tick jump straight over the cue point: BRAKE still fires late.
        let mut s = BeepScheduler::new(&[zone(1, 0.5, false)], len, 0.0, true).with_lead(0.0);
        assert!(s.update(0.495, 60.0).is_none()); // acquired 0.25 s out: earlier steps stale
        assert!(s.update(0.499, 60.0).is_none()); // 0.05 s out, zero lead: not yet
        let ev = s.update(0.502, 60.0).expect("late BRAKE");
        assert_eq!(ev.tone, Tone::BrakeNow);
        assert!(ev.dist_to_brake_m < 0.0);
    }

    #[test]
    fn no_cues_when_stopped() {
        let len = 3000.0;
        let mut s = BeepScheduler::new(&[zone(1, 0.5, false)], len, 0.0, true);
        assert!(s.update(0.4999, 0.5).is_none());
        assert!(BeepScheduler::new(&[], len, 0.0, true)
            .update(0.1, 50.0)
            .is_none());
    }
}
