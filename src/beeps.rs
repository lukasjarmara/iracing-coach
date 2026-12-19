//! Zero-lag cue countdown: in-RAM WAV synthesis, async `PlaySoundW` playback and a
//! metronome that starts from the reference lap's elapsed-time table, then uses
//! the telemetry clock to keep successive pips 0.50 s apart on the driver's lap.

use crate::telemetry::{CornerCue, CueKind, RefLookup};
use std::sync::{Arc, OnceLock};

pub const SAMPLE_RATE: u32 = 22_050;
/// Fire each step this many seconds early to absorb one 60 Hz tick plus audio-device latency,
/// guaranteeing the `0.00s` cue is caught before the cue point is passed.
pub const AUDIO_LEAD_S: f64 = 0.03;
/// Metronome spacing between countdown beats.
pub const BEAT_S: f64 = 0.50;
/// If a cue point was passed within this many meters without its final cue, fire it late.
const MAX_LATE_M: f64 = 30.0;
/// Below this speed (m/s) no cues are played (pit lane, spins, standing start).
const MIN_CUE_SPEED_MS: f32 = 5.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tone {
    /// Soft 440 Hz (A4) click-pip for braking countdown beats.
    Pip,
    /// Mellow 587 Hz (D5): BRAKE.
    BrakeNow,
    /// 523 Hz (C5): light brake brush.
    BrushNow,
    /// Low 330 Hz (E4) pip before a lift.
    LiftPip,
    /// 392 Hz (G4): LIFT.
    LiftNow,
}

impl Tone {
    pub const ALL: [Tone; 5] = [
        Tone::Pip,
        Tone::BrakeNow,
        Tone::BrushNow,
        Tone::LiftPip,
        Tone::LiftNow,
    ];

    pub fn freq_hz(self) -> f32 {
        match self {
            Tone::Pip => 440.0,
            Tone::BrakeNow => 587.33,
            Tone::BrushNow => 523.25,
            Tone::LiftPip => 329.63,
            Tone::LiftNow => 392.0,
        }
    }

    pub fn duration_ms(self) -> u32 {
        match self {
            Tone::Pip => 70,
            Tone::BrakeNow => 190,
            Tone::BrushNow => 150,
            Tone::LiftPip => 80,
            Tone::LiftNow => 160,
        }
    }

    pub fn volume(self) -> f32 {
        match self {
            Tone::Pip => 0.32,
            Tone::BrakeNow => 0.45,
            Tone::BrushNow => 0.38,
            Tone::LiftPip => 0.32,
            Tone::LiftNow => 0.40,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Tone::Pip | Tone::LiftPip => "pip",
            Tone::BrakeNow => "BRAKE",
            Tone::BrushNow => "BRUSH",
            Tone::LiftNow => "LIFT",
        }
    }

    /// The BRAKE / BRUSH / LIFT beat that ends a countdown.
    pub fn is_final(self) -> bool {
        matches!(self, Tone::BrakeNow | Tone::BrushNow | Tone::LiftNow)
    }

    fn slot(self) -> usize {
        match self {
            Tone::Pip => 0,
            Tone::BrakeNow => 1,
            Tone::BrushNow => 2,
            Tone::LiftPip => 3,
            Tone::LiftNow => 4,
        }
    }
}

/// Braking: 3-beat metronome 1.00 -> 0.50 -> 0.00 (BRAKE).
pub const BRAKE_STEPS: [(f64, Tone); 3] = [
    (2.0 * BEAT_S, Tone::Pip),
    (BEAT_S, Tone::Pip),
    (0.00, Tone::BrakeNow),
];
/// Light brush: same 3-beat rhythm, softer final tone.
pub const BRUSH_STEPS: [(f64, Tone); 3] = [
    (2.0 * BEAT_S, Tone::Pip),
    (BEAT_S, Tone::Pip),
    (0.00, Tone::BrushNow),
];
/// Lift: gentle, lower 2-beat 0.50 -> 0.00 (LIFT).
pub const LIFT_STEPS: [(f64, Tone); 2] = [(BEAT_S, Tone::LiftPip), (0.00, Tone::LiftNow)];

pub fn steps_for(kind: CueKind) -> &'static [(f64, Tone)] {
    match kind {
        CueKind::Brake => &BRAKE_STEPS,
        CueKind::Brush => &BRUSH_STEPS,
        CueKind::Lift => &LIFT_STEPS,
    }
}

/// Synthesize a 16-bit mono PCM WAV tone: sine plus a quiet octave for warmth, 6 ms
/// attack and a smooth raised-cosine release over the last 40% (no clicks, no ring).
pub fn synth_wav(freq_hz: f32, duration_ms: u32, volume: f32, sample_rate: u32) -> Vec<u8> {
    let n = (u64::from(sample_rate) * u64::from(duration_ms) / 1000) as usize;
    let attack = ((sample_rate as f32 * 0.006) as usize).max(1);
    let release = ((n as f32 * 0.4) as usize).max(1);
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
    let pi2 = 2.0 * std::f32::consts::PI;
    for i in 0..n {
        let env = if i < attack {
            i as f32 / attack as f32
        } else if i + release >= n {
            // 1 -> 0 raised cosine; exactly 0 on the last sample.
            let x = (n - 1 - i) as f32 / release as f32;
            0.5 - 0.5 * (std::f32::consts::PI * x).cos()
        } else {
            1.0
        };
        let t = i as f32 / sample_rate as f32;
        let wave = 0.85 * (pi2 * freq_hz * t).sin() + 0.15 * (pi2 * 2.0 * freq_hz * t).sin();
        let v = (wave * vol * env).clamp(-1.0, 1.0);
        out.extend_from_slice(&((v * 32767.0) as i16).to_le_bytes());
    }
    out
}

/// The cue tones, synthesized once per process into a `OnceLock` so asynchronous
/// `PlaySoundW(SND_MEMORY)` can never outlive its buffer (~40 KB total). Constructing
/// more `ToneBank`s (e.g. one per engine) reuses the same buffers instead of leaking.
#[derive(Debug, Clone, Copy)]
pub struct ToneBank {
    wavs: &'static [Vec<u8>; 5],
}

impl Default for ToneBank {
    fn default() -> Self {
        Self::new()
    }
}

impl ToneBank {
    pub fn new() -> Self {
        static WAVS: OnceLock<[Vec<u8>; 5]> = OnceLock::new();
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
    pub cue: CornerCue,
    pub tone: Tone,
    /// The countdown step (seconds before the cue point) this beat represents.
    pub step_s: f64,
    /// Reference-lap time to the cue point when fired.
    pub time_to_cue_s: f64,
    pub dist_to_cue_m: f64,
}

/// Where a countdown beat sounds: planned on the reference lap, or fired on the driver's.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BeepMark {
    /// LapDistPct for a planned beat, continuous lap position for a fired one.
    pub pos: f64,
    pub turn: usize,
    pub kind: CueKind,
    pub gear: i32,
    /// The final BRAKE / BRUSH / LIFT beat.
    pub last: bool,
}

impl BeepMark {
    pub fn fired(ev: &BeepEvent, pos: f64) -> Self {
        BeepMark {
            pos,
            turn: ev.cue.turn,
            kind: ev.cue.kind,
            gear: ev.cue.target_gear,
            last: ev.tone.is_final(),
        }
    }
}

/// HUD info about the next upcoming cue.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NextCue {
    pub cue: CornerCue,
    pub dist_m: f64,
    /// Reference-lap time to the cue point.
    pub time_s: f64,
}

/// Which cues produce beeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CueFilter {
    pub include_light: bool,
    pub include_lift: bool,
}

impl Default for CueFilter {
    fn default() -> Self {
        CueFilter {
            include_light: true,
            include_lift: true,
        }
    }
}

impl CueFilter {
    pub fn allows(&self, c: &CornerCue) -> bool {
        match c.kind {
            CueKind::Brake => true,
            CueKind::Brush => self.include_light,
            CueKind::Lift => self.include_lift,
        }
    }
}

/// Metronome countdown scheduler. Pure logic, no I/O: call `update` every tick.
#[derive(Debug, Clone)]
pub struct BeepScheduler {
    cues: Vec<CornerCue>,
    /// Effective cue points (cue start moved `brake_offset_m` earlier), wrapped to 0..1.
    points: Vec<f64>,
    /// Cue points of EVERY reference cue (also muted ones), for the radio quiet zone.
    all_points: Vec<f64>,
    lookup: Arc<RefLookup>,
    track_length_m: f64,
    brake_offset_m: f64,
    lead_s: f64,
    current: Option<usize>,
    next_step: usize,
    next_beat_at: Option<f64>,
    last_dist_m: f64,
}

impl BeepScheduler {
    pub fn new(
        cues: &[CornerCue],
        lookup: Arc<RefLookup>,
        track_length_m: f64,
        brake_offset_m: f64,
        filter: CueFilter,
    ) -> Self {
        let track_length_m = track_length_m.max(100.0);
        let offset_pct = brake_offset_m / track_length_m;
        let point = |c: &CornerCue| (c.start_pct - offset_pct).rem_euclid(1.0);
        let all_points = cues.iter().map(point).collect();
        let cues: Vec<CornerCue> = cues.iter().copied().filter(|c| filter.allows(c)).collect();
        let points = cues.iter().map(point).collect();
        BeepScheduler {
            cues,
            points,
            all_points,
            lookup,
            track_length_m,
            brake_offset_m,
            lead_s: AUDIO_LEAD_S,
            current: None,
            next_step: 0,
            next_beat_at: None,
            last_dist_m: f64::INFINITY,
        }
    }

    pub fn with_lead(mut self, lead_s: f64) -> Self {
        self.lead_s = lead_s.max(0.0);
        self
    }

    pub fn cues(&self) -> &[CornerCue] {
        &self.cues
    }

    pub fn track_length_m(&self) -> f64 {
        self.track_length_m
    }

    pub fn brake_offset_m(&self) -> f64 {
        self.brake_offset_m
    }

    /// Where every beat fires when the lap is driven exactly like the reference.
    pub fn plan(&self) -> Vec<BeepMark> {
        let mut marks = Vec::new();
        for (cue, &point) in self.cues.iter().zip(&self.points) {
            for &(step_s, tone) in steps_for(cue.kind) {
                marks.push(BeepMark {
                    pos: self.lookup.pct_before(point, step_s + self.lead_s),
                    turn: cue.turn,
                    kind: cue.kind,
                    gear: cue.target_gear,
                    last: tone.is_final(),
                });
            }
        }
        marks
    }

    /// Forget countdown progress (e.g. after a tow, reset or reconnect).
    pub fn reset(&mut self) {
        self.current = None;
        self.next_step = 0;
        self.next_beat_at = None;
        self.last_dist_m = f64::INFINITY;
    }

    /// Forward distance in meters from `pct` to cue `i`'s point, wrapping 1.0 -> 0.0.
    fn dist_to_m(&self, i: usize, pct: f64) -> f64 {
        (self.points[i] - pct).rem_euclid(1.0) * self.track_length_m
    }

    /// Reference-lap seconds from `pct` forward to cue `i`'s point.
    fn time_to_s(&self, i: usize, pct: f64) -> f64 {
        self.lookup.forward_time(pct, self.points[i])
    }

    fn nearest(&self, pct: f64) -> Option<(usize, f64)> {
        (0..self.cues.len())
            .map(|i| (i, self.dist_to_m(i, pct)))
            .min_by(|a, b| a.1.total_cmp(&b.1))
    }

    pub fn next_cue(&self, lap_dist_pct: f32) -> Option<NextCue> {
        let pct = (lap_dist_pct as f64).rem_euclid(1.0);
        let (i, d) = self.nearest(pct)?;
        Some(NextCue {
            cue: self.cues[i],
            dist_m: d,
            time_s: self.time_to_s(i, pct),
        })
    }

    /// Reference-lap seconds until the next cue point of ANY reference cue (including
    /// muted ones). `INFINITY` when the reference has no cues.
    pub fn time_to_next_cue_s(&self, lap_dist_pct: f32) -> f64 {
        if !lap_dist_pct.is_finite() {
            return 0.0;
        }
        let pct = (lap_dist_pct as f64).rem_euclid(1.0);
        self.all_points
            .iter()
            .map(|&p| self.lookup.forward_time(pct, p))
            .fold(f64::INFINITY, f64::min)
    }

    /// Advance with the latest telemetry. Returns the cue to play this tick, if any.
    pub fn update(
        &mut self,
        lap_dist_pct: f32,
        speed_ms: f32,
        session_time: f64,
    ) -> Option<BeepEvent> {
        if !lap_dist_pct.is_finite() || !speed_ms.is_finite() || !session_time.is_finite() {
            return None;
        }
        let pct = (lap_dist_pct as f64).rem_euclid(1.0);
        let (idx, dist_m) = self.nearest(pct)?;
        let speed = speed_ms.max(1.0) as f64;
        let moving = speed_ms >= MIN_CUE_SPEED_MS;
        if !moving {
            self.next_beat_at = None;
        }

        // Re-acquire when the nearest cue changes, or when the same (single) cue's point
        // was just passed and its distance jumped from ~0 to ~one lap.
        let passed_current = dist_m > self.last_dist_m + 0.5 * self.track_length_m;
        if self.current != Some(idx) || passed_current {
            // The previous cue point was just passed: make sure its final cue isn't lost
            // (e.g. a dropped tick or a very fast approach).
            let mut late = None;
            if let Some(prev) = self.current {
                let steps = steps_for(self.cues[prev].kind);
                let passed_by = self.track_length_m - self.dist_to_m(prev, pct);
                if moving
                    && self.next_step < steps.len()
                    && self.last_dist_m <= MAX_LATE_M
                    && passed_by <= MAX_LATE_M
                {
                    let (step_s, tone) = steps[steps.len() - 1];
                    late = Some(BeepEvent {
                        cue: self.cues[prev],
                        tone,
                        step_s,
                        time_to_cue_s: -passed_by / speed,
                        dist_to_cue_m: -passed_by,
                    });
                }
            }
            // Newly acquired cue: steps whose time has already gone by are stale -> skip.
            self.current = Some(idx);
            self.next_beat_at = None;
            let time_to = self.time_to_s(idx, pct);
            let steps = steps_for(self.cues[idx].kind);
            self.next_step = steps
                .iter()
                .filter(|(t, _)| *t > time_to + self.lead_s)
                .count();
            if late.is_some() {
                self.last_dist_m = dist_m;
                return late;
            }
        }

        let time_to = self.time_to_s(idx, pct);
        let steps = steps_for(self.cues[idx].kind);
        let k = steps
            .iter()
            .enumerate()
            .skip(self.next_step)
            .take_while(|(k, (step_s, _))| match self.next_beat_at {
                Some(at) => session_time + 1e-6 >= at + (*k - self.next_step) as f64 * BEAT_S,
                None => time_to <= step_s + self.lead_s,
            })
            .map(|(k, _)| k)
            .last();
        self.last_dist_m = dist_m;
        let k = k?;
        let beat_at = self
            .next_beat_at
            .map_or(session_time, |at| at + (k - self.next_step) as f64 * BEAT_S);
        self.next_step = k + 1;
        if !moving {
            return None;
        }
        self.next_beat_at = (self.next_step < steps.len()).then_some(beat_at + BEAT_S);
        let (step_s, tone) = steps[k];
        Some(BeepEvent {
            cue: self.cues[idx],
            tone,
            step_s,
            time_to_cue_s: time_to,
            dist_to_cue_m: dist_m,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::Sample;

    fn cue(turn: usize, start_pct: f64, kind: CueKind) -> CornerCue {
        CornerCue {
            turn,
            kind,
            start_pct,
            end_pct: start_pct + 0.02,
            peak_brake_pct: match kind {
                CueKind::Brake => 90.0,
                CueKind::Brush => 20.0,
                CueKind::Lift => 0.0,
            },
            target_gear: 3,
            min_speed_kmh: 108.0,
        }
    }

    /// Reference lookup for a lap driven at constant `speed` (m/s).
    fn const_lookup(len: f64, speed: f64) -> Arc<RefLookup> {
        let n = (len / speed * 60.0).floor() as usize;
        let mut samples: Vec<Sample> = (0..n)
            .map(|k| Sample {
                dist: k as f64 * speed / 60.0 / len,
                speed_ms: speed as f32,
                throttle: 1.0,
                elapsed_s: k as f64 / 60.0,
                ..Default::default()
            })
            .collect();
        // Exact finish-line sample so the wrap is seamless.
        samples.push(Sample {
            dist: 1.0,
            speed_ms: speed as f32,
            throttle: 1.0,
            elapsed_s: len / speed,
            ..Default::default()
        });
        Arc::new(RefLookup::build(&samples, len).unwrap())
    }

    fn sched(cues: &[CornerCue], len: f64, speed: f64, offset: f64) -> BeepScheduler {
        BeepScheduler::new(
            cues,
            const_lookup(len, speed),
            len,
            offset,
            CueFilter::default(),
        )
    }

    /// Drive from `from_pct` for `seconds` at constant `speed` (60 Hz), collecting cues
    /// as (step_s, tone, distance-to-cue at fire time, tick index).
    fn drive(
        s: &mut BeepScheduler,
        len: f64,
        from_pct: f64,
        speed: f32,
        seconds: f64,
    ) -> Vec<(f64, Tone, f64, usize)> {
        let mut out = Vec::new();
        let ticks = (seconds * 60.0) as usize;
        for k in 0..ticks {
            let pct = (from_pct + k as f64 * speed as f64 / 60.0 / len).rem_euclid(1.0);
            if let Some(ev) = s.update(pct as f32, speed, k as f64 / 60.0) {
                out.push((ev.step_s, ev.tone, ev.dist_to_cue_m, k));
            }
        }
        out
    }

    #[test]
    fn wav_header_and_soft_envelope() {
        let wav = synth_wav(440.0, 60, 0.5, SAMPLE_RATE);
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
        assert_eq!(sample(0), 0, "attack starts silent");
        assert_eq!(sample(n - 1), 0, "release ends silent");
        let peak = (0..n).map(|i| sample(i).unsigned_abs()).max().unwrap();
        assert!(peak > 12_000 && peak <= 16_384, "peak {peak}");
        let bank = ToneBank::new();
        for t in Tone::ALL {
            assert_eq!(&bank.wav(t)[0..4], b"RIFF");
            // Synthesized once: every bank shares the same buffers (no per-instance leak).
            assert!(std::ptr::eq(bank.wav(t), ToneBank::new().wav(t)));
            // Warm, non-piercing tones only.
            assert!(t.freq_hz() >= 300.0 && t.freq_hz() <= 600.0, "{t:?}");
            assert!(t.volume() <= 0.5);
        }
        assert_eq!(Tone::Pip.freq_hz(), 440.0);
        assert!((Tone::BrakeNow.freq_hz() - 587.33).abs() < 0.01);
        assert!((Tone::LiftPip.freq_hz() - 330.0).abs() < 1.0);
        assert_eq!(Tone::LiftNow.freq_hz(), 392.0);
    }

    #[test]
    fn brake_countdown_is_three_even_beats() {
        let len = 3000.0;
        for speed in [30.0f32, 60.0, 80.0] {
            let mut s = sched(&[cue(1, 0.5, CueKind::Brake)], len, speed as f64, 0.0);
            // Start 4 s before the cue.
            let start = 0.5 - 4.0 * speed as f64 / len;
            let cues = drive(&mut s, len, start, speed, 4.2);
            let steps: Vec<f64> = cues.iter().map(|c| c.0).collect();
            assert_eq!(steps, vec![1.0, 0.5, 0.0], "speed {speed}");
            assert_eq!(
                cues.iter().map(|c| c.1).collect::<Vec<_>>(),
                vec![Tone::Pip, Tone::Pip, Tone::BrakeNow]
            );
            for (step, _, d, _) in &cues {
                // Fired within one tick of (step + lead): never late, never > lead early.
                let t = d / speed as f64;
                assert!(
                    t <= step + AUDIO_LEAD_S + 1e-3,
                    "step {step} fired late at {t}"
                );
                assert!(
                    t > step + AUDIO_LEAD_S - 1.0 / 60.0 - 1e-3,
                    "step {step} fired early at {t}"
                );
            }
            // Strict 0.50 s metronome (30 ticks apart).
            assert_eq!(cues[1].3 - cues[0].3, 30, "speed {speed}");
            assert_eq!(cues[2].3 - cues[1].3, 30, "speed {speed}");
        }
    }

    #[test]
    fn countdown_keeps_time_when_driver_is_slower_than_reference() {
        let len = 3000.0;
        let mut scheduler = sched(&[cue(1, 0.5, CueKind::Brake)], len, 50.0, 0.0);
        let fired = drive(&mut scheduler, len, 0.4, 47.0, 7.0);
        assert_eq!(
            fired.iter().map(|cue| cue.0).collect::<Vec<_>>(),
            [1.0, 0.5, 0.0]
        );
        assert_eq!(fired[1].3 - fired[0].3, 30);
        assert_eq!(fired[2].3 - fired[1].3, 30);
    }

    /// The v0.1.0 bug: `dist / current_speed` made the beats speed up while accelerating
    /// down a straight. Driving the reference lap itself (accelerating 20 -> 70 m/s into
    /// the cue) must give exactly 0.50 s between beats, lap after lap.
    #[test]
    fn metronome_is_even_while_accelerating() {
        let len = 2000.0;
        // Reference: hard acceleration on the straight up to the cue at 0.5.
        let mut samples = Vec::new();
        let (mut d, mut t, mut v) = (0.0f64, 0.0f64, 20.0f64);
        while d < 1.0 {
            samples.push(Sample {
                dist: d,
                speed_ms: v as f32,
                throttle: 1.0,
                elapsed_s: t,
                ..Default::default()
            });
            v = if d < 0.5 {
                (v + 12.0 / 60.0).min(70.0)
            } else {
                25.0
            };
            d += v / 60.0 / len;
            t += 1.0 / 60.0;
        }
        let lookup = Arc::new(RefLookup::build(&samples, len).unwrap());
        let mut s = BeepScheduler::new(
            &[cue(1, 0.5, CueKind::Brake)],
            lookup,
            len,
            0.0,
            CueFilter::default(),
        );
        for _lap in 0..3 {
            let mut fired = Vec::new();
            for x in &samples {
                if let Some(ev) = s.update(x.dist as f32, x.speed_ms, x.elapsed_s) {
                    fired.push((ev.step_s, x.elapsed_s));
                }
            }
            assert_eq!(
                fired.iter().map(|f| f.0).collect::<Vec<_>>(),
                vec![1.0, 0.5, 0.0]
            );
            for w in fired.windows(2) {
                let gap = w[1].1 - w[0].1;
                assert!((gap - BEAT_S).abs() <= 1.0 / 60.0 + 1e-6, "beat gap {gap}");
            }
        }
    }

    #[test]
    fn lift_cue_is_two_gentle_beats_and_toggleable() {
        let len = 3000.0;
        let mut s = sched(&[cue(5, 0.5, CueKind::Lift)], len, 50.0, 0.0);
        let cues = drive(&mut s, len, 0.4, 50.0, 7.0);
        assert_eq!(
            cues.iter().map(|c| (c.0, c.1)).collect::<Vec<_>>(),
            vec![(0.5, Tone::LiftPip), (0.0, Tone::LiftNow)]
        );
        assert_eq!(cues[1].3 - cues[0].3, 30);
        // Lift and brush cues can be muted.
        let filter = CueFilter {
            include_light: false,
            include_lift: false,
        };
        let mut s = BeepScheduler::new(
            &[cue(5, 0.5, CueKind::Lift), cue(6, 0.7, CueKind::Brush)],
            const_lookup(len, 50.0),
            len,
            0.0,
            filter,
        );
        assert!(drive(&mut s, len, 0.4, 50.0, 30.0).is_empty());
        // ... but they still count for the radio quiet zone.
        assert!((s.time_to_next_cue_s(0.45) - 3.0).abs() < 0.02);
    }

    #[test]
    fn brush_uses_its_own_final_tone() {
        let len = 3000.0;
        let mut s = sched(&[cue(1, 0.5, CueKind::Brush)], len, 50.0, 0.0);
        let cues = drive(&mut s, len, 0.4, 50.0, 7.0);
        assert_eq!(
            cues.iter().map(|c| c.1).collect::<Vec<_>>(),
            vec![Tone::Pip, Tone::Pip, Tone::BrushNow]
        );
    }

    #[test]
    fn wraps_across_start_finish() {
        let len = 2000.0;
        // Cue just after the line; we approach from 0.95.
        let mut s = sched(&[cue(1, 0.01, CueKind::Brake)], len, 50.0, 0.0);
        let nz = s.next_cue(0.99).unwrap();
        assert!((nz.dist_m - 40.0).abs() < 1e-3, "{}", nz.dist_m);
        assert!((nz.time_s - 0.8).abs() < 0.02, "{}", nz.time_s);
        // 120 m (2.4 s) to the cue point, crossing 1.0 -> 0.0 on the way.
        let cues = drive(&mut s, len, 0.95, 50.0, 2.6);
        assert_eq!(
            cues.iter().map(|c| c.0).collect::<Vec<_>>(),
            vec![1.0, 0.5, 0.0]
        );
        assert_eq!(cues[1].3 - cues[0].3, 30);
        assert_eq!(cues[2].3 - cues[1].3, 30);

        // Offset pushes a cue at 0.001 back across the line to ~0.999.
        let s2 = sched(&[cue(1, 0.001, CueKind::Brake)], len, 50.0, 4.0);
        let nz = s2.next_cue(0.99).unwrap();
        assert!(
            (nz.dist_m - (0.011 * len - 4.0)).abs() < 1e-3,
            "{}",
            nz.dist_m
        );
    }

    #[test]
    fn brake_offset_moves_cue_earlier() {
        let len = 3000.0;
        let mut s = sched(&[cue(1, 0.5, CueKind::Brake)], len, 50.0, 4.0);
        let nz = s.next_cue(0.4).unwrap();
        assert!((nz.dist_m - (300.0 - 4.0)).abs() < 1e-3);
        assert!((nz.time_s - 296.0 / 50.0).abs() < 0.01);
        let cues = drive(&mut s, len, 0.45, 50.0, 3.5);
        let brake = cues.last().unwrap();
        assert_eq!(brake.1, Tone::BrakeNow);
        // Fired before the cue point, i.e. at least 4 m before the reference brake point.
        assert!(brake.2 >= 0.0 && brake.2 <= 50.0 * (AUDIO_LEAD_S + 1.0 / 60.0) + 0.05);
    }

    #[test]
    fn stale_steps_are_skipped_on_acquire_and_sequence_repeats_each_lap() {
        let len = 1000.0;
        let mut s = sched(&[cue(1, 0.5, CueKind::Brake)], len, 50.0, 0.0);
        // Appear 0.8 s before the brake point (e.g. after a reset): only 0.5 and 0.0 fire.
        let cues = drive(&mut s, len, 0.5 - 0.8 * 50.0 / len, 50.0, 1.0);
        assert_eq!(cues.iter().map(|c| c.0).collect::<Vec<_>>(), vec![0.5, 0.0]);
        // Drive a full lap: the complete countdown fires once more.
        let cues = drive(&mut s, len, 0.55, 50.0, 20.0);
        assert_eq!(
            cues.iter().map(|c| c.0).collect::<Vec<_>>(),
            vec![1.0, 0.5, 0.0]
        );
    }

    #[test]
    fn multiple_cues_and_late_fire() {
        let len = 3000.0;
        let cues = [
            cue(1, 0.2, CueKind::Brake),
            cue(2, 0.6, CueKind::Brush),
            cue(3, 0.8, CueKind::Lift),
        ];
        let mut s = sched(&cues, len, 60.0, 0.0);
        let fired = drive(&mut s, len, 0.0, 60.0, 3000.0 / 60.0);
        let seq: Vec<_> = fired.iter().map(|c| c.1).collect();
        assert_eq!(
            seq,
            vec![
                Tone::Pip,
                Tone::Pip,
                Tone::BrakeNow,
                Tone::Pip,
                Tone::Pip,
                Tone::BrushNow,
                Tone::LiftPip,
                Tone::LiftNow,
            ]
        );

        // Zero lead + a big tick jump straight over the cue point: BRAKE still fires late.
        let mut s = sched(&[cue(1, 0.5, CueKind::Brake)], len, 60.0, 0.0).with_lead(0.0);
        assert!(s.update(0.495, 60.0, 0.0).is_none()); // acquired 0.25 s out: earlier steps stale
        assert!(s.update(0.499, 60.0, 0.2).is_none()); // 0.05 s out, zero lead: not yet
        let ev = s.update(0.502, 60.0, 0.35).expect("late BRAKE");
        assert_eq!(ev.tone, Tone::BrakeNow);
        assert!(ev.dist_to_cue_m < 0.0);
        assert_eq!(ev.cue.turn, 1);
    }

    #[test]
    fn time_to_next_cue_uses_reference_time() {
        let len = 3000.0;
        let s = sched(
            &[cue(1, 0.05, CueKind::Brake), cue(2, 0.5, CueKind::Brake)],
            len,
            50.0,
            0.0,
        );
        // 0.05 lap = 150 m = 3.0 s at the reference's 50 m/s.
        assert!((s.time_to_next_cue_s(0.0) - 3.0).abs() < 0.02);
        assert!((s.time_to_next_cue_s(0.1) - 24.0).abs() < 0.05);
        // Across the line: 0.95 -> 0.05 = 0.1 lap = 6 s.
        assert!((s.time_to_next_cue_s(0.95) - 6.0).abs() < 0.05);
        let empty =
            BeepScheduler::new(&[], const_lookup(len, 50.0), len, 0.0, CueFilter::default());
        assert!(empty.time_to_next_cue_s(0.3).is_infinite());
    }

    #[test]
    fn no_cues_when_stopped() {
        let len = 3000.0;
        let mut s = sched(&[cue(1, 0.5, CueKind::Brake)], len, 50.0, 0.0);
        assert!(s.update(0.4999, 0.5, 0.0).is_none());
        assert!(sched(&[], len, 50.0, 0.0).update(0.1, 50.0, 0.0).is_none());
    }
}
